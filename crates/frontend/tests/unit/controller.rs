use super::*;
use std::sync::Arc;
use crate::net::Event as NetworkEvent;
#[tokio::test]
async fn connection_status_does_not_popup_but_real_content_and_storage_failures_still_do() {
let root=tempfile::tempdir().unwrap();
let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
c.report_error(net::ConnectionUnavailable.into());
assert!(c.notice.is_none());assert!(c.transport_error.is_some());
c.not_sent("background-read","Connection changed",true).unwrap();assert!(c.notice.is_none());
let timeout=tokio::time::timeout(std::time::Duration::ZERO,std::future::pending::<()>()).await.unwrap_err();
c.report_sync_error(anyhow::Error::from(timeout).context("Content sync"),None);
assert!(c.notice.is_none());assert!(c.diagnostics().contains("Content sync"));
let error=c.download("unavailable-chat","unavailable-file",1024).unwrap_err();
c.report_error(error);assert!(c.notice.is_none());assert!(c.transport_error.as_deref().unwrap().contains("not authorized"));
c.report_sync_error(anyhow::anyhow!("Unknown block").context("Content sync"),None);
assert_eq!(c.notice.as_deref(),Some("Content sync: Unknown block"));
c.notice=None;c.report_error(anyhow::anyhow!("Local database is full"));
assert_eq!(c.notice.as_deref(),Some("Local database is full"));
c.notice=None;c.report_sync_error(anyhow::anyhow!("Block content integrity check failed"),None);
assert_eq!(c.notice.as_deref(),Some("Block content integrity check failed"));
c.notice=None;c.report_sync_error(anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)).context("Write replica"),None);
assert!(c.notice.as_deref().unwrap().starts_with("Write replica:"),"A storage IO error is not connection loss");
// A decoder's InvalidData IO error must remain a content failure. The native
// transport tests exercise actual malformed compressed frames at that boundary.
c.notice=None;c.report_sync_error(anyhow::Error::from(std::io::Error::new(std::io::ErrorKind::InvalidData,"invalid decoder payload")).context("Content sync"),None);
assert_eq!(c.notice.as_deref(),Some("Content sync: invalid decoder payload"),"A decoder IO error must not be mistaken for a network error");
assert_eq!(c.sync_error.as_deref(),Some("Content sync: invalid decoder payload"));
}

#[test]
fn replica_clear_and_global_resync_restart_a_stuck_catalogue() {
let root=tempfile::tempdir().unwrap();
let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
let _mailbox=c.test_mailbox(Arc::new(||{}));c.epoch=Some(1);c.connection="Connected".into();
let stuck=c.request(ClientCommand::ListSessions).unwrap();
c.clear_replica().unwrap();
let cleared=c.catalog.as_ref().unwrap().id.clone();assert_ne!(cleared,stuck,"Clear must abandon the request that failed before its descriptor arrived");
let new_chat=SessionSummary {id:"new-conversation".into(),project_id:GENERAL_PROJECT_ID.into(),title:"Visible after recovery".into(),status:SessionStatus::Idle,detail:None,context_usage:None,model:None,thinking_level:None,cwd:None,parent_id:None,created_at_ms:1,updated_at_ms:2,head_seq:0};
c.message(ServerMessage::SessionPage {catalog_id:cleared.clone(),revision:1,after:None,next:None,sessions:vec![new_chat],states:Default::default()}).unwrap();
c.message(ServerMessage::ProjectPage {catalog_id:cleared,revision:1,after:None,next:None,projects:vec![Project::general()]}).unwrap();
assert!(c.account.sessions.iter().any(|session|session.id=="new-conversation"));assert!(c.sync_error.is_none());
let complete=c.catalog.as_ref().unwrap().id.clone();
c.message(ServerMessage::ResyncRequired {session_id:None}).unwrap();
assert_ne!(c.catalog.as_ref().unwrap().id,complete,"A global resync must not coalesce into a completed catalogue walk");
}

