use super::*;
use std::sync::Arc;
use tau_net::{
    PROTOCOL_VERSION, ServerMessage,
    quic::Server,
    sync::{ControlClient, ControlServer, StreamKind},
};

#[tokio::test]
async fn private_diagnostics_upload_over_quic_control_without_leaking_secrets() {
    let root = tempfile::tempdir().unwrap();
    let first_secret = "private chat and bearer token";
    record(root.path(), "rust.panic", first_secret, Some(("src/main.rs", 42)), false);
    let pending = root.path().join(PENDING_REPORT);
    let local = root.path().join(LOCAL_TRACE);
    let first = std::fs::read(&pending).unwrap();
    let report: CrashReport = serde_json::from_slice(&first).unwrap();
    assert_eq!(report.schema, 2);
    assert_eq!(report.exception_class, "rust.panic");
    assert_eq!(report.stack[0].file_name.as_deref(), Some("src/main.rs"));
    assert_eq!(report.stack[0].line_number, 42);
    assert!(first.len() < MAX_CRASH_BYTES);
    assert!(!String::from_utf8_lossy(&first).contains(first_secret));
    assert!(std::fs::read_to_string(&local).unwrap().contains(first_secret));

    let second_secret = "new private failure";
    record(root.path(), "app.tau.FatalError", second_secret, None, false);
    assert_eq!(std::fs::read(&pending).unwrap(), first, "The first unsent report must remain pending");
    assert!(std::fs::read_to_string(&local).unwrap().contains(second_secret), "The latest full local trace must remain available");
    let parsed = crash_frames("stack backtrace:\n   0: app::ui::paint\n             at C:\\src\\ui.rs:91:7\n", None);
    assert_eq!(parsed[0].class_name, "app::ui");
    assert_eq!(parsed[0].method_name, "paint");
    assert_eq!(parsed[0].file_name.as_deref(), Some("C:\\src\\ui.rs"));
    assert_eq!(parsed[0].line_number, 91);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = Arc::new(Server::bind("127.0.0.1:0".parse().unwrap(), None, None).unwrap());
    let address = server.addr().unwrap();
    let srv = server.clone();
    let task = tokio::spawn(async move {
        if let Some(pending) = srv.accept().await {
            let Ok(conn) = pending.finish().await else { return; };
            if let Ok((StreamKind::Control, mut stream)) = conn.accept().await {
                let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    daemon_version: "fixture".into(),
                    lineage: Some("fixture".into()),
                    default_cwd: None,
                }))).await;
                while let Ok(Some(frame)) = stream.recv_json::<ControlClient>().await {
                    if let ControlClient::CrashReport(report) = frame {
                        let _ = tx.send(*report);
                        let _ = stream.send_json(&ControlServer::CrashAck { ok: true, error: None }).await;
                        break;
                    }
                }
            }
        }
    });
    let cache = crate::replica::Cache::open(&root.path().join("cache.sqlite3")).unwrap();
    let settings = crate::store::Settings { server_url: format!("http://{address}") };
    let net = crate::net::Network::start_cached(settings, Arc::new(|| {}), cache, root.path().to_path_buf(), None);
    let uploaded = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    assert_eq!(uploaded.report_id, report.report_id);
    assert!(!serde_json::to_string(&uploaded).unwrap().contains(first_secret));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while pending.exists() { tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
    }).await.unwrap();
    assert!(local.exists(), "Uploading telemetry must not erase the private local trace");
    drop(net);
    task.abort();
    server.shutdown().await;

    let hook_root = tempfile::tempdir().unwrap();
    install(hook_root.path().to_owned());
    let hook_secret = "uncaught private diagnostics probe";
    assert!(std::panic::catch_unwind(|| panic!("{hook_secret}")).is_err());
    assert!(std::fs::read_to_string(hook_root.path().join(LOCAL_TRACE)).unwrap().contains(hook_secret));
    assert!(!std::fs::read_to_string(hook_root.path().join(PENDING_REPORT)).unwrap().contains(hook_secret));
}
