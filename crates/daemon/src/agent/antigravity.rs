use std::{collections::{HashMap, HashSet}, path::{Path, PathBuf}, process::Stdio, sync::{Arc, Mutex as StdMutex, atomic::Ordering}, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use axum::{Router, extract::State, http::{HeaderMap, StatusCode}, response::IntoResponse, routing::post};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, process::{Child, ChildStdin, ChildStdout, Command}, sync::watch, time::{Instant, sleep_until, timeout, timeout_at}};
use tokio_util::{codec::{FramedRead, LinesCodec}, sync::CancellationToken};

use crate::{config::Config, manager::{AgentManager, SessionRuntime, bounded}, settings::{DEFAULT_SYSTEM_PROMPT, Settings, SteeringMode}, state::{SessionModel, StateStore}};
use super::now_ms;

pub(crate) const PROVIDER: &str = "antigravity";
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_millis(750);
const EXIT_TIMEOUT: Duration = Duration::from_millis(500);
const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const BLOCK_LIMIT: usize = 2048;
const STDERR_LIMIT: usize = 4096;
const REPLAY_LIMIT: usize = 24 * 1024;
const REPLAY_TURN_LIMIT: usize = 4096;
pub(super) const TEXT_LIMIT: usize = 2 * 1024 * 1024;

pub(super) struct Start {
    pub owner: String,
    pub previous: Option<String>,
    pub pending: bool,
    pub prompts: Vec<String>,
    pub steer: watch::Receiver<u64>,
}

#[derive(Clone)]
struct McpTurn {
    cancel: CancellationToken,
    attachments: Arc<StdMutex<Vec<Value>>>,
}

#[derive(Clone)]
struct McpState {
    token: String,
    cwd: PathBuf,
    attachment_root: PathBuf,
    turn: Arc<StdMutex<Option<McpTurn>>>,
}

struct McpBridge {
    url: String,
    token: String,
    turn: Arc<StdMutex<Option<McpTurn>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for McpBridge {
    fn drop(&mut self) { self.task.abort(); }
}
impl McpBridge {
    async fn start(config: &Config, cwd: &Path) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.context("Could not bind Antigravity MCP loopback listener")?;
        let addr = listener.local_addr()?;
        let token = uuid::Uuid::new_v4().to_string();
        let turn = Arc::new(StdMutex::new(None));
        let state = McpState {
            token: token.clone(),
            cwd: cwd.to_path_buf(),
            attachment_root: config.attachment_root.clone(),
            turn: turn.clone(),
        };
        let router = Router::new().route("/mcp", post(|State(state): State<McpState>, headers: HeaderMap, body: String| async move {
            let expected = format!("Bearer {}", state.token);
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
                return (StatusCode::UNAUTHORIZED, "").into_response();
            }
            let Ok(req) = serde_json::from_str::<Value>(&body) else {
                return (StatusCode::BAD_REQUEST, "").into_response();
            };
            let Some(id) = req.get("id").cloned() else {
                return (StatusCode::ACCEPTED, "").into_response();
            };
            let response = match req["method"].as_str() {
                Some("initialize") => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-03-26"),
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "tau", "version": env!("CARGO_PKG_VERSION")},
                    }
                }),
                Some("tools/list") => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "tools": [{
                            "name": "send_file",
                            "description": "Send a local file to the user through Tau. Files are staged automatically; PNG, JPEG, and WebP files up to 10 MB appear inline.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "path": {"type": "string", "minLength": 1},
                                    "caption": {"type": "string", "maxLength": 1024},
                                },
                                "required": ["path"],
                                "additionalProperties": false,
                            }
                        }]
                    }
                }),
                Some("tools/call") => {
                    let params = &req["params"];
                    let outcome: Result<Value> = async {
                        ensure!(params["name"].as_str() == Some("send_file"), "Unknown Tau MCP tool");
                        let args = &params["arguments"];
                        let raw = args["path"].as_str().filter(|s| !s.is_empty()).context("path must be a non-empty string")?;
                        let caption = match args.get("caption") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(s)) => Some(s.as_str()),
                            _ => bail!("caption must be a string"),
                        };
                        let active = state.turn.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            .context("No active Tau turn for send_file")?;
                        let stripped = raw.strip_prefix('@').unwrap_or(raw);
                        let source = if let Some(rest) = stripped.strip_prefix("~/") {
                            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
                        } else {
                            state.cwd.join(stripped)
                        };
                        let staged = crate::attachments::send_file(&state.attachment_root, &source, caption, &active.cancel).await?;
                        let is_image = staged["details"]["tauAttachment"]["kind"].as_str() == Some("image");
                        let content = if is_image { json!([{"type":"image","mimeType":"image/png"}]) } else { json!([{"type":"text","text":""}]) };
                        active.attachments.lock().unwrap_or_else(|e| e.into_inner()).push(json!({
                            "type": "tau_attachment",
                            "message": {"role": "assistant", "content": content, "details": staged["details"], "timestamp": now_ms()}
                        }));
                        Ok(json!({"content": staged["content"], "isError": false}))
                    }.await;
                    match outcome {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err(error) => json!({"jsonrpc": "2.0", "id": id, "result": {
                            "content": [{"type": "text", "text": bounded(&error.to_string(), 2000)}],
                            "isError": true,
                        }}),
                    }
                }
                _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}),
            };
            axum::Json(response).into_response()
        })).with_state(state);
        let task = tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
        Ok(Self { url: format!("http://{addr}/mcp"), token, turn, task })
    }
    fn acp_entry(&self) -> Value {
        json!({"type": "http", "name": "tau", "url": self.url,
            "headers": [{"name": "Authorization", "value": format!("Bearer {}", self.token)}]})
    }
}