#[test]
fn unsent_messages_back_off_and_keep_the_original_id_through_failure_and_retry() {
let root = tempfile::tempdir().unwrap();
let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
c.select("chat").unwrap(); c.draft("keep this intent".into()).unwrap(); c.send_prompt().unwrap();
let id = c.selected().unwrap().local.pending[0].request.id.clone();
c.chats.get_mut("chat").unwrap().local.pending[0].status = Delivery::Sending;
c.not_sent(&id, "writer full", true).unwrap();
assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::WaitingForConnection);
assert!(c.notice.is_none(), "routine retry lives on the saved message, not in a scary banner");
c.epoch = Some(1);
c.send_waiting("chat").unwrap(); // Backoff prevents touching the absent network.
assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::WaitingForConnection);
c.retry_after = None;
let db = rusqlite::Connection::open(root.path().join("client.sqlite3")).unwrap();
db.execute_batch("CREATE TRIGGER fail_send BEFORE INSERT ON local WHEN NEW.key='chat:chat' BEGIN SELECT RAISE(ABORT,'disk full');END").unwrap();
assert!(c.send_waiting("chat").is_err());
assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::WaitingForConnection, "a failed commit cannot wedge the message in Sending");
db.execute_batch("DROP TRIGGER fail_send").unwrap();
c.chats.get_mut("chat").unwrap().local.pending[0].status = Delivery::Preparing;
c.network_event(NetworkEvent::Prepared {epoch:1,id:id.clone(),result:Err("attachment changed".into()),retryable:false}).unwrap();
assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::Rejected);
c.epoch = None;
c.retry_pending(&id).unwrap();
drop(c);
let c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
let pending = &c.selected().unwrap().local.pending[0];
assert_eq!(pending.request.id, id);
assert_eq!(pending.text, "keep this intent");
assert_eq!(pending.status, Delivery::WaitingForConnection);
}

#[test]
fn lineage_fence_rolls_back_atomically_and_missing_source_work_stays_reachable() {
use crate::store::{LocalChat,Pending};
let root=tempfile::tempdir().unwrap();let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();c.select("missing").unwrap();
c.store.bind_source(&c.identity,"before").unwrap();c.account=c.store.get(&c.identity,"account").unwrap();
let local=LocalChat {draft:"keep me".into(),pending:vec![Pending {request:ClientRequest {id:"original".into(),command:ClientCommand::Prompt {session_id:"missing".into(),text:"possibly paid".into(), create: None }},text:"possibly paid".into(),files:vec![],status:Delivery::WaitingForConnection,started_at_ms:None,detail:None}],..Default::default()};
c.store.save_chat(&c.identity,"missing",&local).unwrap();
let db=rusqlite::Connection::open(root.path().join("client.sqlite3")).unwrap();db.execute_batch("CREATE TRIGGER fail_fence BEFORE UPDATE ON local WHEN NEW.key='account' BEGIN SELECT RAISE(ABORT,'fence full');END").unwrap();
c.epoch=Some(99);
assert!(c.network_event(NetworkEvent::Ready {epoch:1,lineage:"after".into(),default_cwd:None,at:std::time::Instant::now()}).is_err());
assert!(c.epoch.is_none(),"Source persistence must revoke the previous epoch before any fallible write");
assert_eq!(c.store.load_chat(&c.identity,"missing").unwrap().pending[0].status,Delivery::WaitingForConnection);
assert_eq!(c.store.get::<crate::store::Account>(&c.identity,"account").unwrap().source_lineage.as_deref(),Some("before"));
db.execute_batch("DROP TRIGGER fail_fence").unwrap();c.bind_source("after".into()).unwrap();
assert_eq!(c.selected().unwrap().local.pending[0].status,Delivery::Unconfirmed);
c.network_event(NetworkEvent::NotSent("original".into(), "late old-connection callback".into())).unwrap();
c.message(ServerMessage::Receipts {session_id:"missing".into(),reports:vec![OperationReceipt {
    id:"original".into(),accepted:false,complete:false,error:None,notice:None,
}]}).unwrap();
assert_eq!(c.selected().unwrap().local.pending[0].status,Delivery::Unconfirmed, "late events cannot clear the source fence");
c.install_sessions(vec![]).unwrap();assert!(c.account.missing_chats.contains("missing"));assert_eq!(c.account.selected.as_deref(),Some("missing"));assert_eq!(c.selected().unwrap().local.draft,"keep me");
assert!(c.send_prompt().is_err());c.copy_missing_draft("missing").unwrap();assert_eq!(c.selected().unwrap().local.draft,"keep me");assert!(c.selected().unwrap().local.pending.is_empty());assert_eq!(c.chats["missing"].local.pending[0].request.id,"original");
}


