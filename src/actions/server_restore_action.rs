//! Restauration d'applications depuis les sauvegardes d'un autre serveur (ou du même),
//! stockées sur S3, vers la machine courante.
//!
//! Cas d'usage : un serveur (ex: `s001`) tombe ; sur une machine de remplacement on lance
//! `infra-manage restore --server s001 --application authentik` (ou `all`).
//!
//! Pour chaque application :
//! 1. configuration (`docker-compose`, `.env`...) depuis le dépôt restic du serveur d'origine ;
//! 2. fichiers uploadés (profils `filesystem` de l'application) ;
//! 3. démarrage optionnel des conteneurs (`--start`) ;
//! 4. bases de données (postgres, mysql, mariadb, mongo) depuis le dernier dump.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use tracing::{info, warn};

use crate::actions::history_action::HistoryAction;
use crate::core::abstract_traits::{CommandExecutor, StorageEngine};
use crate::core::exceptions::{DomainError, DomainResult};
use crate::core::model::{AppConfig, BackupProfile, ProfileType, RemoteStorageConfig};
use crate::providers::database_provider::DatabaseProvider;
use crate::providers::filesystem_provider::FilesystemProvider;
use crate::providers::restic_provider::ResticProvider;
use crate::providers::stream_compression::detect_compression;

/// Format d'horodatage des sauvegardes dans les noms de fichiers.
const TIMESTAMP_FORMAT: &str = "%Y-%m-%d_%H-%M-%S";
/// Longueur du préfixe d'horodatage (`2026-11-17_01-00-02`).
const TIMESTAMP_LEN: usize = 19;
/// Attente maximale du démarrage d'un conteneur après `--start`.
const CONTAINER_WAIT_SECS: u64 = 90;
/// Attente maximale par défaut pour qu'une base accepte les connexions avant restauration.
const DB_READY_WAIT_SECS: u64 = 180;
/// Intervalle par défaut entre deux sondes de disponibilité de la base.
const DB_READY_POLL_SECS: u64 = 2;

/// Options de la restauration depuis un serveur.
#[derive(Debug, Clone)]
pub struct ServerRestoreOptions {
    /// Serveur d'origine des sauvegardes (ex: `s001`).
    pub server: String,
    /// Application(s) : un nom, une liste séparée par des virgules, ou `all`.
    pub application: String,
    /// Restaure l'état le plus récent antérieur à cette date (sinon : le plus récent).
    pub before: Option<DateTime<Utc>>,
    /// Simulation : n'écrit rien, ne télécharge rien.
    pub dry_run: bool,
    /// Autorise l'écrasement d'une application déjà présente sur cette machine.
    pub force: bool,
    /// Lance `docker compose up -d` avant la restauration des bases.
    pub start: bool,
    /// Avec `all` : restaure aussi les fichiers système du snapshot (/etc, crontab...).
    pub include_system: bool,
    /// Dossier parent des téléchargements (défaut : `<backup_directory>`) ; les fichiers sont
    /// placés dans son sous-dossier `.restore-<serveur>`, seul supprimé en fin de restauration.
    pub work_dir: Option<PathBuf>,
    /// Conserve les fichiers téléchargés après la restauration.
    pub keep_downloads: bool,
}

/// État d'une étape de restauration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Done,
    Skipped,
    Failed,
    Planned,
}

/// Résultat d'une étape pour une application.
#[derive(Debug, Clone)]
pub struct StepReport {
    pub application: String,
    pub label: String,
    pub status: StepStatus,
    pub detail: String,
}

/// Bilan d'une restauration depuis un serveur.
#[derive(Debug, Clone, Default)]
pub struct ServerRestoreReport {
    pub server: String,
    pub dry_run: bool,
    pub steps: Vec<StepReport>,
}

impl ServerRestoreReport {
    fn push(&mut self, app: &str, label: &str, status: StepStatus, detail: impl Into<String>) {
        self.steps.push(StepReport {
            application: app.to_string(),
            label: label.to_string(),
            status,
            detail: detail.into(),
        });
    }

    fn count(&self, status: StepStatus) -> usize {
        self.steps.iter().filter(|s| s.status == status).count()
    }

    /// Nombre d'étapes en échec.
    pub fn failed(&self) -> usize {
        self.count(StepStatus::Failed)
    }

    /// Nombre d'étapes réussies.
    pub fn done(&self) -> usize {
        self.count(StepStatus::Done)
    }

    /// Texte lisible du bilan, groupé par application.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let title = if self.dry_run {
            format!(
                "Simulation de restauration depuis le serveur '{}' (rien n'est modifié)",
                self.server
            )
        } else {
            format!(
                "Restauration depuis le serveur '{}' vers cette machine",
                self.server
            )
        };
        out.push_str(&title);
        out.push('\n');

        let mut by_app: BTreeMap<&str, Vec<&StepReport>> = BTreeMap::new();
        for s in &self.steps {
            by_app.entry(s.application.as_str()).or_default().push(s);
        }
        for (app, steps) in by_app {
            out.push_str(&format!("\n{}\n", app));
            for s in steps {
                let icon = match s.status {
                    StepStatus::Done => "✅",
                    StepStatus::Failed => "❌",
                    StepStatus::Skipped => "⏭️ ",
                    StepStatus::Planned => "📝",
                };
                out.push_str(&format!("  {} {} — {}\n", icon, s.label, s.detail));
            }
        }
        out.push_str(&format!(
            "\nRésumé : {} étape(s) — {} réussie(s), {} échec(s), {} ignorée(s), {} prévue(s)\n",
            self.steps.len(),
            self.done(),
            self.failed(),
            self.count(StepStatus::Skipped),
            self.count(StepStatus::Planned)
        ));
        out
    }
}

/// Ligne de listing : dernier artefact disponible pour un profil.
#[derive(Debug, Clone)]
pub struct ListItem {
    pub profile: String,
    pub profile_type: ProfileType,
    pub latest: Option<String>,
}

