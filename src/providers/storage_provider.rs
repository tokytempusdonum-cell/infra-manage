//! Adaptateur de stockage local et distant (manifeste, hash, rclone/S3).

use chrono::{DateTime, Utc};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use super::index_lock::{with_index_lock, INDEX_LOCK_FILENAME};
use crate::core::abstract_traits::{CommandExecutor, StorageEngine};
use crate::core::exceptions::{DomainError, DomainResult};
use crate::core::model::{BackupMetadata, BackupStatus, CompressionAlgorithm, ProfileType};

/// Nom conventionnel du fichier d'index des métadonnées de sauvegarde.
pub const MANIFEST_FILENAME: &str = "manifest.json";

/// Implémentation du moteur de stockage avec gestion d'index local et synchronisation distante.
pub struct DiskStorageEngine<'a> {
    executor: &'a dyn CommandExecutor,
}

impl<'a> DiskStorageEngine<'a> {
    /// Crée un nouveau moteur de stockage lié à un exécuteur de commandes pour rclone.
    pub fn new(executor: &'a dyn CommandExecutor) -> Self {
        Self { executor }
    }

    /// Charge ou initialise l'index de métadonnées situé dans le dossier de sauvegarde.
    fn load_manifest(&self, base_dir: &Path) -> DomainResult<Vec<BackupMetadata>> {
        let manifest_path = base_dir.join(MANIFEST_FILENAME);
        if !manifest_path.exists() {
            return Ok(Vec::new());
        }

        let file = File::open(&manifest_path)?;
        let reader = BufReader::new(file);
        match serde_json::from_reader::<_, Vec<BackupMetadata>>(reader) {
            Ok(list) => Ok(list),
            Err(e) => {
                // Un index illisible ne doit jamais être remplacé par une liste vide : la sauvegarde
                // suivante réécrirait l'index avec une seule entrée et les autres archives
                // échapperaient à la rétention. On conserve une copie et on reconstruit l'index.
                let corrupt = base_dir.join(format!("{}.corrupt", MANIFEST_FILENAME));
                let _ = fs::copy(&manifest_path, &corrupt);
                warn!(
                    "[LOG STORAGE] Index {:?} illisible ({}) : copie dans {:?}, reconstruction depuis le dossier",
                    manifest_path, e, corrupt
                );
                Ok(self.scan_directory(base_dir))
            }
        }
    }

    /// Reconstruit la liste des sauvegardes en analysant les fichiers du dossier.
    fn scan_directory(&self, base_dir: &Path) -> Vec<BackupMetadata> {
        let mut list = Vec::new();
        let Ok(entries) = fs::read_dir(base_dir) else {
            return list;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let file_name = path
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();

            if file_name.ends_with(".part")
                || file_name.ends_with(".sha256")
                || file_name.starts_with(MANIFEST_FILENAME)
                || file_name == INDEX_LOCK_FILENAME
                || file_name.ends_with(".json")
                || file_name.ends_with(".log")
                || file_name.starts_with('.')
                || !path.is_file()
            {
                continue;
            }

            let id = file_name
                .split('.')
                .next()
                .unwrap_or(&file_name)
                .to_string();
            // `<AAAA-MM-JJ_HH-MM-SS>_<profil>_backup` -> `<profil>`
            // `<AAAA-MM-JJ_HH-MM-SS>_<profil>_<sgbd-version>_backup` -> `<profil>`
            let profile_name = id
                .get(20..)
                .and_then(|rest| rest.strip_suffix("_backup"))
                .map(strip_dbms_version_suffix)
                .filter(|p| !p.is_empty())
                .map(|p| p.to_string())
                .unwrap_or_else(|| id.clone());

            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let created_at: DateTime<Utc> = entry
                .metadata()
                .and_then(|m| m.created().or_else(|_| m.modified()))
                .map(DateTime::from)
                .unwrap_or_else(|_| Utc::now());

            // Lecture du .sha256 compagnon si disponible
            let sha_companion = PathBuf::from(format!("{}.sha256", path.display()));
            let hash = if sha_companion.exists() {
                fs::read_to_string(&sha_companion)
                    .ok()
                    .and_then(|c| c.split_whitespace().next().map(|s| s.to_string()))
                    .unwrap_or_default()
            } else {
                String::new()
            };

            let guessed_type = if file_name.ends_with(".dump") {
                ProfileType::Postgres
            } else if file_name.ends_with(".archive.gz") || file_name.ends_with(".archive") {
                ProfileType::Mongo
            } else if file_name.contains(".sql") {
                ProfileType::Mysql
            } else {
                ProfileType::Filesystem
            };
            let compression = if file_name.ends_with(".gz") {
                CompressionAlgorithm::Gzip
            } else if file_name.ends_with(".zst") {
                CompressionAlgorithm::Zstd
            } else {
                CompressionAlgorithm::None
            };

            list.push(BackupMetadata {
                id,
                profile_name,
                profile_type: guessed_type,
                created_at,
                file_path: path,
                file_size: size,
                checksum_sha256: hash,
                compression,
                status: BackupStatus::Success,
                duration_seconds: 0.0,
            });
        }
        list
    }