#[test]
fn delayed_catalogue_pages_do_not_overwrite_newer_status_even_before_membership_arrives() {
let root=tempfile::tempdir().unwrap();let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
c.catalog=Some(Catalog {id:"walk".into(),..Default::default()});
c.message(ServerMessage::SessionState {session_id:"a".into(),revision:10,restore_review:None,status:SessionStatus::Running,detail:Some("new".into()),context_usage:None}).unwrap();
let a=Controller::draft_summary("a",GENERAL_PROJECT_ID,None,None,0);
// The first page is staged before its continuation can be sent offline.
assert!(c.message(ServerMessage::SessionPage {catalog_id:"walk".into(),revision:3,after:None,next:Some("a".into()),sessions:vec![a],states:std::collections::BTreeMap::from([("a".into(),9)])}).is_err());
c.message(ServerMessage::SessionState {session_id:"a".into(),revision:11,restore_review:None,status:SessionStatus::Idle,detail:Some("latest".into()),context_usage:None}).unwrap();
c.message(ServerMessage::SessionPage {catalog_id:"walk".into(),revision:3,after:Some("a".into()),next:None,sessions:vec![Controller::draft_summary("b",GENERAL_PROJECT_ID,None,None,0)],states:Default::default()}).unwrap();
assert_eq!(c.account.sessions[0].status,SessionStatus::Idle);assert_eq!(c.account.sessions[0].detail.as_deref(),Some("latest"));
c.message(ServerMessage::SessionState {session_id:"a".into(),revision:8,restore_review:None,status:SessionStatus::Running,detail:None,context_usage:None}).unwrap();
c.message(ServerMessage::SessionPage {catalog_id:"old-walk".into(),revision:1,after:None,next:None,sessions:vec![],states:Default::default()}).unwrap();
assert_eq!(c.account.sessions.len(),2);assert_eq!(c.account.sessions[0].status,SessionStatus::Idle);
}

