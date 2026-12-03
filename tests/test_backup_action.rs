//! Tests unitaires avec mocks de l'action de sauvegarde.

mod common;
use common::TestEnvironment;

use backup_cli::actions::backup_action::BackupAction;
use backup_cli::core::abstract_traits::StorageEngine;
use backup_cli::core::model::{
    BackupProfile, ConfigFilesConfig, DestinationConfig, ProfileType, RemoteStorageConfig,
    RetentionPolicy, SourceConfig,
};

#[test]
fn test_backup_postgres_nominal_flow() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    let storage = env.storage();

    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("authentik"), false)
        .expect("Échec sauvegarde postgres");
    assert_eq!(count, 1);

    // Vérification de la création de la sauvegarde dans le stockage
    let backups = storage
        .list_backups(&env.backup_dir, Some("authentik"))
        .expect("Échec listing");
    assert_eq!(backups.len(), 1);

    let backup = &backups[0];
    assert!(backup.file_path.exists());
    assert!(backup.file_size > 0);
    assert!(!backup.checksum_sha256.is_empty());

    // Vérification de l'existence du fichier compagnon .sha256
    let sha_path = std::path::PathBuf::from(format!("{}.sha256", backup.file_path.display()));
    assert!(sha_path.exists());

    // Vérification des notifications
    let notifs = env.notifier.get_messages();
    assert_eq!(notifs.len(), 1);
    assert!(
        notifs[0].contains("1/1 profil sauvegardé"),
        "message inattendu : {}",
        notifs[0]
    );
    assert!(notifs[0].contains("Total : 1 · Réussies : 1 · Échecs : 0"));
}

#[test]
fn test_backup_mysql_nominal_flow() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    let storage = env.storage();

    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("ghost"), false)
        .expect("Échec sauvegarde mysql");
    assert_eq!(count, 1);

    let backups = storage
        .list_backups(&env.backup_dir, Some("ghost"))
        .expect("Échec listing");
    assert_eq!(backups.len(), 1);
    assert!(backups[0].file_path.to_string_lossy().ends_with(".sql.gz"));
}

#[test]
fn test_backup_filesystem_nominal_flow() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    let src_dir = env.populate_dummy_files();
    config.profiles[2].source.paths = Some(vec![src_dir]);

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("configs"), false)
        .expect("Échec sauvegarde filesystem");
    assert_eq!(count, 1);

    let backups = storage
        .list_backups(&env.backup_dir, Some("configs"))
        .expect("Échec listing");
    assert_eq!(backups.len(), 1);
    assert!(backups[0].file_path.to_string_lossy().ends_with(".tar.gz"));
    assert!(backups[0].file_size > 0);
}

#[test]
fn test_backup_aborts_when_docker_container_stopped() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    let storage = env.storage();

    // Simulation conteneur arrêté
    env.executor
        .set_container_running("authentik-postgresql-1", false);

    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let result = action.execute(&config, Some("authentik"), false);
    assert!(
        result.is_err(),
        "La sauvegarde aurait dû échouer car le conteneur est arrêté"
    );

    // Aucune archive valide ne doit être créée
    let backups = storage
        .list_backups(&env.backup_dir, Some("authentik"))
        .unwrap();
    assert_eq!(backups.len(), 0);
}

#[test]
fn test_backup_pre_and_post_commands_executed() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    let marker_file = env.temp_dir.path().join("pre_cmd_marker.txt");
    let marker_str = marker_file.to_string_lossy().to_string();

    config.profiles[0].source.pre_commands = Some(vec![format!("touch {}", marker_str)]);

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("authentik"), false)
        .expect("Échec sauvegarde avec pre_commands");
    assert_eq!(count, 1);

    // Vérifie que l'exécuteur a bien reçu l'appel sh -c
    let calls = env.executor.get_calls();
    let found_pre_cmd = calls
        .iter()
        .any(|c| c.command == "sh" && c.args.contains(&format!("touch {}", marker_str)));
    assert!(found_pre_cmd, "La pré-commande aurait dû être exécutée");
}