    /// Écrit l'index de métadonnées sur le disque de façon atomique.
    fn write_manifest(&self, base_dir: &Path, list: &[BackupMetadata]) -> DomainResult<()> {
        let manifest_path = base_dir.join(MANIFEST_FILENAME);
        let temp_path = base_dir.join(format!("{}.part", MANIFEST_FILENAME));

        let file = File::create(&temp_path)?;
        let writer = BufWriter::new(file);
        serde_json::to_writer_pretty(writer, list)?;

        fs::rename(temp_path, manifest_path)?;
        Ok(())
    }
}

fn strip_dbms_version_suffix(profile_part: &str) -> &str {
    const PREFIXES: [&str; 4] = ["_postgres-", "_mysql-", "_mariadb-", "_mongo-"];
    let mut cut: Option<usize> = None;
    for prefix in PREFIXES {
        if let Some(idx) = profile_part.rfind(prefix) {
            if cut.map(|c| idx > c).unwrap_or(true) {
                cut = Some(idx);
            }
        }
    }
    match cut {
        Some(idx) => &profile_part[..idx],
        None => profile_part,
    }
}

impl<'a> StorageEngine for DiskStorageEngine<'a> {
    fn save_metadata(&self, base_dir: &Path, metadata: &BackupMetadata) -> DomainResult<()> {
        debug!(
            "[LOG STORAGE] Enregistrement des métadonnées de la sauvegarde '{}'",
            metadata.id
        );

        fs::create_dir_all(base_dir).map_err(|e| {
            DomainError::Storage(format!(
                "Impossible de créer le dossier {:?} : {}",
                base_dir, e
            ))
        })?;

        with_index_lock(base_dir, || {
            let mut list = self.load_manifest(base_dir)?;

            // Remplacement ou ajout
            if let Some(pos) = list.iter().position(|m| m.id == metadata.id) {
                list[pos] = metadata.clone();
            } else {
                list.push(metadata.clone());
            }

            self.write_manifest(base_dir, &list)
        })?;

        // Écriture du fichier compagnon .sha256 à côté de l'archive (standard Unix)
        let sha_path = PathBuf::from(format!("{}.sha256", metadata.file_path.display()));
        if let Some(file_name) = metadata.file_path.file_name() {
            let content = format!(
                "{}  {}\n",
                metadata.checksum_sha256,
                file_name.to_string_lossy()
            );
            let mut sha_file = File::create(&sha_path)?;
            sha_file.write_all(content.as_bytes())?;
            debug!("[LOG STORAGE] Fichier d'empreinte généré : {:?}", sha_path);
        }

        Ok(())
    }

    fn list_backups(
        &self,
        base_dir: &Path,
        profile: Option<&str>,
    ) -> DomainResult<Vec<BackupMetadata>> {
        if !base_dir.exists() {
            return Ok(Vec::new());
        }

        let mut list = self.load_manifest(base_dir)?;

        // Si l'index est vide ou inexistant, on reconstruit dynamiquement depuis le dossier
        if list.is_empty() {
            debug!("[LOG STORAGE] Index manifest vide, analyse directe du dossier");
            list = self.scan_directory(base_dir);
        }

        if let Some(prof) = profile {
            list.retain(|m| m.profile_name.eq_ignore_ascii_case(prof));
        }

        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(list)
    }