#[test]
fn all_ongoing_and_recent_chats_sync_without_a_count_cap() {
let root=tempfile::tempdir().unwrap();
let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
let sessions=(0..20).map(|n| {
    let mut s=Controller::draft_summary(&format!("chat-{n}"),GENERAL_PROJECT_ID,None,None,n);
    s.status=SessionStatus::Idle;s.updated_at_ms=n;s
}).collect();
c.install_sessions(sessions).unwrap();
for n in 0..13 {c.select(&format!("chat-{n}")).unwrap();}
assert_eq!(c.account.recent_chats.len(),13,"recent is time-based, not eight chats");
assert_eq!(c.sync_scopes().len(),13);
let read=c.account.read_at.clone();
c.plan_dirty = false;
for n in 14..20 {
    c.message(ServerMessage::SessionState {session_id:format!("chat-{n}"),revision:1,restore_review:None,
        status:SessionStatus::Running,context_usage:None,detail:None}).unwrap();
}
assert!(c.plan_dirty);assert_eq!(c.sync_scopes().len(),19,"all ongoing chats participate, including never-opened old chats");
assert_eq!(c.sync_scopes()[0],"chat-12");assert!(!c.sync_scopes().contains(&"chat-13".into()),"don't subscribe to cold archives");
c.message(ServerMessage::SessionState {session_id:"chat-14".into(),revision:2,restore_review:None,
    status:SessionStatus::Idle,context_usage:None,detail:None}).unwrap();
assert!(c.sync_scopes().contains(&"chat-14".into()),"a final body must catch up after the run settles");
c.account.prefetch_at.insert("chat-14".into(),crate::clock::now_ms().unwrap()-2*crate::store::RECENT_CHAT_MS);
assert!(!c.sync_scopes().contains(&"chat-14".into()));
c.account.sessions.iter_mut().find(|s|s.id=="chat-13").unwrap().updated_at_ms=crate::clock::now_ms().unwrap();
assert!(c.sync_scopes().contains(&"chat-13".into()),"recent cross-device activity is eligible too");
c.account.missing_chats.insert("chat-8".into());
c.account.draft_chat = Some("chat-7".into());
assert_eq!(c.sync_scopes().len(),17);assert_eq!(c.account.read_at,read);
c.store.put(&c.identity,"account",&c.account).unwrap();drop(c);
let c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
assert_eq!(c.sync_scopes().len(),17);assert_eq!(c.account.read_at,read);
let mut legacy:Account=serde_json::from_str(r#"{"recent_chats":["old-client-chat"]}"#).unwrap();
legacy.age_recent_chats(100);assert_eq!(legacy.prefetch_at["old-client-chat"],100);
legacy.age_recent_chats(100+crate::store::RECENT_CHAT_MS+1);assert!(legacy.recent_chats.is_empty());
}

#[test]
fn list_resyncs_coalesce_without_starving_an_in_progress_traversal() {
let root=tempfile::tempdir().unwrap();let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
let _mailbox=c.test_mailbox(Arc::new(||{}));c.epoch=Some(1);
let walk=c.request(ClientCommand::ListSessions).unwrap();
let sessions=(0..205).map(|n|{let mut session=Controller::draft_summary(&format!("session-{n:03}"),GENERAL_PROJECT_ID,None,None,n);session.updated_at_ms=n;session}).collect::<Vec<_>>();
let mut after=None;
for chunk in sessions.chunks(64) {
    let next=(chunk.len()==64).then(||chunk.last().unwrap().id.clone());
    c.message(ServerMessage::SessionPage {catalog_id:walk.clone(),revision:762,after:after.clone(),next:next.clone(),sessions:chunk.to_vec(),states:Default::default()}).unwrap();
    c.message(ServerMessage::ResyncRequired {session_id:None}).unwrap();
    assert_eq!(c.catalog.as_ref().unwrap().id,walk,"Ordinary invalidation must finish the current atomic walk");
    after=next;
}
assert_eq!(c.account.sessions.len(),205);assert!(c.account.sessions.iter().any(|session|session.id=="session-204"));
c.message(ServerMessage::ProjectPage {catalog_id:walk.clone(),revision:762,after:None,next:None,projects:vec![Project::general()]}).unwrap();
assert_ne!(c.catalog.as_ref().unwrap().id,walk,"One queued refresh starts after the complete catalogue is installed");
assert_eq!(c.account.sessions.len(),205);
}

#[cfg(not(target_os = "android"))]
#[test]
fn offline_preview_copies_through_the_verified_replica_without_a_feed_fallback() {
    let root=tempfile::tempdir().unwrap();
    let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
    crate::demo::populate(&mut c).unwrap();
    assert!(c.network.is_none());
    c.copy_details("demo",vec!["event-1".into(),"event-2".into()]).unwrap();
    let copied=c.copied.take().unwrap();
    assert!(copied.contains("Thinking\nReview the existing client"));
    assert!(copied.contains("Input\ncargo nextest run --workspace"));
    assert!(c.copy.is_none());assert_eq!(c.notice.as_deref(),Some("Details copied"));
}

#[test]
fn prompt_response_does_not_unsync_or_drop_live_assistant_events() {
    use tau_net::{Event, EventKind, EventPhase, EventRole, Origin, QueueState, sync::ChatSync};
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    let _mailbox = c.test_mailbox(Arc::new(|| {}));
    c.epoch = Some(1);
    c.select("chat").unwrap();
    let mk = |id: &str, order: u64, role: EventRole, phase: EventPhase, text: &str, req: Option<String>| Event {
        id: id.into(), entry_id: id.into(), order, timestamp: None, timestamp_ms: Some(1),
        role, kind: EventKind::Text, phase, text: text.into(), body_bytes: None,
        tool_name: None, tool_call_id: None, tool_state: None, is_error: false,
        stop_reason: None, error_message: None, attachment: None,
        origin: Origin { request_id: req, ..Default::default() },
    };
    c.remote.apply_sync(ChatSync {
        session_id: "chat".into(), lineage: "lin".into(), head_seq: 1, full: true,
        events: vec![mk("u0", 0, EventRole::User, EventPhase::Saved, "hi", None)],
        queue: QueueState::native(), before_order: None,
    }).unwrap();
    c.remote.apply_live("chat", 1, vec![mk("a0", 1, EventRole::Assistant, EventPhase::Live, "streaming", None)], vec![]);
    c.poll();
    assert_eq!(c.selected().unwrap().feed.events.len(), 2);

    c.draft("next".into()).unwrap();
    c.send_prompt().unwrap();
    let req_id = c.selected().unwrap().local.pending[0].request.id.clone();

    // Response arrives before ChatDelta: must NOT wipe synced state or live assistant reply.
    c.message(ServerMessage::Response {
        request_id: req_id.clone(), ok: true, session_id: Some("chat".into()),
        draft: None, disposition: None, outcome: None, uncertain: false, notice: None, error: None,
    }).unwrap();
    assert!(c.remote.is_synced("chat"));
    let snap = c.remote.snapshot("chat").unwrap().unwrap();
    assert_eq!(snap.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["u0", "a0"]);
    assert_eq!(c.selected().unwrap().local.pending.len(), 1);
    assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::Accepted);

    // Subsequent ChatDelta commits the prompt and clears local.pending cleanly.
    c.remote.apply_delta(
        "chat", 1, 2,
        vec![mk("u1", 2, EventRole::User, EventPhase::Saved, "next", Some(req_id))],
        vec![], QueueState::native(),
    ).unwrap();
    c.poll();
    assert!(c.selected().unwrap().local.pending.is_empty());
    assert!(c.selected().unwrap().feed.events.values().any(|e| e.id == "u1"));
}

