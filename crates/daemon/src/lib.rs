mod agent;
mod attachments;
mod catalog;
mod config;
mod manager;
mod net;
mod projects;
mod settings;
mod state;
mod transcript;
mod usage;

use anyhow::{Context, Result, bail};
use tokio::fs;

pub use config::Config;

use manager::AgentManager;
use state::StateStore;

pub async fn run(mut config: Config) -> Result<()> {
    let _lease = maintenance::DatabaseLease::acquire(&config.database_path)?;
    let cwd = fs::metadata(&config.cwd)
        .await
        .with_context(|| format!("working directory {} is unavailable", config.cwd.display()))?;
    if !cwd.is_dir() {
        bail!("working directory {} is not a directory", config.cwd.display());
    }
    fs::create_dir_all(&config.attachment_root)
        .await
        .with_context(|| format!("failed to create attachment directory {}", config.attachment_root.display()))?;
    if let Some(parent) = config.database_path.parent() {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    if let Some(parent) = config.telemetry_path.parent() {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let cert_path = config.database_path.with_extension("cert.der");
    let server = tau_net::quic::Server::bind(config.bind, config.bind_v6, Some(&cert_path))?;
    config.bind = server.addr()?;
    let state = StateStore::load(config.database_path.clone()).await?;
    let manager = AgentManager::new(config.clone(), state).await?;
    net::serve(config, manager, server).await
}

#[cfg(test)]
#[path = "../tests/unit/agent/mod.rs"]
mod agent_test;
#[cfg(test)]
#[path = "../tests/unit/protocol_audit.rs"]
mod protocol_audit_test;

pub async fn login_codex() -> Result<()> {
    let settings_path = std::env::var_os("TAU_SETTINGS_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "/var/lib/tau/settings.json".into());
    if !settings_path.is_absolute() {
        bail!("TAU_SETTINGS_PATH must be absolute");
    }
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    agent::auth::AuthStore::new(settings_path.with_file_name("auth.json"), http)
        .login()
        .await
}

pub async fn export_history(config: Config, session: &str, destination: &std::path::Path) -> Result<()> {
    if !config.database_path.is_file() {
        bail!("Database does not exist");
    }
    let _lease = maintenance::DatabaseLease::acquire(&config.database_path)?;
    StateStore::load(config.database_path)
        .await?
        .export_history(session, destination)
        .await
}

pub mod maintenance;