#[test]
fn test_single_file_upload_does_not_receive_rclone_filters() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.settings.storage = Some(RemoteStorageConfig {
        rclone_config: Some("/root/.config/rclone/rclone.conf".into()),
        remote: "s3backup:backups/s001/backup".into(),
        config_remote: None,
        upload_max_duration: "6h".into(),
        config_max_duration: "12h".into(),
        // Filtre volontairement présent dans les réglages globaux : il ne doit pas
        // être transmis au `copyto` d'un fichier unique.
        extra_args: Some(vec!["--exclude".into(), "/locks/**".into()]),
        server_name: None,
    });

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    action
        .execute(&config, Some("authentik"), false)
        .expect("Échec sauvegarde postgres");

    let calls = env.executor.get_calls();
    let upload = calls
        .iter()
        .find(|c| c.command == "timeout" && c.args.iter().any(|a| a == "copyto"))
        .expect("aucun envoi rclone copyto enregistré");

    assert!(
        !upload
            .args
            .iter()
            .any(|a| a == "--exclude" || a == "/locks/**"),
        "un filtre rclone a été transmis au copyto : {:?}",
        upload.args
    );
    assert!(
        upload
            .args
            .windows(2)
            .any(|w| w[0] == "--config" && w[1] == "/root/.config/rclone/rclone.conf"),
        "--config manquant dans : {:?}",
        upload.args
    );
}

#[test]
fn test_backup_dry_run_does_not_create_files() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    let storage = env.storage();

    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("authentik"), true)
        .expect("Échec dry-run");
    assert_eq!(count, 1);

    let backups = storage
        .list_backups(&env.backup_dir, Some("authentik"))
        .unwrap();
    assert_eq!(
        backups.len(),
        0,
        "Aucun fichier ne doit être créé en mode simulation (dry-run)"
    );
}

#[test]
fn test_restic_backup_discovers_config_files() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();

    // Arborescence d'application avec fichiers de config à découvrir
    let app_dir = env.temp_dir.path().join("opt/myapp");
    std::fs::create_dir_all(app_dir.join("sub")).unwrap();
    std::fs::write(app_dir.join("docker-compose.yml"), "services: {}\n").unwrap();
    std::fs::write(app_dir.join(".env"), "SECRET=x\n").unwrap();
    std::fs::write(app_dir.join("sub/app.config"), "key=value\n").unwrap();
    std::fs::write(app_dir.join("sub/settings.yaml"), "a: 1\n").unwrap();
    // Fichier qui ne doit pas être découvert
    std::fs::write(app_dir.join("data.bin"), "binary").unwrap();
    // Fichier exclu
    let vol_dir = app_dir.join("volumes");
    std::fs::create_dir_all(&vol_dir).unwrap();
    std::fs::write(vol_dir.join("ignored.yml"), "ignored: true\n").unwrap();

    // Un chemin source existant requis par la validation Restic
    let base_path = env.temp_dir.path().join("etc-config");
    std::fs::create_dir_all(&base_path).unwrap();

    config.settings.applications_root = env.temp_dir.path().join("opt");
    config.profiles = vec![BackupProfile {
        name: "configs".to_string(),
        enabled: true,
        profile_type: ProfileType::Restic,
        schedule: None,
        source: SourceConfig {
            paths: Some(vec![base_path.clone()]),
            restic_repository: Some(
                env.temp_dir
                    .path()
                    .join("repo")
                    .to_string_lossy()
                    .to_string(),
            ),
            restic_password_file: Some(env.temp_dir.path().join("restic.pwd")),
            config_files: Some(ConfigFilesConfig {
                enabled: true,
                patterns: None, // défauts
                search_roots: Some(vec![env.temp_dir.path().join("opt")]),
                exclude: Some(vec!["**/volumes/**".to_string()]),
            }),
            ..Default::default()
        },
        destination: DestinationConfig::default(),
        compression: None,
        retention: Some(RetentionPolicy {
            daily: Some(7),
            ..Default::default()
        }),
        validation: None,
        application: None,
    }];

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("configs"), false)
        .expect("sauvegarde restic avec config_files");
    assert_eq!(count, 1);

    let calls = env.executor.get_calls();
    let backup_call = calls
        .iter()
        .find(|c| c.command == "restic" && c.args.first().map(|a| a == "backup").unwrap_or(false))
        .expect("appel restic backup attendu");

    let args = &backup_call.args;
    assert!(
        args.iter().any(|a| a.ends_with("docker-compose.yml")),
        "docker-compose.yml manquant: {:?}",
        args
    );
    assert!(
        args.iter()
            .any(|a| a.ends_with("/.env") || a == ".env" || a.ends_with("myapp/.env")),
        ".env manquant: {:?}",
        args
    );
    assert!(
        args.iter().any(|a| a.ends_with("app.config")),
        "app.config manquant: {:?}",
        args
    );
    assert!(
        args.iter().any(|a| a.ends_with("settings.yaml")),
        "settings.yaml manquant: {:?}",
        args
    );
    assert!(
        !args.iter().any(|a| a.ends_with("data.bin")),
        "data.bin ne doit pas être sauvegardé: {:?}",
        args
    );
    assert!(
        !args.iter().any(|a| a.ends_with("ignored.yml")),
        "ignored.yml exclu ne doit pas être sauvegardé: {:?}",
        args
    );
}