/// Contenu restaurable d'un serveur, par application.
#[derive(Debug, Clone, Default)]
pub struct ServerListing {
    pub server: String,
    pub applications: BTreeMap<String, Vec<ListItem>>,
    pub config_profiles: Vec<String>,
}

impl ServerListing {
    /// Texte lisible du listing.
    pub fn render(&self) -> String {
        let mut out = format!(
            "Sauvegardes disponibles pour le serveur '{}'\n",
            self.server
        );
        for (app, items) in &self.applications {
            out.push_str(&format!("\n{}\n", app));
            for it in items {
                match &it.latest {
                    Some(f) => out.push_str(&format!(
                        "  ✅ {} ({}) — dernière : {}\n",
                        it.profile,
                        it.profile_type.label(),
                        f
                    )),
                    None => out.push_str(&format!(
                        "  ❌ {} ({}) — aucune sauvegarde trouvée\n",
                        it.profile,
                        it.profile_type.label()
                    )),
                }
            }
        }
        if !self.config_profiles.is_empty() {
            out.push_str(&format!(
                "\nConfiguration (dépôt restic) : {}\n",
                self.config_profiles.join(", ")
            ));
        }
        out
    }
}

/// Interprète une date `--before` : `YYYY-MM-DD` (fin de journée), `YYYY-MM-DD_HH-MM-SS`
/// ou RFC 3339. Toutes en UTC, comme l'horodatage des sauvegardes.
pub fn parse_before(value: &str) -> DomainResult<DateTime<Utc>> {
    let v = value.trim();
    if let Ok(d) = NaiveDate::parse_from_str(v, "%Y-%m-%d") {
        let dt = d.and_hms_opt(23, 59, 59).expect("heure valide");
        return Ok(Utc.from_utc_datetime(&dt));
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(v, TIMESTAMP_FORMAT) {
        return Ok(Utc.from_utc_datetime(&dt));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(v) {
        return Ok(dt.with_timezone(&Utc));
    }
    Err(DomainError::Config(format!(
        "Date '{}' invalide : formats acceptés YYYY-MM-DD, YYYY-MM-DD_HH-MM-SS ou RFC 3339 (UTC)",
        value
    )))
}

/// Extensions d'artefact attendues selon le type de profil.
fn artifact_extensions(kind: ProfileType) -> &'static [&'static str] {
    match kind {
        ProfileType::Postgres => &["dump"],
        ProfileType::Mysql | ProfileType::Mariadb => &["sql", "sql.gz", "sql.zst"],
        ProfileType::Mongo => &["archive", "archive.gz"],
        ProfileType::Filesystem => &["tar", "tar.gz", "tar.zst"],
        ProfileType::Restic => &[],
    }
}

/// Date d'une sauvegarde si `file_name` est un artefact de ce profil.
///
/// Formats acceptés :
/// - `<horodatage>_<profil>_backup.<ext>`
/// - `<horodatage>_<profil>_<sgbd-version>_backup.<ext>`
fn artifact_timestamp(file_name: &str, profile: &BackupProfile) -> Option<NaiveDateTime> {
    if file_name.len() <= TIMESTAMP_LEN + 1 || !file_name.is_char_boundary(TIMESTAMP_LEN) {
        return None;
    }
    let (stamp, rest) = file_name.split_at(TIMESTAMP_LEN);
    let ts = NaiveDateTime::parse_from_str(stamp, TIMESTAMP_FORMAT).ok()?;
    let rest = rest.strip_prefix('_')?;
    let rest = rest.strip_prefix(profile.name.as_str())?;
    let ext = artifact_backup_extension(rest)?;
    artifact_extensions(profile.profile_type)
        .contains(&ext)
        .then_some(ts)
}

fn artifact_backup_extension(rest_after_profile: &str) -> Option<&str> {
    if let Some(ext) = rest_after_profile.strip_prefix("_backup.") {
        return Some(ext);
    }
    let rest = rest_after_profile.strip_prefix('_')?;
    let (tag, ext) = rest.rsplit_once("_backup.")?;
    let is_dbms_tag = ["postgres-", "mysql-", "mariadb-", "mongo-", "mongodb-"]
        .iter()
        .any(|p| tag.starts_with(p));
    if is_dbms_tag {
        Some(ext)
    } else {
        None
    }
}

/// Dernier artefact d'un profil parmi `files`, éventuellement antérieur à `before`.
fn pick_latest(
    files: &[String],
    profile: &BackupProfile,
    before: Option<DateTime<Utc>>,
) -> Option<String> {
    files
        .iter()
        .filter_map(|f| artifact_timestamp(f, profile).map(|ts| (ts, f)))
        .filter(|(ts, _)| {
            before
                .map(|b| Utc.from_utc_datetime(ts) <= b)
                .unwrap_or(true)
        })
        .max_by_key(|(ts, _)| *ts)
        .map(|(_, f)| f.clone())
}

/// Vrai si le chemin existe et n'est pas un dossier vide.
fn exists_non_empty(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => fs::read_dir(path)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false),
        Ok(_) => true,
        Err(_) => false,
    }
}

fn is_database(kind: ProfileType) -> bool {
    matches!(
        kind,
        ProfileType::Postgres | ProfileType::Mysql | ProfileType::Mariadb | ProfileType::Mongo
    )
}

/// Source de configuration (dépôt restic téléchargé) prête à être restaurée.
struct ConfigSource {
    profile: BackupProfile,
    snapshot: String,
    discovered: Vec<String>,
}

/// Action de restauration d'applications depuis les sauvegardes d'un serveur.
pub struct ServerRestoreAction<'a> {
    executor: &'a dyn CommandExecutor,
    storage: &'a dyn StorageEngine,
    db_ready_timeout: Duration,
    db_ready_poll: Duration,
}

impl<'a> ServerRestoreAction<'a> {
    /// Initialise l'action avec l'exécuteur et le moteur de stockage injectés.
    pub fn new(executor: &'a dyn CommandExecutor, storage: &'a dyn StorageEngine) -> Self {
        Self {
            executor,
            storage,
            db_ready_timeout: Duration::from_secs(DB_READY_WAIT_SECS),
            db_ready_poll: Duration::from_secs(DB_READY_POLL_SECS),
        }
    }

