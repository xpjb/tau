use super::{AgentManager, Config, Settings, StateStore, Value, json};
use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tau_net::{ContextUsage, PromptDisposition, SessionStatus, ToolState};

async fn fixture(host_tools: bool) -> (tempfile::TempDir, Config, AgentManager) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let cwd = path.join("workspace");
    let home = path.join("home");
    let bin = path.join("agy");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(path.join("outbox")).unwrap();
    std::fs::write(cwd.join("deliver.txt"), "hello tau attachment").unwrap();
    std::fs::write(&bin, include_bytes!("../../support/fake-agy.py")).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = Config {
        bind: "127.0.0.1:0".parse().unwrap(), bind_v6: None,
        settings_path: path.join("settings.json"), codex_auth_source: None,
        antigravity_bin: Some(bin), antigravity_home: Some(home), antigravity_host_tools: host_tools, cwd,
        database_path: path.join("tau.sqlite3"), telemetry_path: path.join("crashes.jsonl"),
        attachment_root: path.join("outbox"), upload_root: path.join("uploads"),
    };
    let mut settings = Settings::default();
    settings.agent.system_prompt = "Custom Tau system instructions".into();
    settings.daemon.generate_titles = true;
    settings.daemon.idle_timeout_seconds = 0;
    std::fs::write(&config.settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
    let manager = AgentManager::new(config.clone(), StateStore::load(config.database_path.clone()).await.unwrap()).await.unwrap();
    (root, config, manager)
}