#[test]
fn test_restic_backup_discovers_named_env_and_symlinks() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();

    // Arborescence d'application avec fichiers de config à découvrir
    let app_dir = env.temp_dir.path().join("opt/myapp");
    std::fs::create_dir_all(app_dir.join("sub")).unwrap();
    std::fs::write(app_dir.join("docker-compose.yml"), "services: {}\n").unwrap();
    std::fs::write(app_dir.join(".env"), "SECRET=x\n").unwrap();
    // Fichier `<nom>.env`, couvert par les motifs par défaut
    std::fs::write(app_dir.join("laravel.env"), "APP_KEY=x\n").unwrap();
    // Lien symbolique vers un fichier situé hors de la racine de découverte
    let shared = env.temp_dir.path().join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("real.env"), "A=1\n").unwrap();
    std::os::unix::fs::symlink(shared.join("real.env"), app_dir.join("linked.env")).unwrap();
    std::fs::write(app_dir.join("sub/app.config"), "key=value\n").unwrap();
    std::fs::write(app_dir.join("sub/settings.yaml"), "a: 1\n").unwrap();
    // Fichier qui ne doit pas être découvert
    std::fs::write(app_dir.join("data.bin"), "binary").unwrap();
    // Fichier exclu
    let vol_dir = app_dir.join("volumes");
    std::fs::create_dir_all(&vol_dir).unwrap();
    std::fs::write(vol_dir.join("ignored.yml"), "ignored: true\n").unwrap();

    // Un chemin source existant requis par la validation Restic
    let base_path = env.temp_dir.path().join("etc-config");
    std::fs::create_dir_all(&base_path).unwrap();

    config.settings.applications_root = env.temp_dir.path().join("opt");
    config.profiles = vec![BackupProfile {
        name: "configs".to_string(),
        enabled: true,
        profile_type: ProfileType::Restic,
        schedule: None,
        source: SourceConfig {
            paths: Some(vec![base_path.clone()]),
            restic_repository: Some(
                env.temp_dir
                    .path()
                    .join("repo")
                    .to_string_lossy()
                    .to_string(),
            ),
            restic_password_file: Some(env.temp_dir.path().join("restic.pwd")),
            config_files: Some(ConfigFilesConfig {
                enabled: true,
                patterns: None, // défauts
                search_roots: Some(vec![env.temp_dir.path().join("opt")]),
                exclude: Some(vec!["**/volumes/**".to_string()]),
            }),
            ..Default::default()
        },
        destination: DestinationConfig::default(),
        compression: None,
        retention: Some(RetentionPolicy {
            daily: Some(7),
            ..Default::default()
        }),
        validation: None,
        application: None,
    }];

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let count = action
        .execute(&config, Some("configs"), false)
        .expect("sauvegarde restic avec config_files");
    assert_eq!(count, 1);

    let calls = env.executor.get_calls();
    let backup_call = calls
        .iter()
        .find(|c| c.command == "restic" && c.args.first().map(|a| a == "backup").unwrap_or(false))
        .expect("appel restic backup attendu");

    let args = &backup_call.args;
    assert!(
        args.iter().any(|a| a.ends_with("myapp/laravel.env")),
        "laravel.env manquant: {:?}",
        args
    );
    assert!(
        args.iter().any(|a| a.ends_with("myapp/linked.env")),
        "lien linked.env manquant: {:?}",
        args
    );
    let target = std::fs::canonicalize(shared.join("real.env")).unwrap();
    assert!(
        args.iter().any(|a| a == &target.to_string_lossy()),
        "cible du lien manquante: {:?}",
        args
    );
}


fn remote_storage() -> RemoteStorageConfig {
    RemoteStorageConfig {
        rclone_config: None,
        remote: "s3backup:backups/s001/backup".into(),
        config_remote: None,
        upload_max_duration: "6h".into(),
        config_max_duration: "12h".into(),
        extra_args: None,
        server_name: None,
    }
}

#[test]
fn test_remote_upload_failure_marks_profile_failed_and_keeps_local_file() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.settings.storage = Some(remote_storage());
    env.executor.set_command_response(
        "timeout",
        backup_cli::core::abstract_traits::ExecutionOutput {
            stdout: String::new(),
            stderr: "Failed to copy: AccessDenied".into(),
            exit_code: 1,
            success: false,
        },
    );
    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    let err = action
        .execute(&config, Some("authentik"), false)
        .expect_err("le profil doit échouer");
    assert!(err.to_string().contains("1 échec"), "{}", err);

    let notifs = env.notifier.get_messages();
    assert!(notifs[0].contains("Échecs : 1"), "{}", notifs[0]);
    assert!(notifs[0].contains("envoi vers"), "{}", notifs[0]);

    // L'archive locale reste disponible.
    let backups = storage
        .list_backups(&env.backup_dir, Some("authentik"))
        .unwrap();
    assert_eq!(backups.len(), 1);
    assert!(backups[0].file_path.exists());
}