    /// Ajuste l'attente de disponibilité des bases (délai maximal, intervalle entre sondes).
    pub fn with_db_ready_wait(mut self, timeout: Duration, poll: Duration) -> Self {
        self.db_ready_timeout = timeout;
        self.db_ready_poll = poll;
        self
    }

    fn storage_cfg<'c>(&self, config: &'c AppConfig) -> DomainResult<&'c RemoteStorageConfig> {
        config.settings.storage.as_ref().ok_or_else(|| {
            DomainError::Config(
                "Stockage distant non configuré ('settings.storage') : restauration depuis S3 impossible".to_string(),
            )
        })
    }

    /// Dossier distant d'un profil, transposé vers le serveur demandé.
    fn remote_dir_for(
        &self,
        config: &AppConfig,
        profile: &BackupProfile,
        server: &str,
    ) -> DomainResult<String> {
        let remote = profile.destination.remote.clone().or_else(|| {
            let storage = config.settings.storage.as_ref()?;
            if profile.profile_type == ProfileType::Restic {
                storage
                    .config_remote
                    .clone()
                    .or_else(|| Some(storage.remote.clone()))
            } else {
                Some(storage.remote.clone())
            }
        }).ok_or_else(|| {
            DomainError::Config(format!(
                "Profil '{}' : aucune cible distante (ni 'destination.remote' ni 'settings.storage.remote/config_remote')",
                profile.name
            ))
        })?;
        config.remote_for_server(&remote, server)
    }

    /// Dossier distant global (`settings.storage.remote`) transposé vers le serveur demandé.
    fn remote_dir_for_global(&self, config: &AppConfig, server: &str) -> DomainResult<String> {
        let cfg = self.storage_cfg(config)?;
        config.remote_for_server(&cfg.remote, server)
    }

    /// Liste ce qui est restaurable pour un serveur (dernier artefact par profil).
    pub fn list(&self, config: &AppConfig, server: &str) -> DomainResult<ServerListing> {
        let cfg = self.storage_cfg(config)?;
        let extra = cfg.rclone_args();
        let mut cache: HashMap<String, Vec<String>> = HashMap::new();
        let mut listing = ServerListing {
            server: server.to_string(),
            ..Default::default()
        };

        for (app, profiles) in config.applications() {
            let mut items = Vec::new();
            for p in profiles {
                let dir = self.remote_dir_for(config, p, server)?;
                if !cache.contains_key(&dir) {
                    let files = self.storage.list_remote_files(&dir, &extra)?;
                    cache.insert(dir.clone(), files);
                }
                items.push(ListItem {
                    profile: p.name.clone(),
                    profile_type: p.profile_type,
                    latest: pick_latest(&cache[&dir], p, None),
                });
            }
            listing.applications.insert(app, items);
        }
        for rp in config.config_profiles() {
            listing.config_profiles.push(rp.name.clone());
        }
        Ok(listing)
    }

    /// Exécute la restauration demandée et retourne le bilan détaillé.
    pub fn execute(
        &self,
        config: &AppConfig,
        opts: &ServerRestoreOptions,
    ) -> DomainResult<ServerRestoreReport> {
        let cfg = self.storage_cfg(config)?;
        let extra = cfg.rclone_args();
        config.current_server_name().ok_or_else(|| {
            DomainError::Config(
                "Nom du serveur courant introuvable : renseigner 'settings.storage.server_name' ou une cible 'remote' de la forme <racine>/<serveur>/<dossier>".to_string(),
            )
        })?;

        let requested: Vec<String> = opts
            .application
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if requested.is_empty() {
            return Err(DomainError::Config(
                "Aucune application indiquée (--application <nom|all>)".to_string(),
            ));
        }
        let all = requested.iter().any(|a| a.eq_ignore_ascii_case("all"));
        if all && requested.len() > 1 {
            return Err(DomainError::Config(
                "'all' ne se combine pas avec d'autres applications".to_string(),
            ));
        }
        if opts.include_system && !all {
            return Err(DomainError::Config(
                "--include-system n'est utilisable qu'avec --application all".to_string(),
            ));
        }
        if opts.include_system && !opts.force && !opts.dry_run {
            return Err(DomainError::Config(
                "--include-system écrase des fichiers système (/etc, crontab...) : ajouter --force pour confirmer".to_string(),
            ));
        }

        // Contrôle préalable : le serveur demandé existe-t-il sur le stockage distant ?
        // (évite plusieurs minutes de tentatives rclone sur un nom de serveur erroné)
        let probe_remote = self.remote_dir_for_global(config, &opts.server)?;
        self.storage
            .list_remote_files(&probe_remote, &extra)
            .map_err(|e| {
                DomainError::Storage(format!(
                    "Serveur '{}' introuvable ou inaccessible sur le stockage distant ({}) : {}",
                    opts.server, probe_remote, e
                ))
            })?;

        let known = config.applications();
        let mut report = ServerRestoreReport {
            server: opts.server.clone(),
            dry_run: opts.dry_run,
            steps: Vec::new(),
        };

        // Toujours un sous-dossier dédié : il est supprimé en fin de restauration, il ne doit donc
        // jamais être le dossier fourni par `--work-dir` lui-même (ex: /tmp, /root).
        let work_dir = opts
            .work_dir
            .clone()
            .unwrap_or_else(|| config.settings.backup_directory.clone())
            .join(format!(".restore-{}", opts.server));

        // Helper: résolution insensible à la casse vers le nom canonique (connu ou découvert)
        let canonical = |name: &str,
                         known: &std::collections::BTreeMap<String, Vec<&BackupProfile>>,
                         discovered: &[String]|
         -> String {
            if let Some(k) = known.keys().find(|k| k.eq_ignore_ascii_case(name)) {
                return k.clone();
            }
            if let Some(d) = discovered.iter().find(|d| d.eq_ignore_ascii_case(name)) {
                return d.clone();
            }
            name.to_string()
        };

        // 1. Sources de configuration (dépôts restic) : téléchargement et découverte des applications.
        let mut config_sources: Vec<ConfigSource> = Vec::new();
        let mut names: BTreeSet<String> = if all {
            known.keys().cloned().collect()
        } else {
            requested
                .iter()
                .map(|r| canonical(r, &known, &[]))
                .collect()
        };

        if config.config_profiles().is_empty() {
            report.push(
                "(configuration)",
                "dépôt restic",
                StepStatus::Skipped,
                "aucun profil restic : la configuration (compose, .env) n'est pas restaurée",
            );
        } else if opts.dry_run {
            for rp in config.config_profiles() {
                match self.remote_dir_for(config, rp, &opts.server) {
                    Ok(dir) => report.push(
                        "(configuration)",
                        &format!("dépôt restic '{}'", rp.name),
                        StepStatus::Planned,
                        format!("téléchargement de {} puis restic restore", dir),
                    ),
                    Err(e) => report.push(
                        "(configuration)",
                        &format!("dépôt restic '{}'", rp.name),
                        StepStatus::Failed,
                        e.to_string(),
                    ),
                }
            }
        } else {
            for rp in config.config_profiles() {
                let label = format!("dépôt restic '{}'", rp.name);
                match self.prepare_config_source(config, rp, opts, &work_dir, cfg, &extra) {
                    Ok(src) => {
                        if all {
                            names.extend(src.discovered.iter().cloned());
                        } else {
                            // Re-canonicaliser avec les noms découverts dans le snapshot
                            let discovered_all: Vec<String> = config_sources
                                .iter()
                                .flat_map(|s| s.discovered.iter().cloned())
                                .chain(src.discovered.iter().cloned())
                                .collect();
                            names = requested
                                .iter()
                                .map(|r| canonical(r, &known, &discovered_all))
                                .collect();
                        }
                        config_sources.push(src);
                    }
                    Err(e) => {
                        report.push("(configuration)", &label, StepStatus::Failed, e.to_string())
                    }
                }
            }
        }

        // 2. Contrôle des applications demandées et protection contre l'écrasement.
        let apps_root = config.settings.applications_root.clone();
        let mut approved: Vec<String> = Vec::new();
        for app in &names {
            let known_key = known.keys().find(|k| k.eq_ignore_ascii_case(app));
            let in_profiles = known_key.is_some();
            let discovered_name = config_sources
                .iter()
                .flat_map(|s| s.discovered.iter())
                .find(|d| d.eq_ignore_ascii_case(app));
            let in_snapshot = discovered_name.is_some();
            // Nom canonique : profil connu > découvert dans snapshot > demandé
            let app_canonical = known_key
                .cloned()
                .or_else(|| discovered_name.cloned())
                .unwrap_or_else(|| app.clone());

            if !in_profiles && !in_snapshot && !opts.dry_run {
                report.push(&app_canonical, "application", StepStatus::Failed,
                    format!("introuvable : aucun profil '{}' et aucun dossier {}/{} dans la configuration sauvegardée de '{}'",
                        app_canonical, apps_root.display(), app_canonical, opts.server));
                continue;
            }
            let mut present: Vec<PathBuf> = Vec::new();
            let app_dir = resolve_app_dir(
                &apps_root,
                &app_canonical,
                discovered_name.map(|d| d.as_str()),
            );
            if exists_non_empty(&app_dir) {
                present.push(app_dir);
            }
            let known_profiles = known_key
                .and_then(|k| known.get(k))
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            for p in known_profiles {
                if p.profile_type == ProfileType::Filesystem {
                    for path in p.source.paths.iter().flatten() {
                        if exists_non_empty(path) {
                            present.push(path.clone());
                        }
                    }
                }
            }
            if !present.is_empty() && !opts.force && !opts.dry_run {
                let list: Vec<String> = present.iter().map(|p| p.display().to_string()).collect();
                report.push(
                    &app_canonical,
                    "protection",
                    StepStatus::Failed,
                    format!(
                        "déjà présente sur cette machine ({}) : ajouter --force pour écraser",
                        list.join(", ")
                    ),
                );
                continue;
            }
            if !present.is_empty() && opts.dry_run && !opts.force {
                report.push(
                    &app_canonical,
                    "protection",
                    StepStatus::Planned,
                    "déjà présente sur cette machine : --force serait nécessaire pour l'écraser",
                );
            }
            approved.push(app_canonical);
        }

        // 3. Configuration : un seul restic restore par dépôt, limité aux applications approuvées.
        for src in &config_sources {
            let label = format!("configuration ({})", src.profile.name);
            let includes: Vec<String> = if opts.include_system {
                Vec::new()
            } else {
                approved
                    .iter()
                    .filter(|a| src.discovered.iter().any(|d| d.eq_ignore_ascii_case(a)))
                    .map(|a| {
                        let dir_name = src
                            .discovered
                            .iter()
                            .find(|d| d.eq_ignore_ascii_case(a))
                            .unwrap_or(a);
                        apps_root.join(dir_name).display().to_string()
                    })
                    .collect()
            };
            if !opts.include_system && includes.is_empty() {
                continue;
            }
            let provider = ResticProvider::new(self.executor);
            let res =
                provider.restore_filtered(&src.profile, &src.snapshot, Path::new("/"), &includes);
            let scope = if opts.include_system {
                "snapshot complet".to_string()
            } else {
                includes.join(", ")
            };
            match res {
                Ok(()) => {
                    for app in &approved {
                        if opts.include_system
                            || src.discovered.iter().any(|d| d.eq_ignore_ascii_case(app))
                        {
                            report.push(
                                app,
                                &label,
                                StepStatus::Done,
                                format!("snapshot {} restauré ({})", short(&src.snapshot), scope),
                            );
                        }
                    }
                }
                Err(e) => {
                    for app in &approved {
                        report.push(app, &label, StepStatus::Failed, e.to_string());
                    }
                }
            }
        }

        // 4. Fichiers uploadés, démarrage, bases de données — application par application.
        let mut remote_cache: HashMap<String, Vec<String>> = HashMap::new();
        for app in &approved {
            let profiles: Vec<&BackupProfile> = known
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(app))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();

            if profiles.is_empty() {
                report.push(app, "bases / fichiers uploadés", StepStatus::Skipped,
                    format!("aucun profil pour '{}' dans la configuration utilisée : seule la configuration (compose, .env) est restaurée", app));
            }

            for p in profiles
                .iter()
                .filter(|p| p.profile_type == ProfileType::Filesystem)
            {
                self.restore_uploads(
                    config,
                    p,
                    app,
                    opts,
                    &work_dir,
                    cfg,
                    &extra,
                    &mut remote_cache,
                    &mut report,
                );
            }

            let dbs: Vec<&&BackupProfile> = profiles
                .iter()
                .filter(|p| is_database(p.profile_type))
                .collect();
            if opts.start {
                let discovered = config_sources
                    .iter()
                    .flat_map(|s| s.discovered.iter())
                    .find(|d| d.eq_ignore_ascii_case(app))
                    .map(|d| d.as_str());
                let dir = resolve_app_dir(&apps_root, app, discovered);
                self.start_application(app, &dir, &dbs, opts, &mut report);
            }
            for p in dbs {
                self.restore_database(
                    config,
                    p,
                    app,
                    opts,
                    &work_dir,
                    cfg,
                    &extra,
                    &mut remote_cache,
                    &mut report,
                );
            }
        }

        // 5. Historique et nettoyage.
        if !opts.dry_run {
            let apps_with_steps: BTreeSet<&str> = report
                .steps
                .iter()
                .map(|s| s.application.as_str())
                .collect();
            for app in apps_with_steps {
                let failed = report
                    .steps
                    .iter()
                    .any(|s| s.application == app && s.status == StepStatus::Failed);
                let _ = HistoryAction::record(
                    &config.settings.backup_directory,
                    "restore-server",
                    Some(app),
                    Some(&opts.server),
                    if failed { "FAILURE" } else { "SUCCESS" },
                    &format!("Restauration depuis le serveur '{}'", opts.server),
                );
            }
            if !opts.keep_downloads {
                let _ = fs::remove_dir_all(&work_dir);
            }
        }

        Ok(report)
    }

    /// Télécharge le dépôt restic d'un serveur et détermine le snapshot et les applications présentes.
    fn prepare_config_source(
        &self,
        config: &AppConfig,
        rp: &BackupProfile,
        opts: &ServerRestoreOptions,
        work_dir: &Path,
        cfg: &RemoteStorageConfig,
        extra: &[String],
    ) -> DomainResult<ConfigSource> {
        let remote = self.remote_dir_for(config, rp, &opts.server)?;
        let local_repo = work_dir.join(format!("restic-{}", rp.name));
        self.storage
            .download_dir(&remote, &local_repo, &cfg.config_max_duration, extra)?;

        let mut profile = rp.clone();
        profile.source.restic_repository = Some(local_repo.to_string_lossy().to_string());

        let provider = ResticProvider::new(self.executor);
        let snapshot = provider.pick_snapshot(&profile, opts.before)?;
        let root = config.settings.applications_root.display().to_string();
        let discovered = provider
            .list_child_dirs(&profile, &snapshot, &root)?
            .into_iter()
            .filter_map(|p| p.rsplit('/').next().map(|s| s.to_string()))
            .collect();
        Ok(ConfigSource {
            profile,
            snapshot,
            discovered,
        })
    }

    /// Dossier distant et liste des fichiers (mise en cache) pour un profil.
    fn remote_files(
        &self,
        config: &AppConfig,
        profile: &BackupProfile,
        server: &str,
        extra: &[String],
        cache: &mut HashMap<String, Vec<String>>,
    ) -> DomainResult<(String, Vec<String>)> {
        let dir = self.remote_dir_for(config, profile, server)?;
        if !cache.contains_key(&dir) {
            let files = self.storage.list_remote_files(&dir, extra)?;
            cache.insert(dir.clone(), files);
        }
        Ok((dir.clone(), cache[&dir].clone()))
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_uploads(
        &self,
        config: &AppConfig,
        profile: &BackupProfile,
        app: &str,
        opts: &ServerRestoreOptions,
        work_dir: &Path,
        cfg: &RemoteStorageConfig,
        extra: &[String],
        cache: &mut HashMap<String, Vec<String>>,
        report: &mut ServerRestoreReport,
    ) {
        let label = format!("fichiers uploadés '{}'", profile.name);
        let result: DomainResult<(String, usize)> = (|| {
            let (dir, files) = self.remote_files(config, profile, &opts.server, extra, cache)?;
            let file = pick_latest(&files, profile, opts.before).ok_or_else(|| {
                DomainError::Storage(format!(
                    "aucune archive de '{}' trouvée dans {}",
                    profile.name, dir
                ))
            })?;
            if opts.dry_run {
                return Ok((file, 0));
            }
            // Téléchargement d'un fichier unique (`copyto`) : pas de filtres rclone.
            let local = self.storage.download_file(
                &dir,
                &file,
                &work_dir.join(&profile.name),
                &cfg.upload_max_duration,
                &cfg.rclone_base_args(),
            )?;
            let algo = detect_compression(&local)?;
            // Les chemins sont stockés absolus (sans « / » initial) : extraction à la racine.
            let count =
                FilesystemProvider::new().extract_archive(&local, Path::new("/"), algo, None)?;
            Ok((file, count))
        })();
        match result {
            Ok((file, _)) if opts.dry_run => report.push(
                app,
                &label,
                StepStatus::Planned,
                format!("restaurerait {}", file),
            ),
            Ok((file, count)) => report.push(
                app,
                &label,
                StepStatus::Done,
                format!("{} ({} élément(s))", file, count),
            ),
            Err(e) => report.push(app, &label, StepStatus::Failed, e.to_string()),
        }
    }

    fn start_application(
        &self,
        app: &str,
        dir: &Path,
        dbs: &[&&BackupProfile],
        opts: &ServerRestoreOptions,
        report: &mut ServerRestoreReport,
    ) {
        let label = "démarrage (docker compose up -d)";
        if opts.dry_run {
            report.push(
                app,
                label,
                StepStatus::Planned,
                format!("docker compose --project-directory {} up -d", dir.display()),
            );
            return;
        }
        let dir_str = dir.to_string_lossy().to_string();
        let compose_file = [
            "docker-compose.yml",
            "docker-compose.yaml",
            "compose.yml",
            "compose.yaml",
        ]
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.exists());
        let mut compose_args: Vec<String> = vec!["compose".to_string()];
        if let Some(file) = &compose_file {
            compose_args.push("-f".to_string());
            compose_args.push(file.to_string_lossy().to_string());
        }
        compose_args.push("--project-directory".to_string());
        compose_args.push(dir_str.clone());
        compose_args.extend(["up".to_string(), "-d".to_string()]);
        let compose_args_refs: Vec<&str> = compose_args.iter().map(|s| s.as_str()).collect();
        let res = self
            .executor
            .execute("docker", &compose_args_refs, &[])
            .and_then(|out| {
                if out.success {
                    Ok(())
                } else {
                    Err(DomainError::Execution {
                        command: "docker compose up".to_string(),
                        message: out.stderr.trim().to_string(),
                        exit_code: Some(out.exit_code),
                    })
                }
            });
        match res {
            Ok(()) => {
                for p in dbs {
                    if let Some(c) = &p.source.container_name {
                        self.wait_for_container(c);
                    }
                }
                report.push(app, label, StepStatus::Done, dir_str);
            }
            Err(e) => report.push(app, label, StepStatus::Failed, e.to_string()),
        }
    }

    fn wait_for_container(&self, container: &str) {
        let mut waited = 0;
        while waited < CONTAINER_WAIT_SECS {
            if self
                .executor
                .is_container_running(container)
                .unwrap_or(false)
            {
                return;
            }
            thread::sleep(Duration::from_secs(2));
            waited += 2;
        }
        warn!(
            "[LOG RESTORE] Le conteneur '{}' n'a pas démarré après {} s",
            container, CONTAINER_WAIT_SECS
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_database(
        &self,
        config: &AppConfig,
        profile: &BackupProfile,
        app: &str,
        opts: &ServerRestoreOptions,
        work_dir: &Path,
        cfg: &RemoteStorageConfig,
        extra: &[String],
        cache: &mut HashMap<String, Vec<String>>,
        report: &mut ServerRestoreReport,
    ) {
        let label = format!("base '{}' ({})", profile.name, profile.profile_type.label());
        let apps_root = &config.settings.applications_root;
        let result: DomainResult<String> = (|| {
            let (dir, files) = self.remote_files(config, profile, &opts.server, extra, cache)?;
            let file = pick_latest(&files, profile, opts.before).ok_or_else(|| {
                DomainError::Storage(format!(
                    "aucune sauvegarde de '{}' trouvée dans {}",
                    profile.name, dir
                ))
            })?;
            if opts.dry_run {
                return Ok(file);
            }

            if let Some(container) = &profile.source.container_name {
                if !self.executor.is_container_running(container)? {
                    return Err(DomainError::Config(format!(
                        "le conteneur '{}' n'est pas démarré : lancer `docker compose --project-directory {} up -d` puis relancer la restauration, ou utiliser --start",
                        container,
                        resolve_app_dir(apps_root, app, None).display()
                    )));
                }
                self.wait_for_database_ready(profile, container)?;
            }

            // Téléchargement d'un fichier unique (`copyto`) : pas de filtres rclone.
            let local = self.storage.download_file(
                &dir,
                &file,
                &work_dir.join(&profile.name),
                &cfg.upload_max_duration,
                &cfg.rclone_base_args(),
            )?;
            let db = DatabaseProvider::new(self.executor);
            match profile.profile_type {
                ProfileType::Postgres => db.restore_postgres(profile, &local, None)?,
                ProfileType::Mysql => db.restore_mysql(profile, &local, None)?,
                ProfileType::Mariadb => db.restore_mariadb(profile, &local, None)?,
                ProfileType::Mongo => db.restore_mongo(profile, &local, None)?,
                _ => unreachable!("seuls les profils de base de données arrivent ici"),
            }
            Ok(file)
        })();
        match result {
            Ok(file) if opts.dry_run => report.push(
                app,
                &label,
                StepStatus::Planned,
                format!("restaurerait {}", file),
            ),
            Ok(file) => {
                info!(
                    "[LOG RESTORE] Base '{}' restaurée depuis {}",
                    profile.name, file
                );
                let verify = self.verify_database_restore(profile);
                let detail = match verify {
                    Some(v) if !v.trim().is_empty() => format!("{}\n{}", file, v),
                    _ => file,
                };
                report.push(app, &label, StepStatus::Done, detail)
            }
            Err(e) => report.push(app, &label, StepStatus::Failed, e.to_string()),
        }
    }

    /// Commande (exécutée dans le conteneur) qui réussit quand la base accepte les connexions.
    ///
    /// La sonde passe par TCP (127.0.0.1) : pendant leur initialisation, les images officielles
    /// postgres / mysql / mariadb lancent un serveur temporaire joignable uniquement par socket,
    /// puis l'arrêtent. Restaurer dans ce serveur temporaire échouerait en cours de route.
    /// `mysqladmin ping` renvoie 0 même en cas d'accès refusé : aucun mot de passe n'est requis.
    fn readiness_probe(profile: &BackupProfile) -> Option<String> {
        let src = &profile.source;
        match profile.profile_type {
            ProfileType::Postgres => {
                let user = src.username.as_deref().unwrap_or("postgres");
                Some(format!("pg_isready -q -h 127.0.0.1 -U {}", shell_quote(user)))
            }
            ProfileType::Mysql | ProfileType::Mariadb => Some(
                "if command -v mariadb-admin >/dev/null 2>&1; then A=mariadb-admin; else A=mysqladmin; fi; \
                 \"$A\" ping -h 127.0.0.1 --protocol=TCP --silent --connect-timeout=2"
                    .to_string(),
            ),
            ProfileType::Mongo => Some(
                "if command -v mongosh >/dev/null 2>&1; then M=mongosh; else M=mongo; fi; \
                 \"$M\" --quiet --eval 'db.adminCommand({ping: 1}).ok' >/dev/null"
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Attend que la base du conteneur accepte les connexions (TCP) avant de restaurer.
    ///
    /// Si l'outil de sonde est absent de l'image (code 126/127), l'attente est abandonnée avec
    /// un avertissement et la restauration est tentée quand même.
    fn wait_for_database_ready(
        &self,
        profile: &BackupProfile,
        container: &str,
    ) -> DomainResult<()> {
        let Some(probe) = Self::readiness_probe(profile) else {
            return Ok(());
        };
        let args = ["exec", container, "sh", "-c", probe.as_str()];
        let start = std::time::Instant::now();
        let mut announced = false;
        loop {
            let out = self.executor.execute("docker", &args, &[])?;
            if out.success {
                if announced {
                    info!(
                        "[LOG RESTORE] Base du conteneur '{}' prête après {} s",
                        container,
                        start.elapsed().as_secs()
                    );
                }
                return Ok(());
            }
            if out.exit_code == 126 || out.exit_code == 127 {
                warn!(
                    "[LOG RESTORE] Sonde de disponibilité indisponible dans '{}' ({}) : restauration tentée sans attente",
                    container,
                    out.stderr.trim()
                );
                return Ok(());
            }
            if start.elapsed() >= self.db_ready_timeout {
                return Err(DomainError::Execution {
                    command: "attente de la base".to_string(),
                    message: format!(
                        "la base du conteneur '{}' n'accepte pas les connexions après {} s (docker logs {})",
                        container,
                        self.db_ready_timeout.as_secs(),
                        container
                    ),
                    exit_code: Some(out.exit_code),
                });
            }
            if !announced {
                info!("[LOG RESTORE] Attente de la base du conteneur '{}' (initialisation en cours ?)", container);
                announced = true;
            }
            thread::sleep(self.db_ready_poll);
        }
    }

    /// Vérification best-effort après restauration DB : liste les tables/collections.
    fn verify_database_restore(&self, profile: &BackupProfile) -> Option<String> {
        let src = &profile.source;
        let container = src.container_name.as_deref()?;
        let user = src
            .username
            .as_deref()
            .unwrap_or(match profile.profile_type {
                ProfileType::Postgres => "postgres",
                ProfileType::Mysql | ProfileType::Mariadb => "root",
                ProfileType::Mongo => "admin",
                _ => return None,
            });
        // Mêmes bases par défaut que DatabaseProvider::restore_* : on vérifie la base restaurée.
        let db = src
            .database
            .as_deref()
            .unwrap_or(match profile.profile_type {
                ProfileType::Postgres => "postgres",
                ProfileType::Mysql | ProfileType::Mariadb => "mysql",
                _ => "admin",
            });

        let (cmd, args, envs): (&str, Vec<String>, Vec<(String, String)>) =
            match profile.profile_type {
                ProfileType::Postgres => (
                    "docker",
                    vec![
                        "exec".into(),
                        "-i".into(),
                        "-e".into(),
                        "PGPASSWORD".into(),
                        container.into(),
                        "psql".into(),
                        "-U".into(),
                        user.into(),
                        "-d".into(),
                        db.into(),
                        "-c".into(),
                        "\\dt".into(),
                    ],
                    self.db_password_env(profile),
                ),
                ProfileType::Mysql | ProfileType::Mariadb => {
                    let client = if profile.profile_type == ProfileType::Mariadb {
                        "mariadb"
                    } else {
                        "mysql"
                    };
                    // Mot de passe transmis par MYSQL_PWD (jamais en argument : visible dans `ps`).
                    let envs: Vec<(String, String)> = self
                        .db_password_plain(profile)
                        .map(|p| vec![("MYSQL_PWD".to_string(), p)])
                        .unwrap_or_default();
                    (
                        "docker",
                        vec![
                            "exec".into(),
                            "-i".into(),
                            "-e".into(),
                            "MYSQL_PWD".into(),
                            container.into(),
                            client.into(),
                            "-u".into(),
                            user.into(),
                            db.into(),
                            "-e".into(),
                            "SHOW TABLES;".into(),
                        ],
                        envs,
                    )
                }
                ProfileType::Mongo => {
                    // Sans `database`, mongorestore a restauré toutes les bases : on les liste.
                    let eval = if src.database.is_some() {
                        "db.getCollectionNames().join('\\n')"
                    } else {
                        "db.adminCommand({listDatabases: 1}).databases.map(d => d.name).join('\\n')"
                    };
                    (
                        "docker",
                        vec![
                            "exec".into(),
                            "-i".into(),
                            container.into(),
                            "mongosh".into(),
                            "--quiet".into(),
                            "--eval".into(),
                            eval.into(),
                            db.into(),
                        ],
                        vec![],
                    )
                }
                _ => return None,
            };

        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let env_refs: Vec<(&str, &str)> =
            envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        match self.executor.execute(cmd, &arg_refs, &env_refs) {
            Ok(out) if out.success => {
                let text = out.stdout.trim();
                let preview: String = text.lines().take(20).collect::<Vec<_>>().join("\n");
                let scope = if profile.profile_type == ProfileType::Mongo && src.database.is_none()
                {
                    "toutes les bases"
                } else {
                    db
                };
                Some(format!("Vérification DB ({}):\n{}", scope, preview))
            }
            Ok(out) => Some(format!("Vérification DB échouée: {}", out.stderr.trim())),
            Err(e) => Some(format!("Vérification DB impossible: {}", e)),
        }
    }

    fn db_password_env(&self, profile: &BackupProfile) -> Vec<(String, String)> {
        let src = &profile.source;
        if let Some(env_name) = &src.password_env {
            if let Ok(val) = std::env::var(env_name) {
                if !val.is_empty() {
                    return vec![("PGPASSWORD".to_string(), val)];
                }
            }
        }
        if let Some(file) = &src.password_file {
            if let Ok(val) = std::fs::read_to_string(file) {
                let v = val.trim().to_string();
                if !v.is_empty() {
                    return vec![("PGPASSWORD".to_string(), v)];
                }
            }
        }
        vec![]
    }

    fn db_password_plain(&self, profile: &BackupProfile) -> Option<String> {
        let src = &profile.source;
        if let Some(env_name) = &src.password_env {
            if let Ok(val) = std::env::var(env_name) {
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
        if let Some(file) = &src.password_file {
            if let Ok(val) = std::fs::read_to_string(file) {
                let v = val.trim().to_string();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }

    /// Télécharge `backup.yml` et `.env.backup` du serveur distant depuis son backup de configuration.
    ///
    /// Retourne `(backup_yml_path, env_backup_path_optionnel)`. Les fichiers sont extraits
    /// dans `dest_dir`. Utilise la config bootstrap (stockage/rclone/restic) pour accéder au S3.
    pub fn fetch_remote_config_files(
        &self,
        bootstrap: &AppConfig,
        server: &str,
        dest_dir: &Path,
    ) -> DomainResult<(PathBuf, Option<PathBuf>)> {
        let storage_cfg = self.storage_cfg(bootstrap)?;
        let extra = storage_cfg.rclone_args();

        let config_profiles = bootstrap.config_profiles();
        let rp = config_profiles.first().ok_or_else(|| {
            DomainError::Config(
                "Aucun profil restic dans la config bootstrap : impossible de télécharger backup.yml/.env.backup distant"
                    .to_string(),
            )
        })?;

        // Télécharger le dépôt restic du serveur cible (config_remote, pas le remote des dumps)
        let remote = rp
            .destination
            .remote
            .clone()
            .or_else(|| storage_cfg.config_remote.clone())
            .ok_or_else(|| {
                DomainError::Config(
                    "Aucune cible distante de configuration trouvée (destination.remote du profil restic ou settings.storage.config_remote)".to_string(),
                )
            })?;
        let remote = bootstrap.remote_for_server(&remote, server)?;
        let local_repo = dest_dir.join(format!("restic-config-{}", rp.name));
        self.storage.download_dir(
            &remote,
            &local_repo,
            &storage_cfg.config_max_duration,
            &extra,
        )?;

        let mut profile = (*rp).clone();
        profile.source.restic_repository = Some(local_repo.to_string_lossy().to_string());
        // Utiliser le mot de passe restic de la bootstrap si le fichier local du profil n'existe pas
        if let Some(pwd_file) = &profile.source.restic_password_file {
            if !pwd_file.exists() {
                // garder tel quel; RESTIC_PASSWORD_FILE sera défini par build_envs, restic échouera clairement
                warn!(
                    "[LOG RESTORE] Fichier mot de passe restic introuvable localement: {:?}",
                    pwd_file
                );
            }
        }

        let provider = ResticProvider::new(self.executor);
        let snapshot = provider.pick_snapshot(&profile, None)?;

        let backup_yml = self.find_and_restore_file(
            &provider,
            &profile,
            &snapshot,
            "backup.yml",
            &[
                "/root/backup-script/backup.yml",
                "/etc/infra-manage/backup.yml",
            ],
            dest_dir,
        )?;

        let env_backup = self
            .find_and_restore_file(
                &provider,
                &profile,
                &snapshot,
                ".env.backup",
                &[
                    "/root/backup-script/.env.backup",
                    "/etc/infra-manage/.env.backup",
                ],
                dest_dir,
            )
            .ok();

        Ok((backup_yml, env_backup))
    }

    fn find_and_restore_file(
        &self,
        provider: &ResticProvider<'_>,
        profile: &BackupProfile,
        snapshot: &str,
        filename: &str,
        preferred_paths: &[&str],
        dest_dir: &Path,
    ) -> DomainResult<PathBuf> {
        // Essayer les chemins préférés d'abord, sinon restic find
        let mut candidates: Vec<String> = preferred_paths.iter().map(|s| s.to_string()).collect();
        if let Ok(found) = provider.find_in_snapshot(profile, snapshot, filename) {
            for p in found {
                if !candidates.iter().any(|c| c == &p) {
                    candidates.push(p);
                }
            }
        }

        // Tenter de restaurer chaque candidat; on garde le premier qui existe après restore
        for candidate in &candidates {
            let restore_target = dest_dir.join("extracted");
            let _ = fs::create_dir_all(&restore_target);
            let includes = vec![candidate.clone()];
            if provider
                .restore_filtered(profile, snapshot, &restore_target, &includes)
                .is_ok()
            {
                // restic restore --target <dir> recrée le chemin complet sous <dir>
                let restored = restore_target.join(candidate.trim_start_matches('/'));
                if restored.exists() {
                    let out = dest_dir.join(filename);
                    let _ = fs::create_dir_all(dest_dir);
                    fs::copy(&restored, &out)?;
                    return Ok(out);
                }
            }
        }

        Err(DomainError::Storage(format!(
            "Fichier '{}' introuvable dans le snapshot de configuration (candidats: {})",
            filename,
            candidates.join(", ")
        )))
    }
}

/// Dossier d'une application sous `apps_root`, résolu sans tenir compte de la casse :
/// le profil `Redmine` correspond au dossier `/opt/redmine` (nom découvert dans le snapshot,
/// sinon dossier existant sur le disque, sinon `apps_root/<app>`).
fn resolve_app_dir(apps_root: &Path, app: &str, discovered: Option<&str>) -> PathBuf {
    if let Some(d) = discovered {
        return apps_root.join(d);
    }
    if let Ok(entries) = fs::read_dir(apps_root) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case(app) && e.path().is_dir() {
                return e.path();
            }
        }
    }
    apps_root.join(app)
}

/// Protège une valeur pour l'insérer dans une commande `sh -c`.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Raccourcit un identifiant de snapshot pour l'affichage.
fn short(snapshot: &str) -> &str {
    if snapshot.len() > 8 {
        &snapshot[..8]
    } else {
        snapshot
    }
}
