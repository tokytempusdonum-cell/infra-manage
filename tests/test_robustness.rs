//! Robustesse du stockage (index corrompu) et de l'exécuteur réel (sortie d'erreur volumineuse).

mod common;
use common::TestEnvironment;

use chrono::Utc;
use std::fs;

use backup_cli::core::abstract_traits::{CommandExecutor, StorageEngine};
use backup_cli::core::model::{BackupMetadata, BackupStatus, CompressionAlgorithm, ProfileType};
use backup_cli::providers::command_executor::SystemCommandExecutor;

fn meta(env: &TestEnvironment, id: &str, profile: &str) -> BackupMetadata {
    let file = env.backup_dir.join(format!("{}.dump", id));
    fs::write(&file, "dump").unwrap();
    BackupMetadata {
        id: id.to_string(),
        profile_name: profile.to_string(),
        profile_type: ProfileType::Postgres,
        created_at: Utc::now(),
        file_path: file,
        file_size: 4,
        checksum_sha256: "h".to_string(),
        compression: CompressionAlgorithm::None,
        status: BackupStatus::Success,
        duration_seconds: 1.0,
    }
}

#[test]
fn test_corrupt_manifest_is_rebuilt_instead_of_emptied() {
    let env = TestEnvironment::new();
    let storage = env.storage();
    storage
        .save_metadata(
            &env.backup_dir,
            &meta(&env, "2026-11-01_01-00-00_authentik_backup", "authentik"),
        )
        .unwrap();
    storage
        .save_metadata(
            &env.backup_dir,
            &meta(&env, "2026-11-02_01-00-00_authentik_backup", "authentik"),
        )
        .unwrap();

    fs::write(env.backup_dir.join("manifest.json"), "{ tronqué").unwrap();
    storage
        .save_metadata(
            &env.backup_dir,
            &meta(&env, "2026-11-03_01-00-00_authentik_backup", "authentik"),
        )
        .unwrap();

    let list = storage
        .list_backups(&env.backup_dir, Some("authentik"))
        .unwrap();
    assert_eq!(
        list.len(),
        3,
        "les anciennes sauvegardes doivent rester indexées : {:#?}",
        list
    );
    assert!(env.backup_dir.join("manifest.json.corrupt").exists());
}

#[test]
fn test_execute_to_file_does_not_block_on_large_stderr() {
    let env = TestEnvironment::new();
    let out = env.backup_dir.join("out.bin");
    // 256 Ko sur stderr : bloquerait si stderr n'était lu qu'après la fin du processus.
    let script = "head -c 262144 /dev/zero | tr '\\0' 'e' >&2; echo data";
    let (tx, rx) = std::sync::mpsc::channel();
    let out_clone = out.clone();
    std::thread::spawn(move || {
        let r =
            SystemCommandExecutor::new().execute_to_file("sh", &["-c", script], &[], &out_clone);
        let _ = tx.send(r.map_err(|e| e.to_string()));
    });
    let size = rx
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("execute_to_file bloqué par une sortie d'erreur volumineuse")
        .expect("commande réussie");
    assert_eq!(size, 5);
    assert_eq!(fs::read_to_string(&out).unwrap(), "data\n");
}

#[test]
fn test_create_archive_reports_write_errors_instead_of_truncating() {
    use backup_cli::core::model::CompressionConfig;
    use backup_cli::providers::filesystem_provider::FilesystemProvider;

    let full = std::path::Path::new("/dev/full");
    if !full.exists() {
        return; // /dev/full (écritures en ENOSPC) indisponible sur cette plateforme
    }
    let env = TestEnvironment::new();
    let src = env.temp_dir.path().join("small");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), "petit fichier").unwrap();

    // Archive de quelques Ko : elle tient dans le tampon d'écriture, l'erreur n'apparaît qu'au vidage.
    for compression in [
        None,
        Some(CompressionConfig {
            enabled: true,
            algorithm: CompressionAlgorithm::Gzip,
            level: None,
        }),
        Some(CompressionConfig {
            enabled: true,
            algorithm: CompressionAlgorithm::Zstd,
            level: None,
        }),
    ] {
        let res = FilesystemProvider::new().create_archive(
            &[src.clone()],
            full,
            &[],
            compression.as_ref(),
        );
        assert!(
            res.is_err(),
            "disque plein non détecté ({:?})",
            compression.map(|c| c.algorithm)
        );
    }
}