async fn state(manager: &AgentManager, id: &str, expected: SessionStatus) -> Option<String> {
    let runtime = manager.runtime(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = runtime.snapshot();
            if snapshot.status == expected { return snapshot.detail; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("chat did not settle as expected")
}

fn wire(cwd: &Path, method: &str) -> Vec<Value> {
    std::fs::read_to_string(cwd.join("wire.jsonl")).unwrap().lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["method"] == method).collect()
}

#[tokio::test]
async fn catalog_stream_queue_restart_and_fork_use_the_same_backend() {
    let (_root, config, manager) = fixture(true).await;
    assert!(manager.model_catalog().models.iter().any(|model| model.value == "antigravity/default"));
    manager.refresh_model_catalog("antigravity").await.unwrap();
    assert!(manager.model_catalog().models.iter().any(|model| model.value == "antigravity/gemini-fixture"));
    assert!(wire(&config.cwd, "session/prompt").is_empty(), "Catalog refresh must not run a prompt");
    let chosen: tau_net::SessionModel = "antigravity/gemini-fixture".parse().unwrap();
    let id = manager.create_session_with_model("general", &chosen, None).await.unwrap();
    let runtime = manager.runtime(&id).await.unwrap();
    manager.prompt(&id, "hold first", "first").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if runtime.content.lock().await.transcript.as_ref().unwrap().events().any(|event| event.phase == crate::transcript::EventPhase::Live && event.text == "Streamed hold first with gemini-fixture") { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("reply should arrive before the turn is finished");
    assert!(matches!(manager.prompt(&id, "queued second", "second").await.unwrap().disposition, PromptDisposition::Queued));
    std::fs::write(config.cwd.join("release-first"), "").unwrap();
    state(&manager, &id, SessionStatus::Idle).await;
    let events: Vec<Value> = runtime.content.lock().await.transcript.as_ref().unwrap().events().map(|e| serde_json::to_value(e).unwrap()).collect();
    assert!(events.iter().any(|e| e["phase"] == "saved" && e["text"] == "Streamed queued second with gemini-fixture — done"));
    assert!(events.iter().any(|e| e["kind"] == "thinking" && e["text"] == "Thinking π"));
    let read_call = events.iter().find(|e| e["kind"] == "tool" && e["toolName"] == "read_file" && e["text"] == "Read config").unwrap();
    assert_eq!(read_call["toolState"], "completed");
    let call = events.iter().find(|e| e["kind"] == "tool" && e["toolName"] == "run_command" && e["text"] == "Run fixture").unwrap();
    assert_eq!(call["toolState"], "completed");
    assert!(events.iter().any(|e| e["role"] == "tool" && e["toolCallId"] == call["toolCallId"]
        && e["text"] == "Fixture shell output\nExit code: 0" && e["isError"] == false));
    assert!(events.iter().any(|e| e["attachment"]["fileName"] == "deliver.txt"
        && e["attachment"]["caption"] == "Fixture artifact" && e["attachment"]["kind"] == "file"),
        "MCP send_file must publish a Tau attachment card: {events:?}");
    let transcript = manager.inner.state.get(&id).await.unwrap().unwrap();
    assert!(!transcript.needs_turn, "external tool activity is not a new Tau tool request");
    assert_eq!(transcript.tokens, Some(24));
    assert_eq!(transcript.context_window, Some(1_048_576));
    assert_eq!(manager.runtime(&id).await.unwrap().snapshot().context_usage,
        Some(ContextUsage { tokens: Some(24), context_window: Some(1_048_576) }));
    let starts = wire(&config.cwd, "process/start");
    assert_eq!(starts.len(), 2, "Catalog refresh + one persistent worker reused across both turns");
    assert_eq!(starts[1]["gemini_dir"], config.antigravity_home.as_ref().unwrap().join(".gemini").to_string_lossy().as_ref());
    if let Some(host_home) = std::env::var_os("HOME") {
        assert_eq!(starts[1]["home"], host_home.to_string_lossy().as_ref());
    }
    let news = wire(&config.cwd, "session/new");
    assert_eq!(news[1]["params"]["_meta"]["antigravity"]["systemPrompt"]["append"], "Custom Tau system instructions");
    let first = wire(&config.cwd, "session/prompt");
    assert_eq!(first.len(), 2, "Automatic titles must not open an agent turn");
    let session = &first[0]["params"]["sessionId"];
    assert_eq!(first[1]["params"]["sessionId"], *session);
    assert_eq!(first[0]["params"]["prompt"], json!([{"type":"text","text":"hold first"}]));
    assert_eq!(first[1]["params"]["prompt"], json!([{"type":"text","text":"queued second"}]));
    manager.shutdown().await;
    drop(manager);

    let store = StateStore::load(config.database_path.clone()).await.unwrap();
    let manager = AgentManager::new(config.clone(), store).await.unwrap();
    assert!(manager.model_catalog().models.iter().any(|model| model.value == "antigravity/gemini-fixture"),
        "Discovered Antigravity models must persist across daemon restarts");
    let id_for_check = id.clone();
    let read_id = read_call["id"].as_str().unwrap().to_owned();
    let recovered = manager.inner.state.read(move |db| {
        let raw: String = db.query_row("SELECT data FROM events WHERE session_id=?1 AND id=?2", rusqlite::params![id_for_check, read_id], |r| r.get(0))?;
        Ok(serde_json::from_str::<tau_net::Event>(&raw)?.tool_state)
    }).await.unwrap();
    assert_eq!(recovered, Some(ToolState::Completed), "Completed non-shell tool must not become interrupted on restart");
    manager.prompt(&id, "after restart", "third").await.unwrap();
    state(&manager, &id, SessionStatus::Idle).await;
    let fork = manager.clone_session(&id).await.unwrap();
    manager.prompt(&fork, "different chat", "fork-prompt").await.unwrap();
    state(&manager, &fork, SessionStatus::Idle).await;
    let prompts = wire(&config.cwd, "session/prompt");
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[2]["params"]["sessionId"], *session);
    assert_ne!(prompts[3]["params"]["sessionId"], *session);
    let replay = prompts[3]["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(replay.contains("Streamed after restart"));
    assert!(!replay.contains("Fixture shell output"), "Replay must not include raw tool output blobs");
    assert!(!replay.contains("Run fixture"), "Replay must not include raw tool call arguments");
    assert!(replay.ends_with("\n\n"), "Replay prefix must separate from the current user prompt");
    assert_eq!(prompts[3]["params"]["prompt"][1]["text"], "different chat");
    std::fs::write(config.cwd.join("missing-cache"), "").unwrap();
    manager.close_session(&id).await.unwrap();
    manager.prompt(&id, "lost CLI cache", "cache").await.unwrap();
    state(&manager, &id, SessionStatus::Idle).await;
    let prompts = wire(&config.cwd, "session/prompt");
    assert_eq!(prompts.len(), 5);
    assert_ne!(prompts[4]["params"]["sessionId"], *session);
    assert!(prompts[4]["params"]["prompt"][0]["text"].as_str().unwrap().contains("Streamed after restart"));
    let config_calls = wire(&config.cwd, "session/set_config_option");
    let model_calls: Vec<_> = config_calls.iter().filter(|c| c["params"]["configId"] == "model").collect();
    let thought_calls: Vec<_> = config_calls.iter().filter(|c| c["params"]["configId"] == "thought_level").collect();
    assert_eq!(model_calls.len(), 4, "Chosen model must be set after every fresh session open/resume");
    assert_eq!(thought_calls.len(), 4, "Default max thinking must resolve to xhigh after every fresh session open/resume");
    assert!(thought_calls.iter().all(|c| c["params"]["value"] == "xhigh"));
    manager.shutdown().await;
}

#[tokio::test]
async fn thought_level_resolves_max_validates_explicit_levels_and_honors_model_map() {
    let (_root, config, manager) = fixture(true).await;
    let neon: tau_net::SessionModel = "antigravity/gemini-fixture".parse().unwrap();
    let id = manager.create_session_with_model("general", &neon, None).await.unwrap();

    // Unsupported explicit level on gemini-fixture (minimal) must fail loudly with available levels.
    manager.prompt(&id, "/thinking minimal", "set-minimal").await.unwrap();
    manager.prompt(&id, "try minimal", "p1").await.unwrap();
    let detail = state(&manager, &id, SessionStatus::Error).await.unwrap();
    assert!(detail.contains("does not support thinking level 'minimal'"), "{detail}");
    assert!(detail.contains("low, medium, high, xhigh"), "{detail}");
    assert!(wire(&config.cwd, "session/prompt").is_empty());

    // Switching to a model that supports minimal must apply minimal directly.
    let minimal_model: tau_net::SessionModel = "antigravity/gemini-minimal-fixture".parse().unwrap();
    let id2 = manager.create_session_with_model("general", &minimal_model, None).await.unwrap();
    manager.prompt(&id2, "/thinking minimal", "set-min-2").await.unwrap();
    manager.prompt(&id2, "run minimal", "p2").await.unwrap();
    assert_eq!(state(&manager, &id2, SessionStatus::Idle).await, None);
    let thought_calls: Vec<_> = wire(&config.cwd, "session/set_config_option").into_iter()
        .filter(|c| c["params"]["configId"] == "thought_level").collect();
    assert_eq!(thought_calls.last().unwrap()["params"]["value"], "minimal");

    // Explicit thinking_level_map override on a model applies instead of the raw level.
    let mut settings = manager.inner.settings.get();
    let mut map = std::collections::BTreeMap::new();
    map.insert("high".into(), Some("medium".into()));
    settings.models.push(crate::settings::ModelSettings {
        provider: "antigravity".into(),
        id: "gemini-fixture".into(),
        name: "Fixture Gemini".into(),
        context_window: None,
        thinking_level_map: map,
    });
    manager.set_settings(settings.revision, settings).await.unwrap();
    let id3 = manager.create_session_with_model("general", &neon, None).await.unwrap();
    manager.prompt(&id3, "/thinking high", "set-high").await.unwrap();
    manager.prompt(&id3, "run mapped", "p3").await.unwrap();
    assert_eq!(state(&manager, &id3, SessionStatus::Idle).await, None);
    let thought_calls: Vec<_> = wire(&config.cwd, "session/set_config_option").into_iter()
        .filter(|c| c["params"]["configId"] == "thought_level").collect();
    assert_eq!(thought_calls.last().unwrap()["params"]["value"], "medium");
    manager.shutdown().await;
}

#[tokio::test]
async fn login_and_unconfirmed_stop_pause_without_retrying_or_reusing_an_uncommitted_session() {
    let (_root, config, manager) = fixture(false).await;
    let model: tau_net::SessionModel = "antigravity/default".parse().unwrap();
    let id = manager.create_session_with_model("general", &model, None).await.unwrap();
    let runtime = manager.runtime(&id).await.unwrap();
    std::fs::write(config.cwd.join("needs-login"), "").unwrap();
    manager.prompt(&id, "wait for stop", "first").await.unwrap();
    assert!(state(&manager, &id, SessionStatus::Error).await.unwrap().contains("agy acp --login"));
    assert!(wire(&config.cwd, "session/prompt").is_empty());
    assert!(manager.inner.state.queue(&id).await.unwrap().paused);
    std::fs::remove_file(config.cwd.join("needs-login")).unwrap();
    let generation = runtime.content.lock().await.transcript.as_ref().unwrap().generation.clone();
    manager.queue_control(&id, &generation, "play", tau_net::QueueOperation::Resume { run_id: None }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if runtime.content.lock().await.transcript.as_ref().unwrap().events().any(|e| e.text == "Streamed wait for stop with default") { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    manager.abort(&id, "stop").await.unwrap();
    let detail = state(&manager, &id, SessionStatus::Idle).await.unwrap();
    assert!(detail.contains("Tau did not retry"), "{detail}");
    assert!(manager.inner.state.queue(&id).await.unwrap().paused);
    assert_eq!(wire(&config.cwd, "session/prompt").len(), 1);
    assert_eq!(wire(&config.cwd, "session/cancel").len(), 1);
    assert!(wire(&config.cwd, "session/resume").is_empty());
    let last = manager.inner.state.get(&id).await.unwrap().unwrap().head.unwrap();
    let saved = manager.inner.state.entry(&id, &last).await.unwrap();
    assert_eq!(saved["message"]["stopReason"], "aborted");
    assert!(saved["message"]["tauAntigravitySession"].is_null());
    let blocks = saved["message"]["content"].as_array().unwrap();
    assert!(blocks.iter().any(|b| b["type"] == "externalToolResult" && b["isError"] == true && b["text"] == "Permission rejected by Tau policy"));
    let starts = wire(&config.cwd, "process/start");
    assert_eq!(starts[0]["home"], config.antigravity_home.as_ref().unwrap().to_string_lossy().as_ref());
    manager.prompt(&id, "new direction", "next").await.unwrap();
    manager.queue_control(&id, &generation, "continue", tau_net::QueueOperation::Resume { run_id: None }).await.unwrap();
    state(&manager, &id, SessionStatus::Idle).await;
    let prompts = wire(&config.cwd, "session/prompt");
    assert_eq!(prompts.len(), 2);
    assert_ne!(prompts[0]["params"]["sessionId"], prompts[1]["params"]["sessionId"]);
    assert!(prompts[1]["params"]["prompt"][0]["text"].as_str().unwrap().contains("external effects"));
    manager.shutdown().await;
}

#[tokio::test]
async fn silent_turn_ignores_http_idle_timeout_and_detects_exit_with_inherited_stdout() {
    let (_root, _config, manager) = fixture(true).await;
    let mut settings = manager.inner.settings.get();
    settings.agent.http_idle_timeout_seconds = 1;
    manager.set_settings(settings.revision, settings).await.unwrap();
    let model: tau_net::SessionModel = "antigravity/default".parse().unwrap();
    let id = manager.create_session_with_model("general", &model, None).await.unwrap();
    manager.prompt(&id, "silent turn", "silent").await.unwrap();
    assert_eq!(state(&manager, &id, SessionStatus::Idle).await, None);
    let runtime = manager.runtime(&id).await.unwrap();
    assert!(runtime.content.lock().await.transcript.as_ref().unwrap().events()
        .any(|e| e.phase == crate::transcript::EventPhase::Saved && e.text == "Finished silent turn"));

    manager.prompt(&id, "exit with leaked stdout", "crash").await.unwrap();
    let detail = state(&manager, &id, SessionStatus::Error).await.unwrap();
    assert!(detail.contains("Antigravity exited before its ACP reply: boom"), "{detail}");
    manager.shutdown().await;
}

#[tokio::test]
async fn mid_turn_steering_carries_tools_respects_pause_control_and_cancels_cleanly() {
    let (_root, config, manager) = fixture(true).await;
    let model: tau_net::SessionModel = "antigravity/default".parse().unwrap();
    let id = manager.create_session_with_model("general", &model, None).await.unwrap();
    let runtime = manager.runtime(&id).await.unwrap();

    // 1. Double mid-turn steer with a running tool carried across both steer boundaries.
    manager.prompt(&id, "steer hold", "s1").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if runtime.content.lock().await.transcript.as_ref().unwrap().events()
                .any(|e| e.phase == crate::transcript::EventPhase::Live && e.tool_name.as_deref() == Some("run_command") && e.text == "Long step") { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("initial turn should stream running tool before steer");

    assert!(matches!(manager.prompt(&id, "steer hold again", "s2").await.unwrap().disposition, PromptDisposition::Queued));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if runtime.content.lock().await.transcript.as_ref().unwrap().queue.requests.is_empty()
                && wire(&config.cwd, "session/prompt").len() == 2 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("first steer should drain immediately while turn is running");

    assert!(matches!(manager.prompt(&id, "steer final", "s3").await.unwrap().disposition, PromptDisposition::Queued));
    assert_eq!(state(&manager, &id, SessionStatus::Idle).await, None);

    let events: Vec<Value> = runtime.content.lock().await.transcript.as_ref().unwrap().events()
        .map(|e| serde_json::to_value(e).unwrap()).collect();
    let pre_tool = events.iter().find(|e| e["kind"] == "tool" && e["text"] == "Long step").unwrap();
    let steer1 = events.iter().find(|e| e["role"] == "user" && e["text"] == "steer hold again").unwrap();
    let steer2 = events.iter().find(|e| e["role"] == "user" && e["text"] == "steer final").unwrap();
    let tool_res = events.iter().find(|e| e["role"] == "tool" && e["text"] == "Carried tool output").unwrap();
    let final_reply = events.iter().find(|e| e["role"] == "assistant" && e["text"] == "Steered: steer final").unwrap();
    assert!(pre_tool["order"].as_u64() < steer1["order"].as_u64());
    assert!(steer1["order"].as_u64() < steer2["order"].as_u64());
    assert!(steer2["order"].as_u64() < tool_res["order"].as_u64());
    assert_eq!(tool_res["toolCallId"], pre_tool["toolCallId"], "carried tool result must link to pre-steer tool card");
    assert_eq!(tool_res["isError"], false);
    assert_eq!(final_reply["phase"], "saved");

    // Next normal turn must reuse the same persistent worker and session ID without replay.
    manager.prompt(&id, "after steer", "s4").await.unwrap();
    assert_eq!(state(&manager, &id, SessionStatus::Idle).await, None);
    assert_eq!(wire(&config.cwd, "process/start").len(), 1);
    let prompts = wire(&config.cwd, "session/prompt");
    assert_eq!(prompts.len(), 4);
    let sid = &prompts[0]["params"]["sessionId"];
    assert!(prompts.iter().all(|p| &p["params"]["sessionId"] == sid));
    assert_eq!(prompts[3]["params"]["prompt"], json!([{"type":"text","text":"after steer"}]));

    // 2. Waiting Pause control blocks mid-turn steer until cancelled.
    manager.prompt(&id, "steer hold", "p1").await.unwrap();
    let (generation, run_id) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let content = runtime.content.lock().await;
            let t = content.transcript.as_ref().unwrap();
            if t.events().any(|e| e.phase == crate::transcript::EventPhase::Live && e.text == "Working before steer")
                && t.queue.run_id.is_some() {
                break (t.generation.clone(), t.queue.run_id.clone());
            }
            drop(content);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    manager.queue_control(&id, &generation, "pause-cmd", tau_net::QueueOperation::Pause { run_id, boundary: "turn".into() }).await.unwrap();
    assert!(matches!(manager.prompt(&id, "after pause cancel", "p2").await.unwrap().disposition, PromptDisposition::Queued));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(wire(&config.cwd, "session/prompt").len(), 5, "waiting Pause control must prevent mid-turn steer");
    assert_eq!(runtime.content.lock().await.transcript.as_ref().unwrap().queue.requests.len(), 1);

    manager.queue_control(&id, &generation, "cancel-pause", tau_net::QueueOperation::Cancel { control_id: "pause-cmd".into() }).await.unwrap();
    assert_eq!(state(&manager, &id, SessionStatus::Idle).await, None);
    assert_eq!(wire(&config.cwd, "session/prompt").len(), 6, "cancelling Pause control must wake mid-turn steer");
    assert!(runtime.content.lock().await.transcript.as_ref().unwrap().events()
        .any(|e| e.phase == crate::transcript::EventPhase::Saved && e.text == "Steered: after pause cancel"));

    // 3. Cancel (Stop) after a mid-turn steer settles cleanly and marks unfinished carried tool as error.
    manager.prompt(&id, "steer hold", "c1").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if runtime.content.lock().await.transcript.as_ref().unwrap().events()
                .any(|e| e.phase == crate::transcript::EventPhase::Live && e.text == "Working before steer") { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    manager.prompt(&id, "steer hold again", "c2").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if wire(&config.cwd, "session/prompt").len() == 8 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    manager.abort(&id, "stop-after-steer").await.unwrap();
    let detail = state(&manager, &id, SessionStatus::Idle).await.unwrap();
    assert!(detail.contains("Tau did not retry"), "{detail}");
    assert_eq!(wire(&config.cwd, "session/cancel").len(), 1);
    let final_events: Vec<Value> = runtime.content.lock().await.transcript.as_ref().unwrap().events()
        .map(|e| serde_json::to_value(e).unwrap()).collect();
    let last_tool = final_events.iter().rev().find(|e| e["kind"] == "tool" && e["text"] == "Long step").unwrap();
    assert!(final_events.iter().any(|e| e["role"] == "tool" && e["toolCallId"] == last_tool["toolCallId"] && e["isError"] == true),
        "unfinished carried tool must be marked failed/interrupted on abort");
    manager.shutdown().await;
}