    fn find_backup(&self, base_dir: &Path, id: &str) -> DomainResult<Option<BackupMetadata>> {
        let all = self.list_backups(base_dir, None)?;
        for item in all {
            if item.id == id
                || item
                    .file_path
                    .file_name()
                    .map(|f| f.to_string_lossy() == id)
                    .unwrap_or(false)
            {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    fn delete_backup(&self, base_dir: &Path, metadata: &BackupMetadata) -> DomainResult<()> {
        info!(
            "[LOG STORAGE] Suppression physique de la sauvegarde '{}' ({:?})",
            metadata.id, metadata.file_path
        );

        if metadata.file_path.exists() {
            let _ = fs::remove_file(&metadata.file_path);
        }

        let sha_path = PathBuf::from(format!("{}.sha256", metadata.file_path.display()));
        if sha_path.exists() {
            let _ = fs::remove_file(sha_path);
        }

        with_index_lock(base_dir, || {
            let mut list = self.load_manifest(base_dir)?;
            list.retain(|m| m.id != metadata.id);
            self.write_manifest(base_dir, &list)
        })
    }

    fn upload_to_remote(
        &self,
        local_path: &Path,
        remote_target: &str,
        is_sync: bool,
        timeout: &str,
        extra_args: &[String],
    ) -> DomainResult<()> {
        let local_str = local_path.to_string_lossy().to_string();
        info!(
            "[LOG STORAGE] Envoi distant rclone vers '{}' (mode: {}, timeout: {})",
            remote_target,
            if is_sync { "sync" } else { "copyto" },
            timeout
        );

        let cmd_mode = if is_sync { "sync" } else { "copyto" };

        let mut args = vec![
            "-k",
            "60",
            timeout,
            "rclone",
            cmd_mode,
            &local_str,
            remote_target,
            "--contimeout",
            "10s",
            "--timeout",
            "120s",
            "--retries",
            "3",
            "--low-level-retries",
            "10",
            "--s3-upload-concurrency",
            "4",
            "--s3-chunk-size",
            "32M",
        ];

        for extra in extra_args {
            args.push(extra.as_str());
        }

        let output = self.executor.execute("timeout", &args, &[])?;

        if !output.success {
            let err_msg = if output.exit_code == 124 {
                format!(
                    "Dépassement du plafond de durée ({}) lors de l'envoi rclone",
                    timeout
                )
            } else {
                format!(
                    "Échec rclone (code {}) : {}",
                    output.exit_code, output.stderr
                )
            };
            return Err(DomainError::Storage(err_msg));
        }

        info!("[LOG STORAGE] Envoi distant rclone terminé avec succès.");
        Ok(())
    }

    fn list_remote_files(
        &self,
        remote_dir: &str,
        extra_args: &[String],
    ) -> DomainResult<Vec<String>> {
        let mut args = vec!["lsf", remote_dir, "--files-only"];
        for extra in extra_args {
            args.push(extra.as_str());
        }
        let output = self.executor.execute("rclone", &args, &[])?;
        if !output.success {
            return Err(DomainError::Storage(format!(
                "Impossible de lister '{}' (rclone code {}) : {}",
                remote_dir,
                output.exit_code,
                output.stderr.trim()
            )));
        }
        Ok(output
            .stdout
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    }

    fn download_file(
        &self,
        remote_dir: &str,
        file_name: &str,
        local_dir: &Path,
        timeout: &str,
        extra_args: &[String],
    ) -> DomainResult<PathBuf> {
        fs::create_dir_all(local_dir)?;
        let remote_file = format!("{}/{}", remote_dir.trim_end_matches('/'), file_name);
        let local_file = local_dir.join(file_name);
        let local_str = local_file.to_string_lossy().to_string();
        info!("[LOG STORAGE] Téléchargement rclone de '{}'", remote_file);

        self.run_rclone_transfer("copyto", &remote_file, &local_str, timeout, extra_args)?;

        // Vérification de la copie : le fichier doit exister et être identique à la source.
        let local_dir_str = local_dir.to_string_lossy().to_string();
        let include = format!("/{}", file_name);
        self.run_rclone_check(remote_dir, &local_dir_str, Some(&include), extra_args)?;
        Ok(local_file)
    }

    fn download_dir(
        &self,
        remote_dir: &str,
        local_dir: &Path,
        timeout: &str,
        extra_args: &[String],
    ) -> DomainResult<()> {
        fs::create_dir_all(local_dir)?;
        let local_str = local_dir.to_string_lossy().to_string();
        info!(
            "[LOG STORAGE] Téléchargement rclone du dossier '{}'",
            remote_dir
        );

        self.run_rclone_transfer("copy", remote_dir, &local_str, timeout, extra_args)?;
        self.run_rclone_check(remote_dir, &local_str, None, extra_args)
    }
}

impl<'a> DiskStorageEngine<'a> {
    /// Lance un transfert rclone (copy / copyto) encadré par `timeout`.
    fn run_rclone_transfer(
        &self,
        mode: &str,
        source: &str,
        dest: &str,
        timeout: &str,
        extra_args: &[String],
    ) -> DomainResult<()> {
        let mut args = vec![
            "-k",
            "60",
            timeout,
            "rclone",
            mode,
            source,
            dest,
            "--contimeout",
            "10s",
            "--timeout",
            "120s",
            "--retries",
            "3",
            "--low-level-retries",
            "10",
        ];
        for extra in extra_args {
            args.push(extra.as_str());
        }
        let output = self.executor.execute("timeout", &args, &[])?;
        if !output.success {
            let msg = if output.exit_code == 124 {
                format!(
                    "Dépassement du plafond de durée ({}) lors du téléchargement rclone",
                    timeout
                )
            } else {
                format!(
                    "Échec du téléchargement rclone (code {}) : {}",
                    output.exit_code,
                    output.stderr.trim()
                )
            };
            return Err(DomainError::Storage(msg));
        }
        Ok(())
    }

    /// Vérifie qu'une copie locale est identique à la source distante (rclone check).
    fn run_rclone_check(
        &self,
        remote: &str,
        local: &str,
        include: Option<&str>,
        extra_args: &[String],
    ) -> DomainResult<()> {
        let mut args = vec!["check", remote, local, "--one-way"];
        if let Some(inc) = include {
            args.push("--include");
            args.push(inc);
        }
        for extra in extra_args {
            args.push(extra.as_str());
        }
        let output = self.executor.execute("rclone", &args, &[])?;
        if !output.success {
            return Err(DomainError::Integrity {
                resource: remote.to_string(),
                message: format!(
                    "La copie locale diffère de la source distante (rclone check code {}) : {}",
                    output.exit_code,
                    output.stderr.trim()
                ),
            });
        }
        Ok(())
    }
}