#[test]
fn download_rate_uses_sliding_window_instead_of_bursty_100ms_spikes() {
    use std::time::{Duration, Instant};
    let path = PathBuf::from("/tmp/file.bin");
    let start = Instant::now();
    let status = |transferred: u64, done: bool| TransferStatus {
        transferred, total: 10_000_000, network_bytes: transferred, done, failure: None,
    };
    let mut dl = Download::new(status(0, false), path.clone());
    dl.samples.clear();
    dl.samples.push_back((start, 0));

    // Alternating 16 KB and 350 KB bursts every 100 ms (average 1.83 MB/s).
    let mut total = 0u64;
    let mut rates = Vec::new();
    for step in 1..=25u64 {
        total += if step % 2 == 1 { 16_000 } else { 350_000 };
        dl.update(status(total, false), path.clone(), start + Duration::from_millis(step * 100));
        if step >= 15 {
            rates.push(dl.bytes_per_second.unwrap());
        }
    }
    let min = *rates.iter().min().unwrap();
    let max = *rates.iter().max().unwrap();
    assert!(min > 1_500_000 && max < 2_200_000, "expected steady ~1.83 MB/s window, got min={min} max={max}");

    // Stalling for >2 s drops the rate cleanly to None.
    dl.update(status(total, false), path.clone(), start + Duration::from_millis(4_600));
    assert_eq!(dl.bytes_per_second, None);
}

#[test]
fn retrying_rejected_draft_prompt_refreshes_creation_from_current_draft() {
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    c.new_chat().unwrap();
    let draft_id = c.account.draft_chat.clone().unwrap();
    c.choose_model(&draft_id, "openai-codex/gpt-5").unwrap();
    c.set_draft_cwd(&draft_id, "/tmp/bad-cwd").unwrap();
    c.draft("first try".into()).unwrap();
    c.send_prompt().unwrap();
    let req_id = c.selected().unwrap().local.pending[0].request.id.clone();

    c.message(ServerMessage::Response {
        request_id: req_id.clone(),
        ok: false,
        session_id: None,
        draft: None,
        disposition: None,
        uncertain: false,
        outcome: None,
        notice: None,
        error: Some("Working directory /tmp/bad-cwd is unavailable".into()),
    }).unwrap();
    assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::Rejected);
    assert!(c.quick_start(&draft_id));

    c.set_draft_cwd(&draft_id, "/tmp/fixed-cwd").unwrap();
    c.set_draft_title(&draft_id, "Fixed Draft").unwrap();
    c.retry_pending(&req_id).unwrap();

    let pending = &c.selected().unwrap().local.pending[0];
    assert_eq!(pending.status, Delivery::WaitingForConnection);
    match &pending.request.command {
        ClientCommand::Prompt { create: Some(create), .. } => {
            assert_eq!(create.cwd.as_deref(), Some("/tmp/fixed-cwd"));
            assert_eq!(create.title.as_deref(), Some("Fixed Draft"));
        }
        other => panic!("expected refreshed draft prompt, got {other:?}"),
    }
}

#[test]
fn abort_control_sends_without_adding_pending_transcript_row() {
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    let _mailbox = c.test_mailbox(Arc::new(|| {}));
    c.epoch = Some(1);
    c.select("chat").unwrap();
    c.control(ClientCommand::Abort { session_id: "chat".into() }).unwrap();
    assert!(c.selected().unwrap().local.pending.is_empty(), "Abort must not flash a pending transcript bubble");
}
