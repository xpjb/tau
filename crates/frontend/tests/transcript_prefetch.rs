#![cfg(unix)]
//! Real controller + control socket + native content against a gated unpaid
//! provider. A reply arriving in another chat must already be on disk on return.
use std::{sync::{Arc,atomic::{AtomicUsize,Ordering}},time::{Duration,Instant}};
use tau_frontend::{controller::Controller,store::{Settings,Store}};

async fn until(c:&mut Controller,predicate:impl Fn(&Controller)->bool) {
    let deadline=Instant::now()+Duration::from_secs(20);
    loop {
        c.poll();if predicate(c) {return;}
        assert!(Instant::now()<deadline,"Timed out: {} {:?}; selected={:?}",c.connection,c.notice,c.account.selected);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
fn has(c:&Controller,chat:&str,text:&str)->bool {
    if c.chats.get(chat).is_some_and(|c|c.feed.events.values().any(|e|e.text==text)) {return true;}
    c.cache().snapshot(chat).ok().flatten().is_some_and(|v|v.events.iter().any(|e|e.text==text))
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn recent_and_live_background_chats_sync_without_materializing_views_and_survive_restart() {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    struct Model {calls:AtomicUsize,gate:tokio::sync::Notify}
    let server=tempfile::tempdir().unwrap();let writer_root=tempfile::tempdir().unwrap();let reader_root=tempfile::tempdir().unwrap();
    let model=Arc::new(Model {calls:AtomicUsize::new(0),gate:tokio::sync::Notify::new()});
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let endpoint=listener.local_addr().unwrap();
    let provider_model=model.clone();
    let provider=tokio::spawn(async move {
        while let Ok((mut socket,_))=listener.accept().await {
            let model=provider_model.clone();
            tokio::spawn(async move {
                let mut req=Vec::new();let mut buf=[0u8;4096];
                while let Ok(n)=socket.read(&mut buf).await {
                    if n==0 {break;}
                    req.extend_from_slice(&buf[..n]);
                    if let Some(pos)=req.windows(4).position(|w|w==b"\r\n\r\n") {
                        let headers=String::from_utf8_lossy(&req[..pos]);
                        let cl:usize=headers.lines().find_map(|l|l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v|v.trim().parse().ok())).unwrap_or(0);
                        if req.len()>=pos+4+cl {break;}
                    }
                }
                if !req.starts_with(b"POST ") {
                    let _=socket.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let n=model.calls.fetch_add(1,Ordering::SeqCst);assert!(n<11,"No implicit extra provider calls");
                let text=if n<6 {format!("saved-{n}")} else {format!("live-{}",n-6)};
                let first=format!("data: {}\n\n",json!({"choices":[{"index":0,"delta":{"content":text}}]}));
                let chunk=|s:&str| format!("{:x}\r\n{s}\r\n",s.len());
                let head=format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{}",chunk(&first));
                if socket.write_all(head.as_bytes()).await.is_err() || socket.flush().await.is_err() {return;}
                if n>=6 {model.gate.notified().await;}
                let second=format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":if n>=6 {" done"} else {""}}}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"total_tokens":10}}));
                let _=socket.write_all(format!("{}0\r\n\r\n",chunk(&second)).as_bytes()).await;
                let _=socket.flush().await;
            });
        }
    });
    let mut settings=tau_net::settings::Settings::default();
    settings.daemon.generate_titles=false;settings.daemon.idle_timeout_seconds=0;settings.agent.load_agents_files=false;
    let p=settings.providers.get_mut("openai-codex").unwrap();p.api=tau_net::settings::Api::ChatCompletions;
    p.base_url=format!("http://{endpoint}");p.web_search=false;
    std::fs::write(server.path().join("settings.json"),serde_json::to_vec(&settings).unwrap()).unwrap();
    std::fs::write(server.path().join("auth.json"),r#"{"openai-codex":{"type":"api_key","key":"unpaid-local-fixture"}}"#).unwrap();
    {use std::os::unix::fs::PermissionsExt;std::fs::set_permissions(server.path().join("auth.json"),std::fs::Permissions::from_mode(0o600)).unwrap();}
    let address=std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let daemon=tokio::spawn(taud::run(taud::Config {
        bind:address,bind_v6:None,settings_path:server.path().join("settings.json"), codex_auth_source:None,antigravity_bin:None,antigravity_home:None,antigravity_host_tools:false,cwd:server.path().into(),
        database_path:server.path().join("tau.sqlite3"),telemetry_path:server.path().join("crash.jsonl"),
        attachment_root:server.path().join("outbox"),upload_root:server.path().join("uploads"),
    }));
    let client_settings=Settings {server_url:format!("http://{address}"),};
    let connect=|root:&std::path::Path| {
        let store=Store::open(root.into()).unwrap();store.put("","settings",&client_settings).unwrap();
        Controller::new(store,Arc::new(||{})).unwrap()
    };
    let mut writer=connect(writer_root.path());until(&mut writer,|c|c.epoch.is_some()).await;
    let mut ids=Vec::new();
    for n in 0..6 {
        writer.new_chat().unwrap();writer.draft(format!("initial-{n}")).unwrap();writer.send_prompt().unwrap();
        until(&mut writer,|c|c.account.draft_chat.is_none() && c.account.selected.as_ref().is_some_and(|id|has(c,id,&format!("saved-{n}")))).await;
        ids.push(writer.account.selected.clone().unwrap());
    }
    let mut reader=connect(reader_root.path());
    until(&mut reader,|c|ids.iter().enumerate().all(|(n,id)|has(c,id,&format!("saved-{n}")))).await;
    assert!(reader.account.selected.is_none());assert!(reader.chats.is_empty(),"background fetching must not allocate UI feeds");
    assert!(reader.account.read_at.is_empty(),"prefetch isn't reading the chats");
    reader.select(&ids[5]).unwrap();assert!(has(&reader,&ids[5],"saved-5"));
    let read=reader.account.read_at.clone();
    for n in 0..5 {
        writer.select(&ids[n]).unwrap();writer.draft(format!("live-{n}")).unwrap();writer.send_prompt().unwrap();
        until(&mut writer,|_|model.calls.load(Ordering::SeqCst)==7+n).await;
    }
    until(&mut reader,|c|ids[..5].iter().enumerate().all(|(n,id)|has(c,id,&format!("live-{n}")))).await;
    assert_eq!(reader.account.read_at,read);assert_eq!(reader.chats.len(),1);
    assert_eq!(reader.account.selected.as_ref(),Some(&ids[5]));
    drop(reader);
    let mut reader=connect(reader_root.path());
    until(&mut reader,|c|c.epoch.is_some() && ids[..5].iter().enumerate().all(|(n,id)|has(c,id,&format!("live-{n}")))).await;
    model.gate.notify_waiters();
    until(&mut reader,|c|ids[..5].iter().enumerate().all(|(n,id)|has(c,id,&format!("live-{n} done")))).await;
    assert_eq!(reader.chats.len(),1);assert_eq!(reader.account.read_at,read);
    assert_eq!(model.calls.load(Ordering::SeqCst),11);
    drop(reader);drop(writer);daemon.abort();let _=daemon.await;provider.abort();let _=provider.await;
    let mut reader=connect(reader_root.path());
    for (n,id) in ids.iter().enumerate() {
        reader.select(id).unwrap();
        assert!(has(&reader,id,&if n<5 {format!("live-{n} done")} else {format!("saved-{n}")}));
    }
    assert_eq!(reader.chats.len(),6);
}
