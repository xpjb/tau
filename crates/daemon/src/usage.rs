//! Read-only account quota (Codex and Antigravity), separate from per-chat context-token usage.
use std::{path::Path, process::Stdio, time::{Duration, Instant}};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex, time::timeout};
use tau_net::{CodexUsage, CodexUsageWindow};

use crate::agent::auth::AuthStore;

const ENDPOINT: &str = "https://chatgpt.com/backend-api/wham/usage";
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const ANTIGRAVITY_USAGE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BYTES: usize = 128 * 1024;
const STDERR_LIMIT: usize = 4096;
const FRESH: Duration = Duration::from_secs(300);
const FAILURE_RETRY: Duration = Duration::from_secs(30);
const MIN_REFRESH: Duration = Duration::from_secs(10);
const MAX_STALE: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
struct State {
    identity: Option<[u8; 32]>,
    report: Option<(CodexUsage, Instant)>,
    attempted: Option<Instant>,
    error: Option<String>,
}

#[derive(Default)]
pub(crate) struct UsageReader { state: Mutex<State>, antigravity: Mutex<State> }

pub(crate) struct UsageResult { pub report: Option<CodexUsage>, pub error: Option<String> }
impl UsageReader {
    /// Serialize lookups and bound refreshes across all clients, including force.
    /// Credentials are resolved before consulting a cached report, so a different
    /// login or an expired read-only shared credential cannot expose the old quota.
    pub(crate) async fn read(&self, auth: &AuthStore, http: &reqwest::Client, env: Option<&str>, force: bool) -> UsageResult {
        self.read_endpoint(auth,http,env,force,ENDPOINT).await
    }
    async fn read_endpoint(&self, auth: &AuthStore, http: &reqwest::Client, env: Option<&str>, force: bool, endpoint: &str) -> UsageResult {
        let (key, account) = match auth.authorization("openai-codex", env, None).await {
            Ok((key, Some(account))) => (key, account),
            _ => return UsageResult { report: None, error: Some("Codex quota unavailable: sign in to Codex or renew its credentials.".into()) },
        };
        let mut hash = Sha256::new();
        hash.update(key.as_bytes()); hash.update([0]); hash.update(account.as_bytes());
        let identity: [u8; 32] = hash.finalize().into();
        let mut state = self.state.lock().await;
        if state.identity != Some(identity) {
            *state = State { identity: Some(identity), ..Default::default() };
        }
        let now = Instant::now();
        let recent = state.attempted.is_some_and(|at| now.duration_since(at) < if force { MIN_REFRESH } else if state.error.is_some() { FAILURE_RETRY } else { FRESH });
        if !recent {
            state.attempted = Some(now);
            match fetch(http, endpoint, &key, &account).await {
                Ok(report) => { state.report = Some((report, Instant::now())); state.error = None; }
                Err(error) => { state.error = Some(error.to_string()); }
            }
        }
        UsageResult {
            report: state.report.as_ref().filter(|(_,at)| at.elapsed() < MAX_STALE).map(|(report,at)|{
                let mut report=report.clone();report.age_ms=at.elapsed().as_millis().try_into().unwrap_or(u64::MAX);report
            }),
            error: state.error.clone(),
        }
    }
    pub(crate) async fn read_antigravity(&self, bin: &Path, home: Option<&Path>, force: bool) -> UsageResult {
        let base_dir = home.map(Path::to_path_buf).or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from));
        let mut hash = Sha256::new();
        hash.update(bin.as_os_str().as_encoded_bytes());
        hash.update([0]);
        if let Some(dir) = &base_dir {
            hash.update(dir.as_os_str().as_encoded_bytes());
            if let Ok(bytes) = tokio::fs::read(dir.join(".gemini/antigravity-cli/antigravity-oauth-token")).await
                && let Ok(token) = serde_json::from_slice::<Value>(&bytes)
                && let Some(refresh) = token.pointer("/token/refresh_token").and_then(Value::as_str) {
                hash.update([0]);
                hash.update(refresh.as_bytes());
            }
        }
        let identity: [u8; 32] = hash.finalize().into();
        let mut state = self.antigravity.lock().await;
        if state.identity != Some(identity) {
            *state = State { identity: Some(identity), ..Default::default() };
        }
        let now = Instant::now();
        let recent = state.attempted.is_some_and(|at| now.duration_since(at) < if force { MIN_REFRESH } else if state.error.is_some() { FAILURE_RETRY } else { FRESH });
        if !recent {
            state.attempted = Some(now);
            let fetched: Result<CodexUsage> = async {
                let mut command = Command::new(bin);
                command.args(["usage", "--json"]).env_clear()
                    .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
                for name in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "SSL_CERT_FILE", "SSL_CERT_DIR",
                    "DBUS_SESSION_BUS_ADDRESS", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY",
                    "http_proxy", "https_proxy", "no_proxy", "TMPDIR", "XDG_RUNTIME_DIR",
                    "GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL", "AGY_ADC_AUTH", "GOOGLE_APPLICATION_CREDENTIALS",
                    "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION", "GOOGLE_CLOUD_QUOTA_PROJECT"] {
                    if let Some(value) = std::env::var_os(name) { command.env(name, value); }
                }
                if let Some(dir) = &base_dir { command.env("HOME", dir); }
                command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
                let mut child = command.spawn().with_context(|| format!("Could not start Antigravity at {}", bin.display()))?;
                let mut stdout_pipe = child.stdout.take().context("Antigravity usage has no stdout")?;
                let mut stderr_pipe = child.stderr.take().context("Antigravity usage has no stderr")?;
                let output = timeout(ANTIGRAVITY_USAGE_TIMEOUT, async {
                    let read_stdout = async {
                        let mut bytes = Vec::new();
                        let mut chunk = [0u8; 4096];
                        loop {
                            let n = stdout_pipe.read(&mut chunk).await.context("Could not read Antigravity usage output")?;
                            if n == 0 { break; }
                            if bytes.len().saturating_add(n) > MAX_BYTES { bail!("Antigravity quota response is too large"); }
                            bytes.extend_from_slice(&chunk[..n]);
                        }
                        Ok::<_, anyhow::Error>(bytes)
                    };
                    let read_stderr = async {
                        let mut bytes = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while let Ok(n) = stderr_pipe.read(&mut chunk).await && n > 0 {
                            bytes.extend_from_slice(&chunk[..n]);
                            if bytes.len() > STDERR_LIMIT {
                                let drop_n = bytes.len() - STDERR_LIMIT;
                                bytes.drain(..drop_n);
                            }
                        }
                        bytes
                    };
                    let (stdout, stderr, status) = tokio::join!(read_stdout, read_stderr, child.wait());
                    Ok::<_, anyhow::Error>((stdout?, stderr, status.context("Could not wait for Antigravity usage")?))
                }).await.context("Antigravity quota request timed out")??;
                let (stdout, stderr, status) = output;
                let parsed = serde_json::from_slice::<Value>(&stdout).ok();
                if let Some(error) = parsed.as_ref().and_then(|v| v["error"].as_str()).filter(|s| !s.trim().is_empty()) {
                    bail!("Antigravity quota unavailable: {}", crate::manager::bounded(error.trim(), 240));
                }
                if !status.success() {
                    let detail = String::from_utf8_lossy(&stderr).trim().to_owned();
                    if detail.is_empty() { bail!("Antigravity quota unavailable (exit {})", status.code().unwrap_or(-1)); }
                    bail!("Antigravity quota unavailable: {}", crate::manager::bounded(&detail, 240));
                }
                let value = parsed.context("Antigravity quota response is invalid")?;
                if let Some(st) = value["status"].as_str() && !st.eq_ignore_ascii_case("SUCCESS") {
                    bail!("Antigravity quota unavailable ({st})");
                }
                let data = value.pointer("/command/data").or_else(|| value.get("data")).unwrap_or(&value);
                let plan = ["plan", "plan_name", "planName", "tier_name", "tierName"].into_iter()
                    .find_map(|key| data[key].as_str())
                    .filter(|s| !s.is_empty() && s.len() <= 48 && s.bytes().all(|c| c.is_ascii_graphic() || c == b' '))
                    .map(str::to_owned);
                let mut windows = Vec::new();
                for group in data["groups"].as_array().into_iter().flatten() {
                    let name = group["name"].as_str().or_else(|| group["displayName"].as_str()).unwrap_or_default();
                    let prefix = if name.contains("Gemini") { "Gemini" }
                        else if name.contains("Claude") || name.contains("GPT") { "Claude/GPT" }
                        else { name };
                    for bucket in group["buckets"].as_array().into_iter().flatten() {
                        let window = bucket["window"].as_str().unwrap_or_default();
                        let (duration_seconds, window_label) = match window {
                            "5h" | "five_hour" | "5-hour" => (Some(18000), "5-hour"),
                            "weekly" | "7d" | "week" => (Some(604800), "Weekly"),
                            "daily" | "24h" | "1d" => (Some(86400), "Daily"),
                            "" => (None, "Quota"),
                            other => (None, other),
                        };
                        let id = bucket["id"].as_str().or_else(|| bucket["bucketId"].as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("{prefix}-{window}"));
                        if windows.iter().any(|w: &CodexUsageWindow| w.id == id) { continue; }
                        let remaining_percent = bucket["remaining_fraction"].as_f64()
                            .or_else(|| bucket["remainingFraction"].as_f64())
                            .filter(|n| n.is_finite())
                            .map(|f| (f * 100.).clamp(0., 100.));
                        let resets_at_ms = bucket["reset_time"].as_str()
                            .or_else(|| bucket["resetTime"].as_str())
                            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
                            .and_then(|dt| u64::try_from(dt.timestamp_millis()).ok())
                            .filter(|n| *n > 0);
                        let label = if prefix.is_empty() { window_label.into() } else { format!("{prefix} · {window_label}") };
                        windows.push(CodexUsageWindow { id, label, duration_seconds, remaining_percent, resets_at_ms });
                    }
                }
                let limit_reached = windows.iter().any(|w| w.remaining_percent.is_some_and(|p| p <= 0.));
                Ok(CodexUsage { provider: crate::agent::antigravity::PROVIDER.into(), fetched_at_ms: crate::agent::now_ms(),
                    age_ms: 0, plan, limit_reached, windows })
            }.await;
            match fetched {
                Ok(report) => { state.report = Some((report, Instant::now())); state.error = None; }
                Err(error) => { state.error = Some(error.to_string()); }
            }
        }
        UsageResult {
            report: state.report.as_ref().filter(|(_,at)| at.elapsed() < MAX_STALE).map(|(report,at)|{
                let mut report=report.clone();report.age_ms=at.elapsed().as_millis().try_into().unwrap_or(u64::MAX);report
            }),
            error: state.error.clone(),
        }
    }
}

