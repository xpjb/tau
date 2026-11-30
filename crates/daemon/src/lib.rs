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

pub async fn probe_health(address: &str) -> Result<String> {
    let addr: std::net::SocketAddr = address.parse().context("Probe address must be IP:port")?;
    let client = tau_net::quic::Client::bind()?;
    let res = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let conn = client.connect(addr).await?;
        let mut ctrl = conn.open(tau_net::sync::StreamKind::Control).await?;
        let frame = ctrl.recv_json::<tau_net::sync::ControlServer>().await?.context("No hello from daemon")?;
        conn.close("probe");
        let tau_net::sync::ControlServer::Message(msg) = frame else { bail!("Unexpected hello frame"); };
        let tau_net::ServerMessage::Hello { protocol_version, daemon_version, .. } = *msg else { bail!("Expected Hello"); };
        Ok::<_, anyhow::Error>(serde_json::json!({ "version": daemon_version, "protocolVersion": protocol_version }).to_string())
    }).await.context("Health probe timed out")?;
    client.shutdown().await;
    res
}

pub mod maintenance;
