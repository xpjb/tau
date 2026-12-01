use std::net::SocketAddr;
use tau_net::{
    ClientCommand, ClientRequest, PROTOCOL_VERSION, ServerMessage,
    quic::{Client, Server},
    sync::{ControlClient, ControlServer, StreamKind, SyncReply, SyncRequest},
};

#[tokio::test]
async fn quic_control_independent_streams_and_fingerprint_pinning() {
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("daemon.der");
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), None, Some(&cert)).unwrap();
    let addr: SocketAddr = server.addr().unwrap();
    let fp = server.cert_fingerprint().to_owned();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();

    let server_task = tokio::spawn(async move {
        loop {
            let pending = tokio::select! {
                _ = &mut done_rx => break,
                c = server.accept() => match c { Some(c) => c, None => break },
            };
            tokio::spawn(async move {
                let Ok(conn) = pending.finish().await else { return };
                loop {
                    let Ok((kind, mut stream)) = conn.accept().await else { break };
                    match kind {
                        StreamKind::Control => {
                            let Some(ControlClient::Request(req)) = stream.recv_json().await.unwrap() else { panic!() };
                            assert_eq!(req.id, "r1");
                            stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                daemon_version: "test".into(),
                                lineage: Some("lin-1".into()),
                                default_cwd: None,
                            }))).await.unwrap();
                        }
                        StreamKind::Sync => {
                            let Some(SyncRequest::Chat { session_id, since_seq, .. }) = stream.recv_json().await.unwrap() else { panic!() };
                            assert_eq!((session_id.as_str(), since_seq), ("s1", 42));
                            stream.send_json(&SyncReply::Error { message: "empty".into() }).await.unwrap();
                            stream.finish().unwrap();
                        }
                        other => panic!("unexpected stream {other:?}"),
                    }
                }
            });
        }
        server.shutdown().await;
    });

    let client = Client::bind_pinned(Some(fp)).unwrap();
    let conn = client.connect(addr).await.unwrap();
    let mut ctrl = conn.open(StreamKind::Control).await.unwrap();
    let mut sync = conn.open(StreamKind::Sync).await.unwrap();

    ctrl.send_json(&ControlClient::Request(ClientRequest {
        id: "r1".into(),
        command: ClientCommand::ListSessions,
    })).await.unwrap();
    sync.send_json(&SyncRequest::Chat { session_id: "s1".into(), since_seq: 42, limit: 50 }).await.unwrap();
    sync.finish().unwrap();

    let Some(ControlServer::Message(msg)) = ctrl.recv_json().await.unwrap() else { panic!() };
    assert!(matches!(*msg, ServerMessage::Hello { protocol_version: PROTOCOL_VERSION, .. }));
    let Some(SyncReply::Error { message }) = sync.recv_json().await.unwrap() else { panic!() };
    assert_eq!(message, "empty");

    // Wrong fingerprint must be rejected.
    let bad = Client::bind_pinned(Some("0".repeat(64))).unwrap();
    assert!(bad.connect(addr).await.is_err());

    let _ = done_tx.send(());
    client.shutdown().await;
    server_task.await.unwrap();
}
