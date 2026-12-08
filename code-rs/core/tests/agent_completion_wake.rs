#![allow(clippy::unwrap_used)]

mod common;

use common::load_default_config_for_test;

use code_core::config_types::AgentConfig;
use code_core::protocol::{AskForApproval, EventMsg, Op, SandboxPolicy};
use code_core::{built_in_model_providers, CodexAuth, ConversationManager};
use code_core::AGENT_MANAGER;
use code_protocol::config_types::ReasoningEffort;
use serde_json::json;
use serial_test::serial;
use tempfile::TempDir;
use tokio::time::{timeout, Duration, Instant};
use uuid::Uuid;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sse_response(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn agent_batch_completion_after_final_does_not_start_new_turn() {
    let code_home = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();

    let server = MockServer::start().await;

    let message_item = json!({
        "type": "response.output_item.done",
        "item": {
            "type": "message",
            "id": "msg-1",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}],
        }
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp-1",
            "usage": {
                "input_tokens": 0,
                "input_tokens_details": null,
                "output_tokens": 0,
                "output_tokens_details": null,
                "total_tokens": 0
            }
        }
    });
    let body = format!(
        "event: response.output_item.done\ndata: {message_item}\n\n\
event: response.completed\ndata: {completed}\n\n",
    );
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(sse_response(body))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let mut config = load_default_config_for_test(&code_home);
    config.cwd = project_dir.path().to_path_buf();
    config.approval_policy = AskForApproval::Never;
    config.sandbox_policy = SandboxPolicy::DangerFullAccess;
    config.model = "gpt-5.1-codex".to_string();

    let mut provider = built_in_model_providers(None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    config.model_provider = provider;

    let conversation_manager = ConversationManager::with_auth(CodexAuth::from_api_key("Test API Key"));
    let created = conversation_manager
        .new_conversation(config)
        .await
        .expect("create conversation");
    let session_id = Uuid::from(created.conversation_id);
    let codex = created.conversation;

    codex
        .submit(Op::CancelAgents {
            batch_ids: Vec::new(),
            agent_ids: Vec::new(),
        })
        .await
        .unwrap();

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = ready_deadline.saturating_duration_since(Instant::now());
        let event = timeout(remaining, codex.next_event())
            .await
            .expect("timeout waiting for session readiness")
            .expect("event stream ended unexpectedly");

        if matches!(event.msg, EventMsg::AgentMessage(_)) {
            break;
        }

        if Instant::now() >= ready_deadline {
            panic!("did not observe readiness event before deadline");
        }
    }

    let batch_id = format!("batch-{}", Uuid::new_v4());
    let agent_config = AgentConfig {
        name: "echo-agent".to_string(),
        command: "/bin/echo".to_string(),
        args: Vec::new(),
        read_only: true,
        enabled: true,
        session_enabled: true,
        review_enabled: true,
        auto_drive_enabled: true,
        description: None,
        env: None,
        args_read_only: None,
        args_write: None,
        instructions: None,
    };

    let agent_id = {
        let mut manager = AGENT_MANAGER.write().await;
        manager
            .create_agent_with_config(
                code_core::AgentCreateRequest {
                    owner_session_id: Some(session_id),
                    model: "echo".to_string(),
                    name: Some("echo-agent".to_string()),
                    prompt: "wake test".to_string(),
                    context: None,
                    output_goal: None,
                    files: Vec::new(),
                    read_only: true,
                    working_dir: None,
                    batch_id: Some(batch_id.clone()),
                    config: None,
                    worktree_branch: None,
                    worktree_base: None,
                    source_kind: None,
                    reasoning_effort: ReasoningEffort::Low,
                },
                agent_config,
            )
            .await
    };

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_completed = false;
    let mut saw_task_started = false;

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = if saw_completed {
            remaining.min(Duration::from_millis(300))
        } else {
            remaining
        };
        let event = match timeout(wait, codex.next_event()).await {
            Ok(event) => event.expect("event stream ended unexpectedly"),
            Err(_) if saw_completed => break,
            Err(_) => panic!("timeout waiting for agent completion"),
        };

        match event.msg {
            EventMsg::AgentStatusUpdate(status) => {
                if status.agents.iter().any(|agent| {
                    agent.id == agent_id && agent.status.eq_ignore_ascii_case("completed")
                }) {
                    saw_completed = true;
                }
            }
            EventMsg::TaskStarted => {
                saw_task_started = true;
            }
            _ => {}
        }

    }

    codex.submit(Op::Shutdown).await.unwrap();
    let requests = server.received_requests().await.unwrap();

    assert!(saw_completed, "agent did not reach completed status");
    assert!(
        !saw_task_started,
        "agent completion after the final response must not start another turn"
    );
    assert_eq!(
        requests.len(),
        0,
        "agent completion after the final response must not issue another model request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn background_shell_completion_after_final_does_not_start_new_turn() {
    let code_home = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    let server = MockServer::start().await;

    let mut config = load_default_config_for_test(&code_home);
    config.cwd = project_dir.path().to_path_buf();
    config.approval_policy = AskForApproval::Never;
    config.sandbox_policy = SandboxPolicy::DangerFullAccess;
    config.model = "gpt-5.1-codex".to_string();

    let mut provider = built_in_model_providers(None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    config.model_provider = provider;

    let conversation_manager =
        ConversationManager::with_auth(CodexAuth::from_api_key("Test API Key"));
    let codex = conversation_manager
        .new_conversation(config)
        .await
        .expect("create conversation")
        .conversation;

    codex
        .submit(Op::CancelAgents {
            batch_ids: Vec::new(),
            agent_ids: Vec::new(),
        })
        .await
        .unwrap();

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = ready_deadline.saturating_duration_since(Instant::now());
        let event = timeout(remaining, codex.next_event())
            .await
            .expect("timeout waiting for session readiness")
            .expect("event stream ended unexpectedly");

        if matches!(event.msg, EventMsg::AgentMessage(_)) {
            break;
        }
    }

    codex
        .submit(Op::AddPendingInputDeveloper {
            text: "Background shell completed after the final response.".to_string(),
        })
        .await
        .unwrap();

    let mut saw_task_started = false;
    let observation_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < observation_deadline {
        let remaining = observation_deadline.saturating_duration_since(Instant::now());
        match timeout(remaining, codex.next_event()).await {
            Ok(Ok(event)) if matches!(event.msg, EventMsg::TaskStarted) => {
                saw_task_started = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("event stream ended unexpectedly: {error}"),
            Err(_) => break,
        }
    }

    codex.submit(Op::Shutdown).await.unwrap();
    let requests = server.received_requests().await.unwrap();

    assert!(
        !saw_task_started,
        "late background shell completion must not start another turn"
    );
    assert_eq!(
        requests.len(),
        0,
        "late background shell completion must not issue another model request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn response_handoff_starts_one_queued_prompt_without_another_submit() {
    let code_home = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let item = json!({
        "type": "response.output_item.done",
        "item": {
            "type": "message", "id": "queue-answer", "role": "assistant",
            "phase": "final_answer",
            "content": [{"type": "output_text", "text": "queued answer"}],
        }
    });
    let done = json!({
        "type": "response.completed",
        "response": {"id": "queue-response", "usage": {
            "input_tokens": 0, "output_tokens": 0, "total_tokens": 0,
            "input_tokens_details": null, "output_tokens_details": null
        }}
    });
    let body = format!("event: response.output_item.done\ndata: {item}\n\nevent: response.completed\ndata: {done}\n\n");
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(sse_response(body))
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_default_config_for_test(&code_home);
    config.cwd = project_dir.path().to_path_buf();
    config.approval_policy = AskForApproval::Never;
    config.sandbox_policy = SandboxPolicy::DangerFullAccess;
    config.model = "gpt-5.1-codex".into();
    let mut provider = built_in_model_providers(None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    config.model_provider = provider;
    let manager = ConversationManager::with_auth(CodexAuth::from_api_key("Test API Key"));
    let conversation = manager.new_conversation(config).await.unwrap().conversation;

    conversation.submit(Op::QueueUserInput {
        items: vec![code_core::protocol::InputItem::Text { text: "start once".into() }],
    }).await.unwrap();
    let started = timeout(Duration::from_secs(10), async {
        let mut started = Vec::new();
        loop {
            let event = conversation.next_event().await.unwrap();
            match event.msg {
                EventMsg::TaskStarted => started.push(event.id),
                EventMsg::TaskComplete(complete) => {
                    assert_eq!(complete.last_agent_message.as_deref(), Some("queued answer"));
                    assert_eq!(started.as_slice(), &[event.id]);
                    return started;
                }
                _ => {}
            }
        }
    }).await.expect("queued prompt should finish without a second submit");
    assert_eq!(started.len(), 1);
    server.verify().await;
}