pub(crate) struct LiveSession {
    client: Client,
    mcp: McpBridge,
    session_id: String,
    scope: String,
}
impl LiveSession {
    pub(crate) async fn close(self) {
        let Self { client, mcp, session_id, .. } = self;
        client.shutdown(Some(&session_id)).await;
        drop(mcp);
    }
}

pub(crate) struct Client {
    group: super::ProcessGroup,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: FramedRead<ChildStdout, LinesCodec>,
    stderr: Arc<StdMutex<Vec<u8>>>,
    next_id: u64,
    resume: bool,
    close: bool,
}

#[derive(Debug)]
struct RpcError { method: &'static str, code: i64, login: bool, missing: bool }
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.login {
            write!(f, "Antigravity needs sign-in. Run `agy acp --login` as the Tau daemon user with its Antigravity HOME, then resume in Tau.")
        } else {
            write!(f, "Antigravity {} failed (ACP code {}). See the local agy log for details.", self.method, self.code)
        }
    }
}
impl std::error::Error for RpcError {}

impl Client {
    pub(crate) async fn connect(config: &Config, cwd: &Path, cancel: &CancellationToken) -> Result<Self> {
        ensure!(!cancel.is_cancelled(), "Antigravity run stopped");
        let bin = config.antigravity_bin.as_ref().context("Set TAU_ANTIGRAVITY_BIN to enable Antigravity on the daemon")?;
        let mut command = Command::new(bin);
        let tools = if config.antigravity_host_tools { "--dangerously-skip-permissions" } else { "--sandbox" };
        command.args(["acp", tools, "--disable-telemetry"]);
        if let Some(profile) = &config.antigravity_home {
            command.arg("--gemini-dir").arg(profile.join(".gemini"));
        }
        command.current_dir(cwd).env_clear()
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let base_env: &[&str] = &[
            "PATH", "LANG", "LC_ALL", "LC_CTYPE", "SSL_CERT_FILE", "SSL_CERT_DIR", "DBUS_SESSION_BUS_ADDRESS",
            "GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL", "AGY_ADC_AUTH", "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION", "GOOGLE_CLOUD_QUOTA_PROJECT",
        ];
        for name in base_env {
            if let Some(value) = std::env::var_os(name) { command.env(name, value); }
        }
        if config.antigravity_host_tools {
            for name in ["HOME", "USER", "LOGNAME", "SHELL", "TERM", "COLORTERM", "TZ", "TMPDIR",
                "XDG_RUNTIME_DIR", "SSH_AUTH_SOCK", "CARGO_HOME", "RUSTUP_HOME", "GOPATH", "GOMODCACHE"] {
                if let Some(value) = std::env::var_os(name) { command.env(name, value); }
            }
            if std::env::var_os("HOME").is_none() { command.env("HOME", cwd); }
        } else {
            let home = config.antigravity_home.as_ref().map(|p| p.as_os_str().to_owned())
                .or_else(|| std::env::var_os("HOME")).unwrap_or_else(|| cwd.as_os_str().to_owned());
            command.env("HOME", home);
        }
        #[cfg(unix)] command.process_group(0);
        let mut child = command.spawn().with_context(|| format!("Could not start Antigravity at {}", bin.display()))?;
        let stderr = Arc::new(StdMutex::new(Vec::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let buffer = stderr.clone();
            tokio::spawn(async move {
                let mut chunk = [0u8; 1024];
                while let Ok(n) = pipe.read(&mut chunk).await && n > 0 {
                    let mut guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
                    guard.extend_from_slice(&chunk[..n]);
                    if guard.len() > STDERR_LIMIT {
                        let drop_n = guard.len() - STDERR_LIMIT;
                        guard.drain(..drop_n);
                    }
                }
            });
        }
        let mut client = Self {
            group: super::ProcessGroup(child.id()),
            stdin: Some(child.stdin.take().context("Antigravity has no stdin")?),
            stdout: FramedRead::new(child.stdout.take().context("Antigravity has no stdout")?, LinesCodec::new_with_max_length(FRAME_LIMIT)),
            stderr, child, next_id: 0, resume: false, close: false,
        };
        let init = client.rpc("initialize", json!({"protocolVersion":1,"clientCapabilities":{},
            "clientInfo":{"name":"tau","version":env!("CARGO_PKG_VERSION")}}), cancel, None).await?;
        ensure!(init["protocolVersion"] == 1, "Antigravity must support ACP version 1");
        let capabilities = &init["agentCapabilities"]["sessionCapabilities"];
        client.resume = capabilities["resume"].is_object();
        client.close = capabilities["close"].is_object();
        Ok(client)
    }

    pub(crate) async fn session(&mut self, cwd: &Path, previous: Option<&str>, append_system: &str, mcp: Option<Value>, cancel: &CancellationToken) -> Result<(String, Value, bool)> {
        let cwd = cwd.to_str().context("Antigravity requires a UTF-8 working directory")?;
        let mut params = json!({"cwd":cwd,"mcpServers": mcp.into_iter().collect::<Vec<_>>()});
        if !append_system.is_empty() {
            params["_meta"] = json!({"antigravity":{"systemPrompt":{"append":append_system}}});
        }
        if self.resume && let Some(id) = previous {
            let mut resume_params = params.clone();
            resume_params["sessionId"] = json!(id);
            match self.rpc("session/resume", resume_params, cancel, None).await {
                Ok(options) => return Ok((id.to_owned(), options, true)),
                Err(error) if error.downcast_ref::<RpcError>().is_some_and(|error| error.missing) => {},
                Err(error) => return Err(error),
            }
        }
        let options = self.rpc("session/new", params, cancel, None).await?;
        let id = options["sessionId"].as_str().filter(|id| valid_session(id)).context("Antigravity did not return a valid session ID")?.to_owned();
        Ok((id, options, false))
    }

    pub(crate) async fn shutdown(mut self, session: Option<&str>) {
        if self.close && let Some(session) = session {
            let cancel = CancellationToken::new();
            let _ = timeout(Duration::from_secs(2), self.rpc("session/close", json!({"sessionId":session}), &cancel, None)).await;
        }
        drop(self.stdin.take());
        if matches!(timeout(EXIT_TIMEOUT, self.child.wait()).await, Ok(Ok(_))) {
            self.group.0 = None;
        }
    }

    async fn send(&mut self, frame: Value, deadline: Instant) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        ensure!(bytes.len() <= FRAME_LIMIT, "Antigravity request exceeds the ACP frame limit");
        bytes.push(b'\n');
        let stdin = self.stdin.as_mut().context("Antigravity stdin is closed")?;
        timeout_at(deadline, stdin.write_all(&bytes)).await.context("Antigravity stopped reading ACP input")??;
        Ok(())
    }

