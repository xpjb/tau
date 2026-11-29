use super::*;
use std::sync::Arc;

fn catalog(revision: u64, slug: &str) -> tau_net::ModelCatalog {
    tau_net::ModelCatalog {
        revision,
        models: vec![ModelSuggestion { value: slug.into(), description: Some("Suggestion".into()) }],
    }
}

fn chat_model(c: &Controller, id: &str) -> Option<SessionModel> {
    c.account.sessions.iter().find(|s| s.id == id).and_then(|s| s.model.clone())
}

#[test]
fn model_choice_and_remembered_default_commit_together_or_neither_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    c.new_chat().unwrap();
    let id = c.account.selected.clone().unwrap();
    c.choose_model(&id, "fixture/first").unwrap();
    c.draft("Keep draft".into()).unwrap();
    let db = rusqlite::Connection::open(root.path().join("client.sqlite3")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_choice BEFORE INSERT ON local WHEN NEW.key='account' BEGIN SELECT RAISE(ABORT,'full');END").unwrap();
    assert!(c.choose_model(&id, "fixture/second").is_err());
    let first: SessionModel = "fixture/first".parse().unwrap();
    assert_eq!(chat_model(&c, &id), Some(first.clone()));
    assert_eq!(c.account.last_model.as_ref(), Some(&first));
    assert_eq!(c.store.get::<Account>(&c.identity, "account").unwrap().last_model, Some(first));
    assert_eq!(c.selected().unwrap().local.draft, "Keep draft");
    assert!(c.selected().unwrap().local.pending.is_empty());
    assert!(c.requests.is_empty(), "No selection RPC even when local persistence fails");
}

#[test]
fn model_catalog_is_revision_ordered_and_never_overwrites_draft_model() {
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    c.bind_source("source-a".into()).unwrap();
    c.message(ServerMessage::ModelCatalog { catalog: catalog(20, "fixture/new") }).unwrap();
    c.message(ServerMessage::ModelCatalog { catalog: catalog(3, "fixture/late") }).unwrap();
    assert_eq!(c.model_catalog.models[0].value, "fixture/new");
    c.new_chat().unwrap();
    let id = c.account.selected.clone().unwrap();
    c.choose_model(&id, "fixture/manual-missing-from-catalog").unwrap();
    c.message(ServerMessage::ModelCatalog { catalog: catalog(21, "fixture/refreshed") }).unwrap();
    assert_eq!(chat_model(&c, &id), Some("fixture/manual-missing-from-catalog".parse().unwrap()));
    c.bind_source("source-b".into()).unwrap();
    assert!(c.model_catalog.models.is_empty());
    assert_eq!(chat_model(&c, &id), Some("fixture/manual-missing-from-catalog".parse().unwrap()), "Authored choices survive source switch");
}

#[test]
fn attachment_draft_carries_exact_chosen_model_on_create() {
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    c.new_chat().unwrap();
    let id = c.account.selected.clone().unwrap();
    c.choose_model(&id, "fixture/exact").unwrap();
    let file = root.path().join("input.txt"); std::fs::write(&file, "attachment").unwrap();
    c.attach(&file, None).unwrap(); c.draft("With file".into()).unwrap(); c.send_prompt().unwrap();
    let pending = &c.selected().unwrap().local.pending[0];
    assert_eq!(pending.status, Delivery::WaitingForChat);
    assert!(matches!(&pending.request.command, ClientCommand::Prompt { create: Some(create), session_id, .. }
        if create.model.model_id == "exact" && session_id == &id));
    assert!(pending.files[0].path.exists());
}
