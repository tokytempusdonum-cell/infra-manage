//! Aiguillage des commandes CLI vers les cas d'usage correspondants.

use std::path::{Path, PathBuf};

use crate::actions::backup_action::BackupAction;
use crate::actions::history_action::HistoryAction;
use crate::actions::restore_action::RestoreAction;
use crate::actions::retention_action::RetentionAction;
use crate::actions::scheduler_action::SchedulerAction;
use crate::actions::server_restore_action::{
    parse_before, ServerRestoreAction, ServerRestoreOptions,
};
use crate::actions::validation_action::{ValidateConfigAction, VerifyBackupAction};
use crate::cli::args::{
    BackupSubcommands, Commands, ConfigSubcommands, NotifySubcommands, RestoreSubcommands,
    RetentionSubcommands, SchedulerSubcommands,
};
use crate::core::abstract_traits::{
    CommandExecutor, LockService, NotificationService, StorageEngine,
};
use crate::core::exceptions::{DomainError, DomainResult};
use crate::core::model::AppConfig;
use crate::env_loader;
use crate::providers::restic_provider::ResticProvider;
use tracing::{info, warn};

/// Aiguilleur central exécutant les commandes demandées.
pub struct CommandDispatcher<'a> {
    executor: &'a dyn CommandExecutor,
    storage: &'a dyn StorageEngine,
    lock_service: &'a dyn LockService,
    notifier: &'a dyn NotificationService,
}

impl<'a> CommandDispatcher<'a> {
    /// Initialise le dispatcher avec les dépendances injectées.
    pub fn new(
        executor: &'a dyn CommandExecutor,
        storage: &'a dyn StorageEngine,
        lock_service: &'a dyn LockService,
        notifier: &'a dyn NotificationService,
    ) -> Self {
        Self {
            executor,
            storage,
            lock_service,
            notifier,
        }
    }