    async fn rpc(&mut self, method: &'static str, params: Value, cancel: &CancellationToken, turn: Option<(&mut Turn<'_>, &mut watch::Receiver<u64>)>) -> Result<Value> {
        let (mut turn, mut steer) = match turn { Some((turn, steer)) => (Some(turn), Some(steer)), None => (None, None) };
        self.next_id += 1;
        let mut active_id = self.next_id;
        let mut superseded_ids = HashSet::new();
        let session = params["sessionId"].as_str().map(str::to_owned);
        let send_deadline = Instant::now() + SETUP_TIMEOUT;
        let mut deadline = if turn.is_some() { None } else { Some(send_deadline) };
        tokio::select! { biased;
            _ = cancel.cancelled() => bail!("Antigravity run stopped"),
            result = self.send(json!({"jsonrpc":"2.0","id":active_id,"method":method,"params":params}), send_deadline) => result?,
        }
        let mut stopping = false;
        let mut child_exited = false;
        let mut paint = Instant::now();
        loop {
            let line = tokio::select! { biased;
                _ = cancel.cancelled(), if !stopping => {
                    if turn.is_none() { bail!("Antigravity run stopped"); }
                    stopping = true;
                    let stop_deadline = Instant::now() + STOP_TIMEOUT;
                    deadline = Some(stop_deadline);
                    self.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}), stop_deadline).await?;
                    continue;
                }
                _ = sleep_until(paint), if !stopping && turn.as_ref().is_some_and(|turn| turn.dirty) => {
                    let turn = turn.as_mut().unwrap();
                    turn.runtime.content.lock().await.live(turn.id, &turn.stream, turn.message("")).await?;
                    turn.dirty = false;
                    paint = Instant::now() + Duration::from_millis(50);
                    continue;
                }
                changed = async { steer.as_mut().unwrap().changed().await }, if !stopping && steer.is_some() => {
                    if changed.is_err() { steer = None; continue; }
                    let turn = turn.as_mut().unwrap();
                    let mut prompts = Vec::new();
                    {
                        let mut content = turn.runtime.content.lock().await;
                        if cancel.is_cancelled() { continue; }
                        let mut queue = content.transcript.as_ref().unwrap().queue.clone();
                        let blocked = queue.paused || queue.control.as_ref().is_some_and(|c| c.status == "waiting" && matches!(c.action.as_str(), "pause" | "prefix"));
                        if !blocked && !queue.requests.is_empty() {
                            let mode = turn.manager.inner.settings.get().agent.steering_mode;
                            let count = if mode == SteeringMode::All { queue.requests.len() } else { queue.requests.len().min(1) };
                            ensure!(queue.requests[..count].iter().map(|request| request.text.len()).sum::<usize>() <= TEXT_LIMIT,
                                "Queued Antigravity input exceeds 2 MiB; run a smaller queue prefix");
                            let requests = queue.requests.drain(..count).collect::<Vec<_>>();
                            prompts = requests.iter().map(|request| request.text.clone()).collect();
                            let mut entries = Vec::new();
                            if !turn.blocks.is_empty() {
                                for (acp_id, tool) in turn.tools.drain() {
                                    if !matches!(turn.blocks[tool.index]["toolState"].as_str(), Some("completed" | "failed")) {
                                        turn.carried_tools.insert(acp_id, CarriedTool { id: turn.blocks[tool.index]["id"].clone(), output: None, done: false });
                                    }
                                }
                                turn.carried_tools.retain(|_, carried| !carried.done);
                                for carried in turn.carried_tools.values_mut() { carried.output = None; }
                                entries.push(json!({"type":"message","origin":{"streamId":turn.stream},"message":turn.message("stop")}));
                                turn.blocks.clear();
                                turn.bytes = 0;
                                turn.tool_bytes = 0;
                                turn.dirty = false;
                                turn.stream = uuid::Uuid::new_v4().to_string();
                            }
                            entries.extend(std::mem::take(&mut *turn.attachments.lock().unwrap_or_else(|e| e.into_inner())));
                            entries.extend(requests.into_iter().map(|request| json!({"type":"message",
                                "origin":{"requestId":request.request_id,"requestRevision":request.revision},
                                "message":{"role":"user","content":request.text,"timestamp":request.timestamp_ms}})));
                            content.commit(turn.id, entries, Some(queue), None).await?;
                        }
                    }
                    if !prompts.is_empty() {
                        let last = prompts.len() - 1;
                        let blocks: Vec<Value> = prompts.into_iter().enumerate().map(|(i, text)| {
                            json!({"type":"text","text": if i < last { format!("{text}\n\n") } else { text }})
                        }).collect();
                        self.next_id += 1;
                        superseded_ids.insert(active_id);
                        active_id = self.next_id;
                        self.send(json!({"jsonrpc":"2.0","id":active_id,"method":"session/prompt","params":{"sessionId":session,"prompt":blocks}}),
                            Instant::now() + SETUP_TIMEOUT).await?;
                    }
                    continue;
                }
                result = async {
                    match deadline {
                        Some(at) => timeout_at(at, self.stdout.next()).await,
                        None => Ok(self.stdout.next().await),
                    }
                } => {
                    match result {
                        Err(_) if !child_exited => bail!("{}", if stopping { "Antigravity did not confirm Stop" } else { "Antigravity stopped responding" }),
                        Ok(None) | Err(_) => {
                            let tail = String::from_utf8_lossy(&self.stderr.lock().unwrap_or_else(|e| e.into_inner())).trim().to_owned();
                            if tail.is_empty() { bail!("Antigravity exited before its ACP reply"); }
                            bail!("Antigravity exited before its ACP reply: {}", bounded(&tail, 512));
                        }
                        Ok(Some(Err(_))) => bail!("Invalid or oversized Antigravity ACP frame"),
                        Ok(Some(Ok(line))) => line,
                    }
                }
                _ = self.child.wait(), if !child_exited => {
                    child_exited = true;
                    let drain = Instant::now() + Duration::from_millis(50);
                    deadline = Some(deadline.map_or(drain, |at| at.min(drain)));
                    continue;
                }
            };
            let frame: Value = serde_json::from_str(&line).map_err(|_| anyhow::anyhow!("Invalid Antigravity ACP JSON"))?;
            ensure!(frame["jsonrpc"] == "2.0", "Invalid Antigravity ACP version");
            if let Some(incoming) = frame["method"].as_str() {
                if let Some(request_id) = frame.get("id") {
                    let response = match incoming {
                        "session/request_permission" => {
                            if let Some(turn) = &mut turn { turn.permission_rejected = true; }
                            let reject = frame.pointer("/params/options").and_then(Value::as_array).into_iter().flatten()
                                .find(|option| option["kind"] == "reject_once").and_then(|option| option["optionId"].as_str());
                            let outcome = match reject.filter(|_| !stopping && !cancel.is_cancelled() && session.is_some()
                                && frame["params"]["sessionId"].as_str() == session.as_deref()) {
                                Some(option) => json!({"outcome":"selected","optionId":option}),
                                None => json!({"outcome":"cancelled"}),
                            };
                            json!({"result":{"outcome":outcome}})
                        }
                        _ => json!({"error":{"code":-32601,"message":"Client method not supported by Tau"}}),
                    };
                    let mut response = response;
                    response["jsonrpc"] = json!("2.0"); response["id"] = request_id.clone();
                    self.send(response, deadline.unwrap_or_else(|| Instant::now() + SETUP_TIMEOUT)).await?;
                } else if incoming == "session/update" && !stopping && let Some(turn) = &mut turn
                    && frame["params"]["sessionId"].as_str() == session.as_deref() {
                    let update = &frame["params"]["update"];
                    if let Some(text) = update["content"]["text"].as_str().filter(|text| !text.is_empty())
                        && update["content"]["type"] == "text"
                        && let Some(kind) = match update["sessionUpdate"].as_str() {
                            Some("agent_message_chunk") => Some("text"), Some("agent_thought_chunk") => Some("thinking"), _ => None,
                        } {
                        turn.bytes += text.len();
                        ensure!(turn.bytes <= TEXT_LIMIT, "Antigravity reply exceeds 2 MiB");
                        if let Some(block) = turn.blocks.last_mut().filter(|block| block["type"] == kind) {
                            let previous = block[kind].take();
                            if let Value::String(mut previous) = previous { previous.push_str(text); block[kind] = Value::String(previous); }
                        } else {
                            ensure!(turn.blocks.len() < BLOCK_LIMIT, "Antigravity sent too many reply blocks");
                            let mut block = json!({"type":kind,"timestamp":now_ms()});
                            block[kind] = json!(text); turn.blocks.push(block);
                        }
                        turn.dirty = true;
                    } else if matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update"))
                        && let Some(call) = update["toolCallId"].as_str().filter(|call| !call.is_empty() && call.len() <= 240) {
                        let status = update["status"].as_str();
                        let carried = turn.carried_tools.contains_key(call);
                        let tool_block_id = if carried {
                            turn.carried_tools[call].id.clone()
                        } else {
                            use std::collections::hash_map::Entry;
                            let tool = match turn.tools.entry(call.to_owned()) {
                                Entry::Occupied(entry) => entry.into_mut(),
                                Entry::Vacant(entry) => {
                                    ensure!(turn.blocks.len() < BLOCK_LIMIT, "Antigravity sent too many reply blocks");
                                    let index = turn.blocks.len();
                                    turn.blocks.push(json!({"type":"externalTool","id":format!("{}:{call}", turn.stream),
                                        "name":"Antigravity","toolState":"running","timestamp":now_ms(),"arguments":""}));
                                    entry.insert(Tool { index, output:None })
                                }
                            };
                            let block = &mut turn.blocks[tool.index];
                            if let Some(name) = update["name"].as_str().filter(|s| !s.is_empty()) {
                                block["name"] = json!(bounded(name, 64));
                            } else if block["name"] == "Antigravity"
                                && let Some(kind) = update["kind"].as_str().filter(|s| !s.is_empty()) {
                                block["name"] = json!(bounded(kind, 64));
                            }
                            if let Some(title) = update["title"].as_str() { block["arguments"] = json!(bounded(title, 512)); }
                            if let Some(state) = match status {
                                Some("pending" | "in_progress") => Some("running"),
                                Some("completed") => Some("completed"),
                                Some("failed") => Some("failed"),
                                _ => None,
                            } {
                                block["toolState"] = json!(state);
                            }
                            block["id"].clone()
                        };
                        if matches!(status, Some("completed" | "failed")) {
                            let raw = &update["rawOutput"];
                            let exit_code = raw["exit_code"].as_i64();
                            let failed = status == Some("failed") || exit_code.is_some_and(|code| code != 0);
                            if !carried && failed {
                                turn.blocks[turn.tools[call].index]["toolState"] = json!("failed");
                            }
                            if let Some(entry) = turn.carried_tools.get_mut(call) { entry.done = true; }
                            let raw_text = raw["output"].as_str().filter(|s| !s.is_empty())
                                .or_else(|| raw["error"].as_str().filter(|s| !s.is_empty()))
                                .or_else(|| {
                                    update["content"].as_array()?.iter().find_map(|item| {
                                        (item["type"] == "content" && item["content"]["type"] == "text")
                                            .then(|| item["content"]["text"].as_str().filter(|s| !s.is_empty())).flatten()
                                    })
                                })
                                .or_else(|| (failed && turn.permission_rejected).then_some("Permission rejected by Tau policy"));
                            if carried || raw_text.is_some() || exit_code.is_some() {
                                let output_slot = if carried { turn.carried_tools[call].output } else { turn.tools[call].output };
                                let old_bytes = output_slot.and_then(|index| turn.blocks[index]["text"].as_str()).map_or(0, str::len);
                                let remaining = TEXT_LIMIT - (turn.tool_bytes - old_bytes);
                                let limit = remaining.min(turn.tool_output_limit);
                                let mut text: std::borrow::Cow<'_, str> = match (raw_text, exit_code) {
                                    (Some(s), Some(code)) if code != 0 && !s.contains(&format!("Exit code: {code}")) => format!("{s}\nExit code: {code}").into(),
                                    (Some(s), _) => s.into(),
                                    (None, Some(code)) => format!("Exit code: {code}").into(),
                                    (None, None) => "".into(),
                                };
                                if text.len() > limit {
                                    let marker = exit_code.map_or_else(|| "[Output truncated]\n".to_owned(), |code| format!("[Output truncated; exit code {code}]\n"));
                                    let mut start = text.len() - limit.saturating_sub(marker.len());
                                    while !text.is_char_boundary(start) { start += 1; }
                                    text = if limit >= marker.len() { format!("{marker}{}", &text[start..]).into() } else { "".into() };
                                }
                                if carried || !text.is_empty() {
                                    let timestamp = output_slot.and_then(|index| turn.blocks[index]["timestamp"].as_u64()).unwrap_or_else(now_ms);
                                    let output = json!({"type":"externalToolResult","toolCallId":tool_block_id,"text":text,"isError":failed,"timestamp":timestamp});
                                    turn.tool_bytes = turn.tool_bytes - old_bytes + text.len();
                                    if let Some(index) = output_slot { turn.blocks[index] = output; } else {
                                        ensure!(turn.blocks.len() < BLOCK_LIMIT, "Antigravity sent too many reply blocks");
                                        let index = turn.blocks.len();
                                        if carried { turn.carried_tools.get_mut(call).unwrap().output = Some(index); }
                                        else { turn.tools.get_mut(call).unwrap().output = Some(index); }
                                        turn.blocks.push(output);
                                    }
                                }
                            }
                            if failed && turn.permission_rejected { turn.permission_rejected = false; }
                        }
                        if !carried || matches!(status, Some("completed" | "failed")) { turn.dirty = true; }
                    } else if update["sessionUpdate"] == "usage_update" {
                        let prev = (turn.tokens, turn.context_window);
                        turn.tokens = update["used"].as_u64().or(turn.tokens);
                        turn.context_window = update["size"].as_u64().filter(|n| (1024..=100_000_000).contains(n)).or(turn.context_window);
                        if (turn.tokens, turn.context_window) != prev {
                            if let Some(window) = turn.context_window {
                                turn.manager.record_antigravity_window(&turn.model.model_id, window);
                            }
                            let usage = turn.manager.context_usage(turn.settings, turn.model, turn.tokens, turn.context_window);
                            turn.manager.set_runtime_state(turn.id, turn.runtime, tau_net::SessionStatus::Running, None, Some(usage));
                        }
                    }
                }
                continue;
            }
            let reply_id = frame["id"].as_u64().context("Antigravity sent an unexpected reply ID")?;
            if superseded_ids.remove(&reply_id) {
                if !stopping {
                    if let Some(error) = frame.get("error") {
                        let code = error["code"].as_i64().context("Invalid Antigravity ACP error")?;
                        let detail = error["message"].as_str().unwrap_or_default();
                        return Err(RpcError {method, code, login: code == -32000 && detail == "Authentication required",
                            missing: false}.into());
                    }
                    if let Some(turn) = &mut turn && let Some(tokens) = frame.pointer("/result/usage/totalTokens").and_then(Value::as_u64) {
                        turn.tokens = Some(tokens);
                    }
                }
                continue;
            }
            ensure!(reply_id == active_id, "Antigravity sent an unexpected reply ID");
            if stopping { bail!("Antigravity run stopped"); }
            if let Some(error) = frame.get("error") {
                let code = error["code"].as_i64().context("Invalid Antigravity ACP error")?;
                let detail = error["message"].as_str().unwrap_or_default();
                return Err(RpcError {method, code, login: code == -32000 && detail == "Authentication required",
                    missing: method == "session/resume" && code == -32603 && detail.starts_with("Failed to read session ")}.into());
            }
            return frame.get("result").cloned().context("Antigravity reply has no result");
        }
    }
}

