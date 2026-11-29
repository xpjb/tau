use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub transfer_bind: SocketAddrV4,
    pub transfer_bind_v6: Option<SocketAddrV6>,
    pub settings_path: PathBuf,
    pub import_pi_dir: Option<PathBuf>,
    /// Optional shared Codex credential source; renewal uses the primary Pi file lock.
    pub codex_auth_source: Option<PathBuf>,
    pub antigravity_bin: Option<PathBuf>,
    pub antigravity_home: Option<PathBuf>,
    pub antigravity_host_tools: bool,
    pub cwd: PathBuf,
    pub database_path: PathBuf,
    pub telemetry_path: PathBuf,
    pub attachment_root: PathBuf,
    pub upload_root: PathBuf,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        if std::env::var_os("TAU_STATE_PATH").is_some() || std::env::var_os("TAU_SESSION_DIR").is_some() {
            bail!("Tau 2 uses TAU_DATABASE_PATH, not TAU_STATE_PATH/TAU_SESSION_DIR. Remove those variables; use --import-state PATH for legacy Tau 1 history.");
        }
        let bind = std::env::var("TAU_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8787".to_owned())
            .parse()
            .context("TAU_BIND must be an IP address and port")?;
        let transfer_bind = std::env::var("TAU_TRANSFER_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8788".to_owned())
            .parse()
            .context("TAU_TRANSFER_BIND must be an IPv4 address and UDP port")?;
        let transfer_bind_v6=std::env::var("TAU_TRANSFER_BIND_V6").ok().map(|value|value.parse()).transpose().context("TAU_TRANSFER_BIND_V6 must be an IPv6 address and UDP port")?;
        let settings_path = std::env::var_os("TAU_SETTINGS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/var/lib/tau/settings.json".into());
        let import_pi_dir = std::env::var_os("TAU_IMPORT_PI_DIR").map(PathBuf::from);
        let codex_auth_source = std::env::var_os("TAU_CODEX_AUTH_SOURCE").map(PathBuf::from);
        let antigravity_bin = std::env::var_os("TAU_ANTIGRAVITY_BIN").map(PathBuf::from);
        let antigravity_home = std::env::var_os("TAU_ANTIGRAVITY_HOME").map(PathBuf::from);
        let antigravity_host_tools = match std::env::var("TAU_ANTIGRAVITY_HOST_TOOLS") {
            Err(std::env::VarError::NotPresent) => false,
            Ok(value) if value == "0" => false,
            Ok(value) if value == "1" => true,
            _ => bail!("TAU_ANTIGRAVITY_HOST_TOOLS must be 0 or 1"),
        };
        let cwd = std::env::var_os("TAU_CWD")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/root".into());
        let database_path = std::env::var_os("TAU_DATABASE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/var/lib/tau/tau.sqlite3".into());
        let telemetry_path = std::env::var_os("TAU_TELEMETRY_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/var/lib/tau/client-crashes.jsonl".into());
        let attachment_root = std::env::var_os("TAU_ATTACHMENT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/root/.local/share/tau/outbox".into());
        let upload_root = std::env::var_os("TAU_UPLOAD_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/root/.local/share/tau/uploads".into());

        if !cwd.is_absolute()
            || !database_path.is_absolute()
            || !telemetry_path.is_absolute()
            || !settings_path.is_absolute()
            || import_pi_dir.as_ref().is_some_and(|path| !path.is_absolute())
            || codex_auth_source.as_ref().is_some_and(|path| !path.is_absolute())
            || antigravity_bin.as_ref().is_some_and(|path| !path.is_absolute())
            || antigravity_home.as_ref().is_some_and(|path| !path.is_absolute())
            || !attachment_root.is_absolute()
            || !upload_root.is_absolute()
        {
            bail!("Tau paths must be absolute");
        }

        Ok(Self {
            bind,
            transfer_bind,
            transfer_bind_v6,
            settings_path,
            import_pi_dir,
            codex_auth_source,
            antigravity_bin,
            antigravity_home,
            antigravity_host_tools,
            cwd,
            database_path,
            telemetry_path,
            attachment_root,
            upload_root,
        })
    }
}
