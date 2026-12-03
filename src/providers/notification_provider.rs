//! Adaptateur pour l'envoi de notifications d'état et d'alerte (Slack / webhook / email).
//!
//! Les requêtes HTTP Slack sont émises par la bibliothèque Rust `ureq` (rustls), sans processus
//! externe `curl`. Les emails sont envoyés via SMTP avec `lettre`. Les transports sont abstraits
//! par `HttpPoster` et `EmailSender` pour pouvoir être testés.

use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use crate::core::abstract_traits::NotificationService;
use crate::core::exceptions::{DomainError, DomainResult};
use crate::core::model::{BackupReport, EmailNotificationConfig, NotificationConfig};

/// Délai maximal d'une requête vers le webhook.
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// Taille maximale du texte d'un bloc Slack « section » (limite Slack : 3000 caractères).
const SLACK_SECTION_LIMIT: usize = 2800;

/// Port de transport HTTP minimal : POST d'un corps JSON.
pub trait HttpPoster: Send + Sync {
    /// Envoie `body` (JSON) en POST vers `url`. Ne doit jamais inclure `url` dans ses erreurs
    /// (l'URL d'un webhook Slack est un secret).
    fn post_json(&self, url: &str, body: &str) -> DomainResult<()>;
}

/// Transport HTTP réel basé sur la bibliothèque `ureq`.
pub struct UreqHttpPoster {
    timeout: Duration,
}

impl UreqHttpPoster {
    /// Crée le transport avec le délai par défaut (20 s).
    pub fn new() -> Self {
        Self {
            timeout: HTTP_TIMEOUT,
        }
    }
}

impl Default for UreqHttpPoster {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpPoster for UreqHttpPoster {
    fn post_json(&self, url: &str, body: &str) -> DomainResult<()> {
        let agent = ureq::AgentBuilder::new().timeout(self.timeout).build();

        match agent
            .post(url)
            .set("Content-Type", "application/json")
            .send_string(body)
        {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, response)) => {
                let detail = response.into_string().unwrap_or_default();
                Err(DomainError::Notification(format!(
                    "le webhook a répondu HTTP {} : {}",
                    code,
                    detail.trim()
                )))
            }
            Err(ureq::Error::Transport(t)) => Err(DomainError::Notification(format!(
                "connexion au webhook impossible ({:?}){}",
                t.kind(),
                t.message().map(|m| format!(" : {}", m)).unwrap_or_default()
            ))),
        }
    }
}

/// Port d'envoi d'email pour les notifications.
pub trait EmailSender: Send + Sync {
    /// Envoie un email texte brut. Les implémentations ne doivent pas inclure de secrets
    /// (mot de passe SMTP, hôte complet si sensible) dans les messages d'erreur retournés.
    fn send_email(
        &self,
        config: &EmailNotificationConfig,
        subject: &str,
        body: &str,
    ) -> DomainResult<()>;
}

/// Transport email réel basé sur `lettre` (SMTP).
pub struct SmtpEmailSender;

impl SmtpEmailSender {
    /// Crée le transport SMTP réel.
    pub fn new() -> Self {
        Self
    }
}

impl Default for SmtpEmailSender {
    fn default() -> Self {
        Self::new()
    }
}

impl EmailSender for SmtpEmailSender {
    fn send_email(
        &self,
        config: &EmailNotificationConfig,
        subject: &str,
        body: &str,
    ) -> DomainResult<()> {
        let from = config.from.parse().map_err(|e| {
            DomainError::Notification(format!("adresse expéditrice email invalide : {}", e))
        })?;

        let mut builder = Message::builder().from(from).subject(subject);
        for recipient in &config.to {
            let mailbox = recipient.parse().map_err(|e| {
                DomainError::Notification(format!(
                    "adresse destinataire email invalide '{}': {}",
                    recipient, e
                ))
            })?;
            builder = builder.to(mailbox);
        }

        let message = builder
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_string())
            .map_err(|e| {
                DomainError::Notification(format!(
                    "construction du message email impossible : {}",
                    e
                ))
            })?;

        let mut transport_builder = if config.starttls {
            SmtpTransport::starttls_relay(&config.smtp_host).map_err(|e| {
                DomainError::Notification(format!("configuration SMTP STARTTLS invalide : {}", e))
            })?
        } else if config.smtp_port == 465 {
            SmtpTransport::relay(&config.smtp_host).map_err(|e| {
                DomainError::Notification(format!("configuration SMTP TLS invalide : {}", e))
            })?
        } else {
            SmtpTransport::builder_dangerous(&config.smtp_host)
        };

        transport_builder = transport_builder.port(config.smtp_port);

