//! Tests unitaires du modèle et de la validation de configuration.

mod common;
use common::TestEnvironment;

use backup_cli::actions::validation_action::ValidateConfigAction;
use backup_cli::core::exceptions::DomainError;
use backup_cli::core::model::{BackupProfile, ProfileType, SourceConfig};

#[test]
fn test_valid_configuration_parsing() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    env.write_config_yaml(&config);

    let parsed = ValidateConfigAction::execute(&env.config_file).expect("Validation échouée");
    assert_eq!(parsed.version, 1);
    assert_eq!(parsed.profiles.len(), 3);
    assert_eq!(parsed.profiles[0].name, "authentik");
    assert_eq!(parsed.profiles[1].name, "ghost");
}

#[test]
fn test_destination_extra_args_are_parsed() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.profiles[2].destination.extra_args =
        Some(vec!["--exclude".to_string(), "/locks/**".to_string()]);
    env.write_config_yaml(&config);

    let parsed = ValidateConfigAction::execute(&env.config_file).expect("Validation échouée");
    assert_eq!(
        parsed.profiles[2].destination.extra_args.as_deref(),
        Some(&["--exclude".to_string(), "/locks/**".to_string()][..])
    );
}

#[test]
fn test_missing_required_fields_fails_validation() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    // Suppression du database obligatoire pour un profil Postgres
    config.profiles[0].source.database = None;
    env.write_config_yaml(&config);

    let err = ValidateConfigAction::execute(&env.config_file).unwrap_err();
    match err {
        DomainError::Config(msg) => {
            assert!(msg.contains("'database' requis"));
        }
        _ => panic!("Type d'erreur inattendu : {:?}", err),
    }
}

#[test]
fn test_duplicate_profile_names_rejected() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.profiles.push(BackupProfile {
        name: "authentik".to_string(), // Nom dupliqué
        enabled: true,
        profile_type: ProfileType::Postgres,
        schedule: None,
        source: SourceConfig {
            container_name: Some("c".to_string()),
            username: Some("u".to_string()),
            database: Some("db".to_string()),
            ..Default::default()
        },
        destination: Default::default(),
        compression: None,
        retention: None,
        validation: None,
        application: None,
    });
    env.write_config_yaml(&config);

    let err = ValidateConfigAction::execute(&env.config_file).unwrap_err();
    match err {
        DomainError::Config(msg) => {
            assert!(msg.contains("Nom de profil dupliqué"));
        }
        _ => panic!("Type d'erreur inattendu : {:?}", err),
    }
}

#[test]
fn test_invalid_schema_version_rejected() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.version = 2; // Non supporté
    env.write_config_yaml(&config);

    let err = ValidateConfigAction::execute(&env.config_file).unwrap_err();
    match err {
        DomainError::Config(msg) => {
            assert!(msg.contains("Version de schéma de configuration non supportée"));
        }
        _ => panic!("Type d'erreur inattendu : {:?}", err),
    }
}

#[test]
fn test_filesystem_profile_without_paths_rejected() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.profiles[2].source.paths = Some(vec![]);
    env.write_config_yaml(&config);

    let err = ValidateConfigAction::execute(&env.config_file).unwrap_err();
    match err {
        DomainError::Config(msg) => {
            assert!(msg.contains("au moins un chemin dans 'paths'"));
        }
        _ => panic!("Type d'erreur inattendu : {:?}", err),
    }
}

#[test]
fn test_restic_config_files_parsing_and_validation() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.profiles[2] = BackupProfile {
        name: "configs".to_string(),
        enabled: true,
        profile_type: ProfileType::Restic,
        schedule: None,
        source: SourceConfig {
            paths: Some(vec![env.temp_dir.path().join("etc")]),
            restic_repository: Some("/backup-configuration".into()),
            restic_password_file: Some("/root/.restic-password".into()),
            config_files: Some(backup_cli::core::model::ConfigFilesConfig {
                enabled: true,
                patterns: None,
                search_roots: Some(vec!["/opt".into()]),
                exclude: Some(vec!["**/volumes/**".into()]),
            }),
            ..Default::default()
        },
        destination: Default::default(),
        compression: None,
        retention: None,
        validation: None,
        application: None,
    };
    env.write_config_yaml(&config);
    let parsed =
        ValidateConfigAction::execute(&env.config_file).expect("config_files doit être accepté");
    let cf = parsed.profiles[2].source.config_files.as_ref().unwrap();
    assert!(cf.enabled);
    assert!(cf
        .effective_patterns()
        .iter()
        .any(|p| p.contains("docker-compose")));
}

#[test]
fn test_config_files_rejected_on_non_restic_profile() {
    let env = TestEnvironment::new();
    let mut config = env.build_sample_config();
    config.profiles[0].source.config_files = Some(backup_cli::core::model::ConfigFilesConfig {
        enabled: true,
        patterns: None,
        search_roots: None,
        exclude: None,
    });
    env.write_config_yaml(&config);
    let err = ValidateConfigAction::execute(&env.config_file).unwrap_err();
    match err {
        DomainError::Config(msg) => assert!(msg.contains("config_files")),
        _ => panic!("Type d'erreur inattendu : {:?}", err),
    }
}

#[test]
fn test_unknown_keys_are_detected() {
    let env = TestEnvironment::new();
    let config = env.build_sample_config();
    let known = serde_yaml::to_string(&config).unwrap();
    assert!(
        config.unknown_keys(&known).is_empty(),
        "une config re-sérialisée ne doit contenir aucune clé inconnue"
    );

    // Faute de frappe dans settings et clé mal placée dans un profil.
    let mut raw: serde_yaml::Value = serde_yaml::from_str(&known).unwrap();
    raw["settings"]["log_levle"] = "debug".into();
    raw["profiles"][2]["source"]["pattern"] = serde_yaml::Value::Sequence(vec!["**/*.env".into()]);
    let raw_str = serde_yaml::to_string(&raw).unwrap();
    let parsed: backup_cli::core::model::AppConfig = serde_yaml::from_str(&raw_str).unwrap();

    let unknown = parsed.unknown_keys(&raw_str);
    assert_eq!(
        unknown,
        vec![
            "settings.log_levle".to_string(),
            "profiles[2].source.pattern".to_string()
        ]
    );
}

#[test]
fn test_default_config_patterns_include_named_env_files() {
    let patterns = backup_cli::core::model::ConfigFilesConfig::default_patterns();
    assert!(patterns.iter().any(|p| p == "**/*.env"));
}