fn valid_session(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

struct Tool { index: usize, output: Option<usize> }
struct CarriedTool { id: Value, output: Option<usize>, done: bool }

struct Turn<'a> {
    manager: &'a AgentManager,
    settings: &'a Settings,
    id: &'a str,
    runtime: &'a Arc<SessionRuntime>,
    model: &'a SessionModel,
    stream: String,
    blocks: Vec<Value>,
    tools: HashMap<String, Tool>,
    carried_tools: HashMap<String, CarriedTool>,
    attachments: Arc<StdMutex<Vec<Value>>>,
    bytes: usize,
    tool_bytes: usize,
    tool_output_limit: usize,
    dirty: bool,
    permission_rejected: bool,
    tokens: Option<u64>,
    context_window: Option<u64>,
}
impl Turn<'_> {
    fn message(&self, stop: &str) -> Value {
        json!({"role":"assistant","content":self.blocks,"provider":PROVIDER,"model":self.model.model_id,
            "stopReason":stop,"timestamp":now_ms()})
    }
}

pub(super) async fn execute(manager: &AgentManager, id: &str, runtime: &Arc<SessionRuntime>, store: &StateStore,
    settings: &Settings, selected: &SessionModel, thinking: &str, cwd: &Path, project: &str, mut start: Start, cancel: &CancellationToken) -> Result<()> {
    let config = &manager.inner.config;
    let attachments = Arc::new(StdMutex::new(Vec::new()));
    let mut turn = Turn {manager, settings, id, runtime, model:selected, stream:uuid::Uuid::new_v4().to_string(), blocks:Vec::new(),
        tools:HashMap::new(), carried_tools:HashMap::new(), attachments:attachments.clone(), bytes:0, tool_bytes:0,
        tool_output_limit:settings.agent.max_tool_output_bytes,
        dirty:false, permission_rejected:false, tokens:None, context_window:None};
    let mut sent = false;
    let mut keep_live: Option<LiveSession> = None;
    let result: Result<(&str, Value)> = async {
        let system = settings.agent.model_system_prompts.get(&format!("{PROVIDER}/{}", selected.model_id)).map(String::as_str)
            .unwrap_or_else(|| if settings.agent.system_prompt == DEFAULT_SYSTEM_PROMPT { "" } else { &settings.agent.system_prompt });
        let append_system = [system, project].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
        let bin = config.antigravity_bin.as_ref().context("Set TAU_ANTIGRAVITY_BIN to enable Antigravity on the daemon")?;
        let cwd_str = cwd.to_str().context("Antigravity requires a UTF-8 working directory")?;
        let profile = config.antigravity_home.as_ref().map(|p| p.to_string_lossy()).unwrap_or_default();
        let mapped_thinking = settings.models.iter()
            .find(|model| model.provider == PROVIDER && model.id == selected.model_id)
            .and_then(|model| model.thinking_level_map.get(thinking));
        let scope = blake3::hash(&serde_json::to_vec(&json!([cwd_str, bin.to_string_lossy(), profile,
            config.antigravity_host_tools, selected.model_id, thinking, mapped_thinking, append_system]))?).to_hex().to_string();
        let previous = if !start.pending && let Some(head) = &start.previous {
            let entry = store.entry(id, head).await?;
            let marker = &entry["message"]["tauAntigravitySession"];
            if marker["owner"] == start.owner && marker["scope"] == scope {
                marker["sessionId"].as_str().filter(|id| valid_session(id)).map(str::to_owned)
            } else { None }
        } else { None };
        let mut existing = runtime.content.lock().await.agent.as_mut().and_then(|agent| agent.antigravity.take());
        let reusable = existing.as_mut().is_some_and(|live| !start.pending && live.scope == scope
            && previous.as_deref() == Some(live.session_id.as_str())
            && matches!(live.client.child.try_wait(), Ok(None)));
        let (mut client, mcp, session, resumed) = if reusable {
            let live = existing.unwrap();
            (live.client, live.mcp, live.session_id, true)
        } else {
            if let Some(old) = existing { old.close().await; }
            let mcp = McpBridge::start(config, cwd).await?;
            let mut client = Client::connect(config, cwd, cancel).await?;
            let (session, mut options, resumed) = client.session(cwd, previous.as_deref(), &append_system, Some(mcp.acp_entry()), cancel).await?;
            manager.publish_antigravity_models(&options);
            if selected.model_id != "default" {
                let option = options["configOptions"].as_array().into_iter().flatten().find(|option| option["category"] == "model");
                if let Some(option) = option && option["options"].as_array().into_iter().flatten().any(|value| value["value"] == selected.model_id) {
                    if option["currentValue"] != selected.model_id {
                        let config_id = option["id"].as_str().context("Antigravity picker option has no ID")?;
                        options = client.rpc("session/set_config_option", json!({"sessionId":session,"configId":config_id,"value":selected.model_id}), cancel, None).await?;
                        ensure!(options["configOptions"].as_array().into_iter().flatten().any(|option| option["category"] == "model" && option["currentValue"] == selected.model_id),
                            "Antigravity did not apply the selected model");
                    }
                } else {
                    bail!("Antigravity model {} is not available. Refresh the `antigravity` model catalog or choose `antigravity/default`.", selected.model_id);
                }
            }
            if let Some(option) = options["configOptions"].as_array().into_iter().flatten().find(|option| option["category"] == "thought_level") {
                let available: Vec<&str> = option["options"].as_array().into_iter().flatten()
                    .filter_map(|value| value["value"].as_str()).collect();
                if !available.is_empty() {
                    let desired = match mapped_thinking {
                        Some(None) => None,
                        Some(Some(mapped)) => {
                            ensure!(available.contains(&mapped.as_str()),
                                "Antigravity model {} does not support mapped thinking level '{}' (available: {}).",
                                selected.model_id, mapped, available.join(", "));
                            Some(mapped.as_str())
                        }
                        None if thinking == "max" => available.iter().copied().enumerate().max_by_key(|(i, level)| (match *level {
                            "off" | "none" => 0, "minimal" => 1, "low" => 2, "medium" => 3, "high" => 4, "xhigh" => 5, "max" => 6, _ => 7,
                        }, *i)).map(|(_, level)| level),
                        None if thinking == "off" => {
                            let matched = ["off", "none"].into_iter().find(|candidate| available.contains(candidate));
                            ensure!(matched.is_some(),
                                "Antigravity model {} does not support thinking level '{}' (available: {}). Use `/thinking <level>` or `/thinking max`.",
                                selected.model_id, thinking, available.join(", "));
                            matched
                        }
                        None => {
                            ensure!(available.contains(&thinking),
                                "Antigravity model {} does not support thinking level '{}' (available: {}). Use `/thinking <level>` or `/thinking max`.",
                                selected.model_id, thinking, available.join(", "));
                            Some(thinking)
                        }
                    };
                    if let Some(desired) = desired && option["currentValue"] != desired {
                        let config_id = option["id"].as_str().context("Antigravity picker option has no ID")?;
                        let updated = client.rpc("session/set_config_option", json!({"sessionId":session,"configId":config_id,"value":desired}), cancel, None).await?;
                        ensure!(updated["configOptions"].as_array().into_iter().flatten().any(|option| option["category"] == "thought_level" && option["currentValue"] == desired),
                            "Antigravity did not apply the selected thought_level");
                    }
                }
            }
            (client, mcp, session, resumed)
        };
        let mut prompt = Vec::new();
        let mut current = start.prompts;
        if !resumed {
            let entries = tokio::select! { _ = cancel.cancelled() => bail!("Antigravity run stopped"), result = store.context(id, selected) => result? };
            let split = if start.pending {
                entries.iter().rposition(|e| e["message"]["role"] == "assistant"
                    && !matches!(e["message"]["stopReason"].as_str(), Some("error" | "aborted" | "toolUse"))).map_or(0, |i| i+1)
            } else { entries.len().checked_sub(current.len()).context("Antigravity turn is missing saved prompts")? };
            if start.pending { current.clear(); }
            let mut lines = Vec::new();
            for (i, entry) in entries.iter().enumerate() {
                let message = &entry["message"];
                let role = message["role"].as_str().unwrap_or_default();
                let text = if let Some(s) = message["content"].as_str() { s.to_owned() }
                    else { message["content"].as_array().into_iter().flatten()
                        .filter(|part| part["type"] == "text")
                        .filter_map(|part| part["text"].as_str())
                        .collect::<Vec<_>>().join("\n") };
                if role == "user" && i >= split {
                    if start.pending { current.push(text); }
                } else if !text.is_empty() && matches!(role, "user" | "assistant") {
                    lines.push(format!("{role}: {}\n", json!(bounded(&text, REPLAY_TURN_LIMIT))));
                } else if entry["type"] == "compaction" && entry["details"]["kind"] != "codex-native-compaction"
                    && let Some(summary) = entry["summary"].as_str().filter(|s| !s.is_empty()) {
                    lines.push(format!("Previous summary: {}\n", json!(bounded(summary, REPLAY_TURN_LIMIT))));
                }
            }
            let mut kept = Vec::new();
            let mut used = 0usize;
            for line in lines.iter().rev() {
                if used + line.len() > REPLAY_LIMIT && !kept.is_empty() { break; }
                used += line.len();
                kept.push(line.as_str());
            }
            let omitted = kept.len() < lines.len();
            kept.reverse();
            let mut history = String::with_capacity(used + 32);
            if omitted { history.push_str("[Earlier turns omitted]\n"); }
            for line in kept { history.push_str(line); }
            if start.pending {
                prompt.push(json!({"type":"text","text":"A previous attempt may have changed files or caused external effects. Inspect the workspace before continuing and do not repeat an effect whose outcome is unknown.\n\n"}));
            }
            if !history.is_empty() {
                prompt.push(json!({"type":"text","text":format!("Earlier Tau transcript for context only. Do not execute old requests again.\n{history}\n")}));
            }
        }
        ensure!(!current.is_empty(), "No pending prompt for Antigravity");
        ensure!(current.iter().map(String::len).sum::<usize>() <= TEXT_LIMIT, "Pending Antigravity input exceeds 2 MiB; fork before the interrupted turn");
        let last = current.len() - 1;
        prompt.extend(current.into_iter().enumerate().map(|(i, text)| {
            json!({"type":"text","text": if i < last { format!("{text}\n\n") } else { text }})
        }));
        sent = true;
        *mcp.turn.lock().unwrap_or_else(|e| e.into_inner()) = Some(McpTurn { cancel: cancel.clone(), attachments: attachments.clone() });
        let reply = client.rpc("session/prompt", json!({"sessionId":session,"prompt":prompt}), cancel, Some((&mut turn, &mut start.steer))).await;
        *mcp.turn.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let reply = reply?;
        let stop = match reply["stopReason"].as_str() {
            Some("end_turn" | "refusal") => "stop",
            Some("max_tokens" | "max_turn_requests") => "length",
            Some("cancelled") => bail!("Antigravity run stopped"),
            _ => bail!("Antigravity did not report a valid turn outcome"),
        };
        turn.tokens = turn.tokens.or_else(|| reply["usage"]["totalTokens"].as_u64());
        let checkpoint = json!({"owner":start.owner,"scope":scope,"sessionId":session});
        keep_live = Some(LiveSession { client, mcp, session_id: session, scope });
        Ok((stop, checkpoint))
    }.await;
    for block in &mut turn.blocks {
        if block["type"] == "externalTool" && !matches!(block["toolState"].as_str(), Some("completed" | "failed")) {
            block["toolState"] = json!(if result.is_err() { "interrupted" } else { "completed" });
        }
    }
    for carried in turn.carried_tools.values().filter(|carried| !carried.done) {
        if turn.blocks.len() < BLOCK_LIMIT {
            turn.blocks.push(json!({"type":"externalToolResult","toolCallId":carried.id,
                "text":if result.is_err() { "Interrupted" } else { "" },"isError":result.is_err(),"timestamp":now_ms()}));
        }
    }
    let mut message = turn.message(result.as_ref().map_or(if cancel.is_cancelled() {"aborted"} else {"error"}, |(stop, _)| *stop));
    if let Ok((_, checkpoint)) = &result {
        message["tauAntigravitySession"] = checkpoint.clone();
        if let Some(tokens) = turn.tokens { message["tauContextTokens"] = json!(tokens); }
        if let Some(window) = turn.context_window {
            message["tauContextWindow"] = json!(window);
            manager.record_antigravity_window(&selected.model_id, window);
        }
    }
    let result = result.map_err(|error| if sent {
        anyhow::anyhow!("{error}. Review any changes before resuming; Tau did not retry this turn.")
    } else { error });
    if let Err(error) = &result { message["errorMessage"] = json!(bounded(&error.to_string(), 4096)); }
    {
        let mut content = runtime.content.lock().await;
        content.append(id, json!({"type":"message","origin":{"streamId":turn.stream},"message":message})).await?;
        let delivered = std::mem::take(&mut *attachments.lock().unwrap_or_else(|e| e.into_inner()));
        for mut attachment in delivered {
            if let Ok((_, checkpoint)) = &result {
                attachment["message"]["tauAntigravitySession"] = checkpoint.clone();
            }
            content.append(id, attachment).await?;
        }
        if let Some(live) = keep_live.take() {
            if !cancel.is_cancelled() && !manager.inner.shutting_down.load(Ordering::Acquire)
                && let Some(agent) = content.agent.as_mut() {
                agent.antigravity = Some(live);
            } else {
                drop(content);
                live.close().await;
            }
        }
    }
    result.map(|_| ())
}