        let username = resolve_env_or_value(
            config.smtp_username_env.as_deref(),
            config.smtp_username.as_deref(),
        );
        let password = config
            .smtp_password_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .filter(|v| !v.trim().is_empty());

        if let (Some(user), Some(pass)) = (username, password) {
            transport_builder = transport_builder.credentials(Credentials::new(user, pass));
        }

        let mailer = transport_builder.build();
        mailer.send(&message).map_err(|e| {
            // lettre peut inclure des détails de connexion ; on garde le message mais on évite
            // d'injecter le mot de passe (non présent dans l'erreur) et on reste concis.
            DomainError::Notification(format!("envoi SMTP impossible : {}", e))
        })?;

        Ok(())
    }
}

fn resolve_env_or_value(env_name: Option<&str>, value: Option<&str>) -> Option<String> {
    if let Some(name) = env_name {
        if let Ok(val) = std::env::var(name) {
            if !val.trim().is_empty() {
                return Some(val);
            }
        }
    }
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
}

/// Échappe les caractères spéciaux du mrkdwn Slack.
fn slack_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Construit le message Slack (texte + pièce jointe colorée en blocs) pour un bilan de cycle.
pub fn build_slack_payload(report: &BackupReport) -> Value {
    let color = if report.failed() == 0 {
        "#2eb67d" // vert
    } else if report.succeeded() == 0 {
        "#e01e5a" // rouge
    } else {
        "#ecb22e" // orange
    };

    let lines: Vec<String> = report
        .sorted_profiles()
        .into_iter()
        .map(|p| {
            let name = slack_escape(&p.name);
            if p.is_success() {
                format!(
                    "✅ *{}* ({}) — {}",
                    name,
                    p.profile_type.label(),
                    slack_escape(&p.summary())
                )
            } else {
                let error = slack_escape(&crate::core::model::short_error(
                    p.detail.as_deref().unwrap_or("erreur inconnue"),
                ))
                .replace('`', "'");
                format!(
                    "❌ *{}* ({}) — échec : `{}`",
                    name,
                    p.profile_type.label(),
                    error
                )
            }
        })
        .collect();

    let mut blocks = vec![json!({
        "type": "section",
        "fields": [
            { "type": "mrkdwn", "text": format!("*Total*\n{}", report.total()) },
            { "type": "mrkdwn", "text": format!("*Réussies*\n✅ {}", report.succeeded()) },
            { "type": "mrkdwn", "text": format!("*Échecs*\n❌ {}", report.failed()) },
            { "type": "mrkdwn", "text": format!(
                "*Durée*\n{}", crate::core::model::format_duration(report.duration_seconds)
            ) },
        ]
    })];

    // Détail par profil, découpé en blocs pour respecter la limite de taille de Slack.
    let mut chunk = String::new();
    for line in lines {
        if !chunk.is_empty()
            && chunk.chars().count() + line.chars().count() + 1 > SLACK_SECTION_LIMIT
        {
            blocks.push(json!({ "type": "section", "text": { "type": "mrkdwn", "text": chunk } }));
            chunk = String::new();
        }
        if !chunk.is_empty() {
            chunk.push('\n');
        }
        chunk.push_str(&line);
    }
    if !chunk.is_empty() {
        blocks.push(json!({ "type": "section", "text": { "type": "mrkdwn", "text": chunk } }));
    }

    blocks.push(json!({
        "type": "context",
        "elements": [{
            "type": "mrkdwn",
            "text": format!(
                "🖥️ {} · {} UTC",
                slack_escape(&report.hostname),
                report.started_at.format("%Y-%m-%d %H:%M")
            )
        }]
    }));

    json!({
        "text": report.headline(),
        "attachments": [{ "color": color, "blocks": blocks }]
    })
}

/// Fournisseur d'alerting et de notification via webhook Slack et/ou email SMTP.
pub struct WebhookNotificationService {
    config: Option<NotificationConfig>,
    poster: Box<dyn HttpPoster>,
    email_sender: Box<dyn EmailSender>,
}

impl WebhookNotificationService {
    /// Crée le service avec les transports réels (`ureq` + SMTP `lettre`).
    pub fn new(config: Option<NotificationConfig>) -> Self {
        Self::with_poster(config, Box::new(UreqHttpPoster::new()))
    }

    /// Crée le service avec un transport HTTP personnalisé (tests Slack).
    pub fn with_poster(config: Option<NotificationConfig>, poster: Box<dyn HttpPoster>) -> Self {
        Self::with_transports(config, poster, Box::new(SmtpEmailSender::new()))
    }

