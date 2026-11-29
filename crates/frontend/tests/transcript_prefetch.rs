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
    // Inspect the durable replica read-only. Reopening a production Cache per
    // poll also initializes/updates its schema and touches recency, turning the
    // observer into a competing writer and perturbing the workload under test.
    let path=c.store.root.join("blocks").join(format!("{}.sqlite3",tau_frontend::store::hash(&c.identity)));
    let db=rusqlite::Connection::open_with_flags(path,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    tau_block_store::children(&db,chat,None).unwrap().iter().any(|h|
        tau_block_store::cached_content(&db,chat,&h.id).unwrap()==text.as_bytes())
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn recent_and_live_background_chats_sync_without_materializing_views_and_survive_restart() {
    use axum::{Router,Json,extract::State,response::IntoResponse,routing::post};
    use serde_json::{Value,json};
    use futures_util::StreamExt;
    struct Model {calls:AtomicUsize,gate:tokio::sync::Notify}
    async fn reply(State(model):State<Arc<Model>>,Json(_):Json<Value>)->impl IntoResponse {
        let n=model.calls.fetch_add(1,Ordering::SeqCst);assert!(n<11,"No implicit extra provider calls");
        let text=if n<6 {format!("saved-{n}")} else {format!("live-{}",n-6)};
        let first=format!("data: {}\n\n",json!({"choices":[{"index":0,"delta":{"content":text}}]}));
        let stream=futures_util::stream::once(async {Ok::<_,std::io::Error>(first)})
            .chain(futures_util::stream::once(async move {
                if n>=6 {model.gate.notified().await;}
                Ok(format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":if n>=6 {" done"} else {""}}}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"total_tokens":10}})))
            }));
        ([ ("content-type","text/event-stream") ],axum::body::Body::from_stream(stream))
    }
    let server=tempfile::tempdir().unwrap();let writer_root=tempfile::tempdir().unwrap();let reader_root=tempfile::tempdir().unwrap();
    let model=Arc::new(Model {calls:AtomicUsize::new(0),gate:tokio::sync::Notify::new()});
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let endpoint=listener.local_addr().unwrap();
    let app=Router::new().route("/{*path}",post(reply)).with_state(model.clone());
    let provider=tokio::spawn(async move {axum::serve(listener,app).await.unwrap()});
    let mut settings=tau_net::settings::Settings::default();
    settings.daemon.generate_titles=false;settings.daemon.idle_timeout_seconds=0;settings.agent.load_agents_files=false;
    let p=settings.providers.get_mut("openai-codex").unwrap();p.api=tau_net::settings::Api::ChatCompletions;
    p.base_url=format!("http://{endpoint}");p.web_search=false;
    std::fs::write(server.path().join("settings.json"),serde_json::to_vec(&settings).unwrap()).unwrap();
    std::fs::write(server.path().join("auth.json"),r#"{"openai-codex":{"type":"api_key","key":"unpaid-local-fixture"}}"#).unwrap();
    {use std::os::unix::fs::PermissionsExt;std::fs::set_permissions(server.path().join("auth.json"),std::fs::Permissions::from_mode(0o600)).unwrap();}
    let address=std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let daemon=tokio::spawn(taud::run(taud::Config {
        bind:address,transfer_bind:"127.0.0.1:0".parse().unwrap(),transfer_bind_v6:None,settings_path:server.path().join("settings.json"), codex_auth_source:None,antigravity_bin:None,antigravity_home:None,antigravity_host_tools:false,cwd:server.path().into(),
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
