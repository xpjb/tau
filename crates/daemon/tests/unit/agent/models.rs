use super::*;
use tau_net::{ChatCreation, SessionModel};

#[tokio::test]
async fn pipelined_first_prompt_creates_with_chosen_model_and_cannot_recreate_a_deleted_chat() {
    let mut model = ModelServer::start(vec![completion("right model", vec![])]).await;
    let (_root, manager, url, server) = fixture(&model, Api::ChatCompletions).await;
    let mut client = Client::connect(&url).await;
    let id = uuid::Uuid::new_v4().to_string();
    let chosen: SessionModel = "openai-codex/manual-exact-id".parse().unwrap();
    let creation = ChatCreation { project_id: "general".into(), model: chosen.clone(), title: None, cwd: None };
    // No standalone create or /model call at all: the first send carries ChatCreation with model.
    let send = json!({"id":"first","type":"prompt","sessionId":id,"text":"start now","create":creation});
    let response = client.request(send.clone()).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(model.request().await["model"], "manual-exact-id");
    let original_model = manager.inner.state.get(&id).await.unwrap().unwrap().model;
    assert_eq!(original_model, chosen);
    let (left, right) = tokio::join!(manager.create_session_operation(&id, &creation), manager.create_session_operation(&id, &creation));
    assert_eq!(left.unwrap(), id); assert_eq!(right.unwrap(), id);
    assert_eq!(manager.inner.state.get(&id).await.unwrap().unwrap().model, original_model, "Delayed creation never resets the chosen model");
    assert_eq!(client.request(send.clone()).await["ok"], true, "Lost prompt response uses its original receipt");
    assert!(model.requests.try_recv().is_err(), "One provider call despite duplicate delivery");
    let mut other_topic = creation.clone(); other_topic.project_id = "not-the-original".into();
    assert!(manager.create_session_operation(&id, &other_topic).await.is_err());
    let mut other_model = creation.clone(); other_model.model = "openai-codex/other".parse().unwrap();
    assert!(manager.create_session_operation(&id, &other_model).await.is_err());
    manager.delete_session(&id).await.unwrap();
    assert_eq!(client.request(send).await["ok"], false);
    assert!(manager.inner.state.get(&id).await.unwrap().is_none(), "A queued retry cannot recreate deleted chats");
    assert!(model.requests.try_recv().is_err());
    manager.shutdown().await; server.abort();
}

#[tokio::test]
async fn interrupted_creation_stays_uncertain_and_never_creates_or_executes_on_retry() {
    let mut model = ModelServer::start(vec![]).await;
    let (_root, manager, url, server) = fixture(&model, Api::ChatCompletions).await;
    let id = uuid::Uuid::new_v4().to_string();
    let chosen: SessionModel = "openai-codex/manual-exact-id".parse().unwrap();
    let creation = ChatCreation { project_id: "general".into(), model: chosen.clone(), title: None, cwd: None };
    let request = tau_net::ClientRequest { id: id.clone(), command: tau_net::ClientCommand::CreateSession {
        project_id: creation.project_id.clone(), model: chosen, title: None, cwd: None,
    }};
    assert!(manager.inner.state.reserve_operation(&request).await.unwrap().is_none());
    manager.inner.state.recover_operations().await.unwrap();
    let mut client = Client::connect(&url).await;
    let response = client.request(serde_json::to_value(request).unwrap()).await;
    assert_eq!(response["uncertain"], true);
    let response = client.request(json!({"id":"first","type":"prompt","sessionId":id,"text":"never replay","create":creation})).await;
    assert_eq!(response["uncertain"], true);
    assert_eq!(response["ok"], false);
    assert!(manager.inner.state.get(&id).await.unwrap().is_none());
    assert!(model.requests.try_recv().is_err());
    manager.shutdown().await; server.abort();
}

#[tokio::test]
async fn creation_sets_custom_title_and_working_directory_and_rejects_invalid_cwd() {
    let mut model = ModelServer::start(vec![completion("named reply", vec![])]).await;
    let (root, manager, url, server) = fixture(&model, Api::ChatCompletions).await;
    let sub = root.path().join("project-sub");
    std::fs::create_dir(&sub).unwrap();
    let canonical_sub = std::fs::canonicalize(&sub).unwrap();

    let mut client = Client::connect(&url).await;
    let id = uuid::Uuid::new_v4().to_string();
    let chosen: SessionModel = "openai-codex/manual-exact-id".parse().unwrap();
    let creation = ChatCreation {
        project_id: "general".into(),
        model: chosen.clone(),
        title: Some("  Release Checklist  ".into()),
        cwd: Some("project-sub".into()),
    };
    let send = json!({"id":"first","type":"prompt","sessionId":id,"text":"hello","create":creation});
    let response = client.request(send).await;
    assert_eq!(response["ok"], true, "{response}");
    let _ = model.request().await;

    let stored = manager.inner.state.get(&id).await.unwrap().unwrap();
    assert_eq!(stored.title, "Release Checklist");
    assert_eq!(stored.cwd.as_deref(), canonical_sub.to_str());
    assert_eq!(manager.session_cwd(&id).await, canonical_sub);
    // Auto-titling must leave custom titles untouched.
    manager.title_after_prompt(&id, "different prompt").await;
    assert_eq!(manager.inner.state.get(&id).await.unwrap().unwrap().title, "Release Checklist");

    // Missing working directory is rejected cleanly.
    let bad_id = uuid::Uuid::new_v4().to_string();
    let bad = ChatCreation {
        project_id: "general".into(),
        model: chosen,
        title: None,
        cwd: Some("does-not-exist".into()),
    };
    assert!(manager.create_session_operation(&bad_id, &bad).await.is_err());

    manager.shutdown().await; server.abort();
}