    /// Résout le chemin de configuration à utiliser.
    fn resolve_config_path<'b>(
        &self,
        cli_default: &'b Path,
        opt_path: Option<&'b PathBuf>,
    ) -> &'b Path {
        if let Some(p) = opt_path {
            p.as_path()
        } else {
            cli_default
        }
    }

    /// Résout la configuration à utiliser pour une restauration serveur.
    ///
    /// Si la config locale cible déjà le serveur demandé, on l'utilise telle quelle.
    /// Sinon, on télécharge `backup.yml` et `.env.backup` depuis le backup de
    /// configuration du serveur distant, puis on charge cette config.
    fn resolve_server_config(
        &self,
        bootstrap: &AppConfig,
        server: &str,
        bootstrap_path: &Path,
    ) -> DomainResult<AppConfig> {
        let local_server = bootstrap.current_server_name();
        // La config locale n'est utilisable telle quelle que si elle cible ce serveur ET décrit
        // ses applications. Une config bootstrap (accès S3 + profil restic seulement) pointe
        // souvent vers le serveur cible : l'utiliser directement ne restaurerait aucune base.
        if local_server.as_deref() == Some(server) && !bootstrap.applications().is_empty() {
            return Ok(bootstrap.clone());
        }

        info!(
            "[LOG RESTORE] Config locale ({:?}) différente du serveur cible '{}' — tentative de téléchargement de backup.yml/.env.backup depuis S3",
            local_server, server
        );

        let work_dir = bootstrap
            .settings
            .backup_directory
            .join(format!(".bootstrap-{}", server));
        std::fs::create_dir_all(&work_dir)?;

        // Le dossier contient le .env.backup en clair : il est supprimé dès la config chargée,
        // quelle que soit l'issue (succès, échec du téléchargement, config invalide).
        let _cleanup = RemoveDirOnDrop(work_dir.clone());

        let action = ServerRestoreAction::new(self.executor, self.storage);
        let fetch = action.fetch_remote_config_files(bootstrap, server, &work_dir);
        let (backup_yml, env_backup) = match fetch {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "[LOG RESTORE] Impossible de télécharger backup.yml/.env.backup distant ({}). Utilisation de la config bootstrap locale.",
                    e
                );
                let _ = bootstrap_path;
                return Ok(bootstrap.clone());
            }
        };

        if let Some(_env_path) = &env_backup {
            match env_loader::load_dotenv_for_config(&backup_yml) {
                Ok(Some(p)) => info!("[LOG RESTORE] .env.backup chargé: {:?}", p),
                Ok(None) => {
                    info!("[LOG RESTORE] Aucun .env.backup chargé à côté du backup.yml téléchargé")
                }
                Err(e) => {
                    return Err(DomainError::Config(format!(
                        "Impossible de charger .env.backup téléchargé: {}",
                        e
                    )))
                }
            }
        } else {
            info!("[LOG RESTORE] Aucun .env.backup trouvé dans le backup de configuration distant");
        }

        let mut fetched = match ValidateConfigAction::execute(&backup_yml) {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "[LOG RESTORE] backup.yml distant invalide ({}). Utilisation de la config bootstrap locale.",
                    e
                );
                let _ = bootstrap_path;
                return Ok(bootstrap.clone());
            }
        };

        // Patcher les chemins locaux (rclone/restic) avec ceux de la bootstrap si les chemins distants n'existent pas
        self.patch_local_paths(&mut fetched, bootstrap);

        info!(
            "[LOG RESTORE] Configuration distante chargée depuis {:?} (serveur {})",
            backup_yml, server
        );
        let _ = bootstrap_path;
        Ok(fetched)
    }

    fn patch_local_paths(&self, fetched: &mut AppConfig, bootstrap: &AppConfig) {
        // rclone_config
        if let (Some(f_storage), Some(b_storage)) = (
            fetched.settings.storage.as_mut(),
            bootstrap.settings.storage.as_ref(),
        ) {
            if let Some(rc) = &f_storage.rclone_config {
                if !rc.exists() {
                    if let Some(b_rc) = &b_storage.rclone_config {
                        if b_rc.exists() {
                            info!("[LOG RESTORE] rclone_config patché: {:?} -> {:?}", rc, b_rc);
                            f_storage.rclone_config = Some(b_rc.clone());
                        }
                    }
                }
            } else if b_storage
                .rclone_config
                .as_ref()
                .map(|p| p.exists())
                .unwrap_or(false)
            {
                f_storage.rclone_config = b_storage.rclone_config.clone();
            }
        }

        // restic password files in restic profiles
        let bootstrap_pwds: Vec<(String, PathBuf)> = bootstrap
            .config_profiles()
            .iter()
            .filter_map(|p| {
                p.source
                    .restic_password_file
                    .as_ref()
                    .map(|f| (p.name.clone(), f.clone()))
            })
            .collect();
        let bootstrap_pwd_fallback = bootstrap_pwds.first().map(|(_, p)| p.clone());

        for p in &mut fetched.profiles {
            if p.profile_type != crate::core::model::ProfileType::Restic {
                continue;
            }
            let needs_patch = p
                .source
                .restic_password_file
                .as_ref()
                .map(|f| !f.exists())
                .unwrap_or(true);
            if needs_patch {
                let replacement = bootstrap_pwds
                    .iter()
                    .find(|(n, _)| n == &p.name)
                    .map(|(_, p)| p.clone())
                    .or_else(|| bootstrap_pwd_fallback.clone());
                if let Some(rep) = replacement {
                    if rep.exists() {
                        info!(
                            "[LOG RESTORE] restic_password_file patché pour '{}': {:?}",
                            p.name, rep
                        );
                        p.source.restic_password_file = Some(rep);
                    }
                }
            }
        }
    }

    /// Exécute la commande demandée.
    pub fn dispatch(&self, command: Commands, default_config: &Path) -> DomainResult<()> {
        match command {
            Commands::Config(args) => match args.command {
                ConfigSubcommands::Validate { file } => {
                    let config = ValidateConfigAction::execute(&file)?;
                    println!("Configuration valide ({:?})", file);
                    println!("Version : {}", config.version);
                    println!(
                        "Dossier de sauvegarde : {:?}",
                        config.settings.backup_directory
                    );
                    println!("Profils détectés ({}):", config.profiles.len());
                    for p in &config.profiles {
                        println!(
                            "  - {} (type: {:?}, actif: {})",
                            p.name, p.profile_type, p.enabled
                        );
                    }
                    Ok(())
                }
                ConfigSubcommands::List { file } => {
                    let path = self.resolve_config_path(default_config, file.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    println!("Profils disponibles dans {:?} :", path);
                    for p in &config.profiles {
                        let sched = p.schedule.as_deref().unwrap_or("manuel");
                        println!(
                            "  * {:<15} | type: {:<10} | actif: {:<5} | planning: {}",
                            p.name,
                            format!("{:?}", p.profile_type).to_lowercase(),
                            p.enabled,
                            sched
                        );
                    }
                    Ok(())
                }
            },
            Commands::Backup(args) => match args.command {
                BackupSubcommands::Run {
                    config: opt_cfg,
                    profile,
                    dry_run,
                } => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let action = BackupAction::new(
                        self.executor,
                        self.storage,
                        self.lock_service,
                        self.notifier,
                    );
                    let count = action.execute(&config, profile.as_deref(), dry_run)?;
                    println!("Sauvegarde terminée : {} profil(s) exécuté(s).", count);
                    Ok(())
                }
                BackupSubcommands::List {
                    config: opt_cfg,
                    profile,
                } => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let base_dir = &config.settings.backup_directory;
                    let backups = self.storage.list_backups(base_dir, profile.as_deref())?;

                    if backups.is_empty() {
                        println!("Aucune sauvegarde trouvée dans {:?}", base_dir);
                    } else {
                        println!("Sauvegardes disponibles ({}):", backups.len());
                        println!(
                            "{:<35} | {:<12} | {:<10} | {:<19} | {}",
                            "IDENTIFIANT", "PROFIL", "TYPE", "DATE", "TAILLE"
                        );
                        println!("{:-<95}", "");
                        for b in &backups {
                            let size_mb = b.file_size as f64 / 1_048_576.0;
                            let date_str = b.created_at.format("%Y-%m-%d %H:%M:%S").to_string();
                            println!(
                                "{:<35} | {:<12} | {:<10} | {:<19} | {:.2} Mo",
                                b.id,
                                b.profile_name,
                                format!("{:?}", b.profile_type).to_lowercase(),
                                date_str,
                                size_mb
                            );
                        }
                    }
                    Ok(())
                }
                BackupSubcommands::Info {
                    backup_id,
                    config: opt_cfg,
                } => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let base_dir = &config.settings.backup_directory;
                    let meta = self.storage.find_backup(base_dir, &backup_id)?;

                    match meta {
                        Some(m) => {
                            println!("Détails de la sauvegarde : {}", m.id);
                            println!("  Profil       : {}", m.profile_name);
                            println!("  Type         : {:?}", m.profile_type);
                            println!(
                                "  Date         : {}",
                                m.created_at.format("%Y-%m-%d %H:%M:%S UTC")
                            );
                            println!("  Fichier      : {:?}", m.file_path);
                            println!(
                                "  Taille       : {} octets ({:.2} Mo)",
                                m.file_size,
                                m.file_size as f64 / 1_048_576.0
                            );
                            println!("  SHA-256      : {}", m.checksum_sha256);
                            println!("  Compression  : {:?}", m.compression);
                            println!("  Statut       : {:?}", m.status);
                            println!("  Durée        : {:.2}s", m.duration_seconds);
                        }
                        None => {
                            println!("Sauvegarde introuvable : '{}'", backup_id);
                        }
                    }
                    Ok(())
                }
                BackupSubcommands::Verify {
                    backup_id,
                    config: opt_cfg,
                } => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let base_dir = &config.settings.backup_directory;
                    let verify_action = VerifyBackupAction::new(self.storage);
                    let valid = verify_action.execute(base_dir, &backup_id)?;

                    if valid {
                        println!("Intégrité VALIDÉE avec succès pour '{}'", backup_id);
                    }
                    Ok(())
                }
            },
            Commands::Restore(args) => match args.command {
                Some(RestoreSubcommands::List { server }) => {
                    let bootstrap = ValidateConfigAction::execute(default_config).map_err(|e| {
                        if !default_config.exists() {
                            DomainError::Config(format!(
                                "Config '{}' introuvable. Pour restaurer un serveur distant sans son backup.yml/.env.backup, fournissez une config bootstrap avec -c (accès S3/rclone + profil restic).",
                                default_config.display()
                            ))
                        } else {
                            e
                        }
                    })?;
                    let config = self.resolve_server_config(&bootstrap, &server, default_config)?;
                    let listing = ServerRestoreAction::new(self.executor, self.storage)
                        .list(&config, &server)?;
                    println!("{}", listing.render());
                    Ok(())
                }
                Some(RestoreSubcommands::Config { server }) => {
                    let bootstrap = ValidateConfigAction::execute(default_config).map_err(|e| {
                        if !default_config.exists() {
                            DomainError::Config(format!(
                                "Config '{}' introuvable. Fournissez une config bootstrap avec -c (accès S3/rclone + profil restic).",
                                default_config.display()
                            ))
                        } else {
                            e
                        }
                    })?;
                    let work_dir = bootstrap
                        .settings
                        .backup_directory
                        .join(format!(".bootstrap-{}", server));
                    std::fs::create_dir_all(&work_dir)?;
                    let _cleanup = RemoveDirOnDrop(work_dir.clone());
                    let action = ServerRestoreAction::new(self.executor, self.storage);
                    let (backup_yml, env_backup) =
                        action.fetch_remote_config_files(&bootstrap, &server, &work_dir)?;
                    println!("# backup.yml récupéré depuis le serveur '{}'\n", server);
                    let content = std::fs::read_to_string(&backup_yml)?;
                    println!("{}", content);
                    match env_backup {
                        Some(_) => println!("# .env.backup récupéré (contenu non affiché, contient des secrets ; fichier temporaire supprimé)"),
                        None => println!("# .env.backup: non trouvé dans le backup de configuration"),
                    }
                    Ok(())
                }
                Some(RestoreSubcommands::Run {
                    backup_id,
                    config: opt_cfg,
                    target,
                    dest_db,
                    partial,
                    force,
                }) => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let action = RestoreAction::new(self.executor, self.storage);
                    action.execute(
                        &config,
                        &backup_id,
                        target.as_deref(),
                        dest_db.as_deref(),
                        partial.as_deref(),
                        force,
                    )?;
                    println!("Restauration réussie pour '{}'", backup_id);
                    Ok(())
                }
                None => {
                    let server = args.server.ok_or_else(|| {
                        DomainError::Config(
                            "Usage : restore --server <serveur> --application <nom|all> (ou : restore run <id>, restore list --server <serveur>)".to_string(),
                        )
                    })?;
                    let application = args.application.ok_or_else(|| {
                        DomainError::Config(
                            "--application <nom|all> est requis avec --server".to_string(),
                        )
                    })?;
                    let before = args.before.as_deref().map(parse_before).transpose()?;
                    let bootstrap = ValidateConfigAction::execute(default_config).map_err(|e| {
                        if !default_config.exists() {
                            DomainError::Config(format!(
                                "Config '{}' introuvable. Pour restaurer un serveur distant sans son backup.yml/.env.backup, fournissez une config bootstrap avec -c (accès S3/rclone + profil restic).",
                                default_config.display()
                            ))
                        } else {
                            e
                        }
                    })?;
                    let config = self.resolve_server_config(&bootstrap, &server, default_config)?;
                    let options = ServerRestoreOptions {
                        server,
                        application,
                        before,
                        dry_run: args.dry_run,
                        force: args.force,
                        start: args.start,
                        include_system: args.include_system,
                        work_dir: args.work_dir,
                        keep_downloads: args.keep_downloads,
                    };
                    let report = ServerRestoreAction::new(self.executor, self.storage)
                        .execute(&config, &options)?;
                    println!("{}", report.render());
                    if report.failed() > 0 {
                        Err(DomainError::Execution {
                            command: "restore".to_string(),
                            message: format!(
                                "{} étape(s) de restauration en échec",
                                report.failed()
                            ),
                            exit_code: Some(1),
                        })
                    } else {
                        Ok(())
                    }
                }
            },
            Commands::Retention(args) => match args.command {
                RetentionSubcommands::Run {
                    config: opt_cfg,
                    profile,
                    dry_run,
                } => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let restic_provider = Some(ResticProvider::new(self.executor));
                    let action = RetentionAction::new(self.storage, restic_provider);
                    let purged = action.execute(&config, profile.as_deref(), dry_run)?;
                    println!("Rétention terminée : {} sauvegarde(s) purgée(s).", purged);
                    Ok(())
                }
            },
            Commands::History(args) => {
                let path = self.resolve_config_path(default_config, args.config.as_ref());
                let config = ValidateConfigAction::execute(path)?;
                let base_dir = &config.settings.backup_directory;
                let list = HistoryAction::list(base_dir)?;

                if list.is_empty() {
                    println!("Aucun historique d'opération enregistré.");
                } else {
                    println!("Historique des opérations récentes :");
                    println!(
                        "{:<20} | {:<10} | {:<10} | {:<12} | {}",
                        "DATE", "OPÉRATION", "STATUT", "PROFIL", "DÉTAILS"
                    );
                    println!("{:-<85}", "");
                    for h in list.into_iter().take(args.limit) {
                        let date_str = h.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();
                        let prof = h.profile.as_deref().unwrap_or("-");
                        println!(
                            "{:<20} | {:<10} | {:<10} | {:<12} | {}",
                            date_str, h.operation, h.status, prof, h.details
                        );
                    }
                }
                Ok(())
            }
            Commands::Scheduler(args) => match args.command {
                SchedulerSubcommands::Crontab {
                    config: opt_cfg,
                    binary_path,
                } => {
                    let path = self.resolve_config_path(default_config, opt_cfg.as_ref());
                    let config = ValidateConfigAction::execute(path)?;
                    let crontab =
                        SchedulerAction::generate_crontab(&config, path, binary_path.as_deref())?;
                    println!("{}", crontab);
                    Ok(())
                }
            },
            Commands::Notify(args) => match args.command {
                NotifySubcommands::Test { message } => {
                    if !self.notifier.is_configured() {
                        return Err(DomainError::Notification(
                            "notifications désactivées ou aucun canal configuré \
                             (vérifie settings.notifications dans la configuration)"
                                .to_string(),
                        ));
                    }
                    self.notifier.notify(&message)?;
                    println!("Notification de test envoyée : {}", message);
                    Ok(())
                }
            },
        }
    }
}

/// Supprime un dossier temporaire (et son contenu) à la sortie de portée.
struct RemoveDirOnDrop(std::path::PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "[LOG RESTORE] Dossier temporaire {:?} non supprimé : {}",
                    self.0, e
                );
            }
        }
    }
}