async fn fetch(http: &reqwest::Client, endpoint: &str, key: &str, account: &str) -> Result<CodexUsage> {
    let mut response = http.get(endpoint).bearer_auth(key).header("chatgpt-account-id", account)
        .header("Accept", "application/json").header("User-Agent", concat!("Tau/", env!("CARGO_PKG_VERSION")))
        .timeout(FETCH_TIMEOUT).send().await.context("Codex quota request failed")?;
    if !response.status().is_success() { bail!("Codex quota unavailable (HTTP {})", response.status().as_u16()); }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.context("Codex quota request disconnected")? {
        if bytes.len().saturating_add(chunk.len()) > MAX_BYTES { bail!("Codex quota response is too large"); }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_|anyhow::anyhow!("Codex quota response is invalid"))?;
    parse(&value).context("Codex quota response is invalid")
}

fn parse(value: &Value) -> Result<CodexUsage> {
    let data = value.as_object().context("not an object")?;
    let limit = data.get("rate_limit").and_then(Value::as_object);
    let mut windows = Vec::new();
    for (id, fallback) in [("primary_window", "Primary window"), ("secondary_window", "Secondary window")] {
        let Some(window) = limit.and_then(|rate|rate.get(id)).and_then(Value::as_object) else { continue; };
        let duration = window.get("limit_window_seconds").and_then(Value::as_u64).filter(|n| *n > 0 && *n <= 10 * 365 * 86400);
        let label = match duration {
            Some(604800) => "Weekly".into(),
            Some(n) if n % 86400 == 0 => format!("{}-day", n / 86400),
            Some(n) if n % 3600 == 0 => format!("{}-hour", n / 3600),
            Some(n) => format!("{}-minute", n.div_ceil(60)),
            None => fallback.into(),
        };
        let remaining_percent = window.get("used_percent").and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.).map(|n| (100. - n).clamp(0., 100.));
        let resets_at_ms = window.get("reset_at").and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0. && *n <= 8.64e12)
            .map(|n| (n * 1000.) as u64);
        windows.push(CodexUsageWindow { id:id.into(), label, duration_seconds:duration, remaining_percent, resets_at_ms });
    }
    let plan = data.get("plan_type").and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 40 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
        .map(str::to_owned);
    Ok(CodexUsage { provider:"openai-codex".into(), fetched_at_ms:crate::agent::now_ms(), age_ms:0, plan,
        limit_reached:limit.and_then(|rate|rate.get("limit_reached")).and_then(Value::as_bool)==Some(true), windows })
}

#[cfg(test)]
#[path = "../tests/unit/usage.rs"]
mod tests;