#[test]
fn test_post_commands_run_even_when_backup_fails() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    let p = config
        .profiles
        .iter_mut()
        .find(|p| p.name == "authentik")
        .unwrap();
    p.source.pre_commands = Some(vec!["systemctl stop app".into()]);
    p.source.post_commands = Some(vec!["systemctl start app".into()]);
    let container = p
        .source
        .container_name
        .clone()
        .expect("conteneur dans le profil exemple");
    env.executor.set_container_running(&container, false); // le dump échoue

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);
    assert!(action.execute(&config, Some("authentik"), false).is_err());

    let sh: Vec<String> = env
        .executor
        .get_calls()
        .into_iter()
        .filter(|c| c.command == "sh")
        .map(|c| c.args[1].clone())
        .collect();
    assert_eq!(
        sh,
        vec![
            "systemctl stop app".to_string(),
            "systemctl start app".to_string()
        ]
    );
}

fn restic_profile(
    repo: &str,
    path: Option<std::path::PathBuf>,
    src_path: std::path::PathBuf,
    pwd: std::path::PathBuf,
) -> BackupProfile {
    BackupProfile {
        name: "configs".to_string(),
        enabled: true,
        profile_type: ProfileType::Restic,
        schedule: None,
        source: SourceConfig {
            paths: Some(vec![src_path]),
            restic_repository: Some(repo.to_string()),
            restic_password_file: Some(pwd),
            ..Default::default()
        },
        destination: DestinationConfig {
            path,
            remote: Some("s3backup:backups/s001/backup-configuration".into()),
            ..Default::default()
        },
        compression: None,
        retention: None,
        validation: None,
        application: None,
    }
}

#[test]
fn test_restic_sync_sends_the_repository_not_the_dumps_directory() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    let src = env.temp_dir.path().join("etc-config");
    std::fs::create_dir_all(&src).unwrap();
    let repo = env.temp_dir.path().join("backup-configuration");
    config.profiles = vec![restic_profile(
        &repo.to_string_lossy(),
        None,
        src,
        env.temp_dir.path().join("pwd"),
    )];
    config
        .validate()
        .expect("restic_repository absolu : config valide");

    let storage = env.storage();
    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);
    action
        .execute(&config, Some("configs"), false)
        .expect("sauvegarde restic");

    let sync = env
        .executor
        .get_calls()
        .into_iter()
        .find(|c| c.command == "timeout" && c.args.iter().any(|a| a == "sync"))
        .expect("rclone sync attendu");
    let i = sync.args.iter().position(|a| a == "sync").unwrap();
    assert_eq!(sync.args[i + 1], repo.to_string_lossy());
    assert_ne!(sync.args[i + 1], env.backup_dir.to_string_lossy());
}

#[test]
fn test_restic_remote_without_local_repository_is_rejected() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    let src = env.temp_dir.path().join("etc-config");
    std::fs::create_dir_all(&src).unwrap();
    config.profiles = vec![restic_profile(
        "s3:https://s3.example/bucket",
        None,
        src,
        env.temp_dir.path().join("pwd"),
    )];
    let err = config
        .validate()
        .expect_err("dépôt distant + remote sans destination.path");
    assert!(err.to_string().contains("dépôt local"), "{}", err);
}

#[test]
fn test_backup_name_includes_dbms_version_tag() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    let storage = env.storage();

    env.executor.set_command_response(
        "docker",
        backup_cli::core::abstract_traits::ExecutionOutput {
            stdout: "pg_dump (PostgreSQL) 16.3\n".to_string(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
        },
    );

    let action = BackupAction::new(&env.executor, &storage, &env.lock_service, &env.notifier);

    action
        .execute(&config, Some("authentik"), false)
        .expect("Échec sauvegarde postgres");

    let backups = storage
        .list_backups(&env.backup_dir, Some("authentik"))
        .expect("Échec listing");
    assert_eq!(backups.len(), 1);
    let file_name = backups[0].file_path.file_name().unwrap().to_string_lossy();
    assert!(
        file_name.contains("_postgres-16.3_backup."),
        "nom de fichier inattendu : {}",
        file_name
    );
    assert!(
        backups[0].id.contains("_postgres-16.3_backup"),
        "id inattendu : {}",
        backups[0].id
    );
}