    /// Crée le service avec des transports personnalisés (tests).
    pub fn with_transports(
        config: Option<NotificationConfig>,
        poster: Box<dyn HttpPoster>,
        email_sender: Box<dyn EmailSender>,
    ) -> Self {
        Self {
            config,
            poster,
            email_sender,
        }
    }

    /// Résout l'URL effective du webhook Slack depuis la configuration ou l'environnement.
    fn resolve_slack_url(&self) -> Option<String> {
        let cfg = self.config.as_ref()?;
        if !cfg.enabled {
            return None;
        }

        if let Some(env_name) = &cfg.slack_webhook_env {
            if let Ok(val) = std::env::var(env_name) {
                if !val.trim().is_empty() {
                    return Some(val);
                }
            }
        }

        if let Some(url) = &cfg.slack_webhook_url {
            if !url.trim().is_empty() {
                return Some(url.clone());
            }
        }

        None
    }

    fn resolved_email_config(&self) -> Option<&EmailNotificationConfig> {
        let cfg = self.config.as_ref()?;
        if !cfg.enabled {
            return None;
        }
        let email = cfg.email.as_ref()?;
        if !email.enabled {
            return None;
        }
        Some(email)
    }

    fn send_slack(&self, payload: &Value, description: &str) -> DomainResult<()> {
        let url = match self.resolve_slack_url() {
            Some(u) => u,
            None => {
                debug!("[LOG NOTIFICATION] Webhook Slack non configuré ou désactivé, notification ignorée");
                return Ok(());
            }
        };

        info!(
            "[LOG NOTIFICATION] Envoi d'une notification Slack : {}",
            description
        );

        match self.poster.post_json(&url, &payload.to_string()) {
            Ok(()) => {
                info!("[LOG NOTIFICATION] Notification Slack envoyée avec succès.");
                Ok(())
            }
            Err(e) => {
                warn!(
                    "[LOG NOTIFICATION] Échec de l'envoi de la notification Slack : {}",
                    e
                );
                Err(e)
            }
        }
    }

    fn send_email_message(&self, subject: &str, body: &str) -> DomainResult<()> {
        let Some(email_cfg) = self.resolved_email_config() else {
            debug!("[LOG NOTIFICATION] Email non configuré ou désactivé, notification ignorée");
            return Ok(());
        };

        info!(
            "[LOG NOTIFICATION] Envoi d'une notification email à {} destinataire(s)",
            email_cfg.to.len()
        );

        match self.email_sender.send_email(email_cfg, subject, body) {
            Ok(()) => {
                info!("[LOG NOTIFICATION] Notification email envoyée avec succès.");
                Ok(())
            }
            Err(e) => {
                warn!(
                    "[LOG NOTIFICATION] Échec de l'envoi de la notification email : {}",
                    e
                );
                Err(e)
            }
        }
    }

    fn email_subject(&self, headline: &str) -> String {
        let prefix = self
            .resolved_email_config()
            .and_then(|c| c.subject_prefix.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty());
        match prefix {
            Some(p) => format!("{} {}", p, headline),
            None => headline.to_string(),
        }
    }
}

impl NotificationService for WebhookNotificationService {
    fn is_configured(&self) -> bool {
        self.resolve_slack_url().is_some() || self.resolved_email_config().is_some()
    }

    fn notify(&self, message: &str) -> DomainResult<()> {
        let mut first_error: Option<DomainError> = None;

        let slack_payload = json!({ "text": message });
        if self.resolve_slack_url().is_some() {
            if let Err(e) = self.send_slack(&slack_payload, message) {
                first_error = Some(e);
            }
        }

        if self.resolved_email_config().is_some() {
            let subject = self.email_subject(&format!("Notification infra-manage — {}", message));
            if let Err(e) = self.send_email_message(&subject, message) {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }

        if !self.is_configured() {
            debug!(
                "[LOG NOTIFICATION] Aucun canal de notification configuré, notification ignorée"
            );
        }

        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn notify_report(&self, report: &BackupReport) -> DomainResult<()> {
        let mut first_error: Option<DomainError> = None;

        if self.resolve_slack_url().is_some() {
            let payload = build_slack_payload(report);
            if let Err(e) = self.send_slack(&payload, &report.headline()) {
                first_error = Some(e);
            }
        }

        if self.resolved_email_config().is_some() {
            let subject = self.email_subject(&report.headline());
            let body = report.to_plain_text();
            if let Err(e) = self.send_email_message(&subject, &body) {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }

        if !self.is_configured() {
            debug!(
                "[LOG NOTIFICATION] Aucun canal de notification configuré, notification ignorée"
            );
        }

        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
