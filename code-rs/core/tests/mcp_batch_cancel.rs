//! End-to-end regression: a completed MCP result must survive interruption of a later sibling.

mod common;

use code_core::protocol::{AskForApproval, EventMsg, InputItem, Op, SandboxPolicy};
use code_core::{
    CodexAuth, CodexConversation, ConversationManager, ModelProviderInfo, built_in_model_providers,
};
use common::{load_default_config_for_test, load_sse_fixture_with_id};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOOL: &str = "cancel_fixture__echo";
const FIRST: &str = "fixture-call-first";
const SECOND: &str = "fixture-call-second";
const THIRD: &str = "fixture-call-queued";
const FIRST_RESULT: &str = "first-result-from-peer";
const SECOND_RESULT: &str = "second-result-from-peer";
const DEADLINE: Duration = Duration::from_secs(20);

fn sse(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn completed(id: &str) -> String {
    load_sse_fixture_with_id("tests/fixtures/completed_template.json", id)
}

async fn wait_for(conversation: &CodexConversation, predicate: impl Fn(&EventMsg) -> bool) {
    timeout(DEADLINE, async {
        loop {
            let event = conversation.next_event().await.expect("fixture event");
            if predicate(&event.msg) {
                return;
            }
        }
    })
    .await
    .expect("expected event did not arrive");
}

fn read_journal(path: &Path) -> Value {
    let lines = std::fs::read_to_string(path).expect("read fixture rollout");
    Value::Array(
        lines.split_inclusive('\n').filter_map(|line| {
            // The writer can be appending an unrelated event concurrently.
            if !line.ends_with('\n') {
                return None;
            }
            let item: Value = serde_json::from_str(line).expect("valid rollout record");
            (item["type"] == "response_item").then(|| item["payload"].clone())
        }).collect(),
    )
}

async fn wait_for_peer(path: &Path, expected: &str) {
    timeout(DEADLINE, async {
        loop {
            let calls = std::fs::read_to_string(path).unwrap_or_default();
            if calls.lines().any(|line| line == expected) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stdio peer never received second call");
}

fn assert_once(input: &Value, kind: &str, id: &str, marker: Option<&str>) {
    let entries: Vec<_> = input
        .as_array()
        .expect("model request has input")
        .iter()
        .filter(|item| item["type"] == kind && item["call_id"] == id)
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one {kind} for {id} in the next provider request, got {}",
        entries.len()
    );
    if let Some(marker) = marker {
        assert!(
            entries[0]["output"].to_string().contains(marker),
            "wrong result routed to {id}"
        );
    }
}

#[derive(Clone, Copy)]
enum BatchCase {
    Normal,
    CancelExclusive,
    CancelParallel,
}

async fn run_batch(case: BatchCase) {
    let interrupt = !matches!(case, BatchCase::Normal);
    let parallel = matches!(case, BatchCase::CancelParallel);
    let (completed_id, completed_result, held, held_result) = if parallel {
        (SECOND, SECOND_RESULT, "first", FIRST_RESULT)
    } else {
        (FIRST, FIRST_RESULT, "second", SECOND_RESULT)
    };
    let home = TempDir::new().expect("isolated code home");
    let work = TempDir::new().expect("isolated project");
    let receipt = work.path().join("peer-receipts.txt");
    let server = MockServer::start().await;
    let mut response = String::new();
    let labels = [(FIRST, "first"), (SECOND, "second"), (THIRD, "third")];
    let count = if interrupt && !parallel { 3 } else { 2 };
    for (index, (id, label)) in labels.into_iter().take(count).enumerate() {
        let event = json!({
            "type": "response.output_item.done",
            "sequence_number": index + 1,
            "output_index": index,
            "item": {
                "type": "function_call", "id": id, "call_id": id, "name": TOOL,
                "arguments": json!({"label": label}).to_string()
            }
        });
        response.push_str(&format!(
            "event: response.output_item.done\ndata: {event}\n\n"
        ));
    }
    response.push_str(&completed("model-batch"));

    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(sse(response))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(sse(completed("after-batch")))
        .up_to_n_times(if interrupt { 2 } else { 1 })
        .mount(&server)
        .await;

    let mut config = load_default_config_for_test(&home);
    config.cwd = work.path().to_owned();
    config.subagents_enabled = false;
    config.input_compression.enabled = false;
    config.tools_search_tool = false;
    config.approval_policy = AskForApproval::Never;
    config.sandbox_policy = SandboxPolicy::DangerFullAccess;
    config.model = "gpt-5.1-codex".into();
    config.model_provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(None)["openai"].clone()
    };
    config.mcp_servers.insert(
        "cancel_fixture".to_owned(),
        serde_json::from_value(json!({
            "command": "python3",
            "args": [
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_batch_cancel.py"),
                receipt,
                if interrupt { held } else { "neither" }
            ],
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 60,
            "scheduling": {
                "dispatch": if parallel { "parallel" } else { "exclusive" },
                "max_concurrent": if parallel { 2 } else { 1 },
            },
        }))
        .expect("valid mock MCP config"),
    );
    let manager = ConversationManager::with_auth(CodexAuth::from_api_key("local-fixture-only"));
    let opened = manager
        .new_conversation(config.clone())
        .await
        .expect("create mock conversation");
    let session_id = opened.session_configured.session_id;
    let conversation = opened.conversation;
    let submit = |text: &str| Op::UserInput {
        items: vec![InputItem::Text {
            text: text.to_owned(),
        }],
        final_output_json_schema: None,
    };

    conversation
        .submit(submit("Use the mock calls in order."))
        .await
        .expect("start batch");
    wait_for(&conversation, |event| {
        matches!(
            event, EventMsg::McpToolCallEnd(end) if end.call_id == completed_id && end.result.is_ok()
        )
    })
    .await;
    wait_for_peer(&receipt, held).await;
    let journal_path = if interrupt {
        let path =
            code_core::find_conversation_path_by_id_str(home.path(), &session_id.to_string())
                .await
                .expect("look up fixture rollout")
                .expect("fixture rollout exists");
        // Do not wait for shutdown (or poll for the result). The sibling is
        // still held and completion was already delivered to the client.
        let live = read_journal(&path);
        assert_once(&live, "function_call", completed_id, None);
        assert_once(&live, "function_call_output", completed_id, Some(completed_result));
        Some(path)
    } else {
        None
    };
    if interrupt {
        conversation
            .submit(Op::Interrupt)
            .await
            .expect("cancel after the peer receives the hanging call");
        wait_for(&conversation, |event| {
            matches!(event, EventMsg::TurnAborted(_))
        })
        .await;
        conversation
            .submit(submit("Continue using the results already returned."))
            .await
            .expect("submit next turn");
    }
    wait_for(&conversation, |event| {
        matches!(event, EventMsg::TaskComplete(_))
    })
    .await;

    conversation
        .submit(Op::Shutdown)
        .await
        .expect("shut down the fixture");
    wait_for(&conversation, |event| {
        matches!(event, EventMsg::ShutdownComplete)
    })
    .await;
    let mut journal = None;
    if let Some(path) = journal_path {
        journal = Some(read_journal(&path));
        let reopened = manager
            .resume_conversation_from_rollout(config, path, manager.auth_manager())
            .await
            .expect("resume fixture rollout")
            .conversation;
        reopened
            .submit(submit("Check the retained results after reopening."))
            .await
            .expect("submit after reopening");
        wait_for(&reopened, |event| {
            matches!(event, EventMsg::TaskComplete(_))
        })
        .await;
        reopened
            .submit(Op::Shutdown)
            .await
            .expect("close the reopened fixture");
        wait_for(&reopened, |event| {
            matches!(event, EventMsg::ShutdownComplete)
        })
        .await;
    }
    let requests: Vec<Value> = server
        .received_requests()
        .await
        .expect("model requests")
        .iter()
        .filter(|req| req.url.path().ends_with("/responses"))
        .map(|req| req.body_json().expect("JSON model request"))
        .collect();
    let calls = std::fs::read_to_string(receipt).expect("peer receipt");
    assert_eq!(requests.len(), if interrupt { 3 } else { 2 });
    assert!(
        requests[0]["tools"]
            .as_array()
            .expect("advertised tools")
            .iter()
            .any(|tool| tool["name"] == TOOL)
    );
    let mut peer_calls = calls.lines().collect::<Vec<_>>();
    if parallel {
        peer_calls.sort_unstable();
    }
    assert_eq!(
        peer_calls,
        ["first", "second"],
        "no call may be replayed"
    );
    let input = &requests[1]["input"];
    if interrupt {
        let journal = journal.as_ref().expect("journal snapshot before reopen");
        let retained_counts: Vec<(usize, usize)> = [
            ("next request", input),
            ("disk journal", journal),
            ("reopened request", &requests[2]["input"]),
        ]
        .into_iter()
        .map(|(label, items)| {
            let entries = items.as_array().expect("transcript items");
            let call = entries
                .iter()
                .filter(|v| v["type"] == "function_call" && v["call_id"] == completed_id)
                .count();
            let outputs: Vec<_> = entries
                .iter()
                .filter(|v| v["type"] == "function_call_output" && v["call_id"] == completed_id)
                .collect();
            let result = outputs.len();
            eprintln!("{label}: matched completed call={call}, result={result}");
            assert!(outputs.iter().all(|v| v["output"].to_string().contains(completed_result)),
                "{label}: placeholder or mismatched output for {completed_id}");
            (call, result)
        })
        .collect();
        assert_eq!(
            retained_counts,
            vec![(1, 1); 3],
            "the completed MCP pair must survive cancellation exactly once in the next request, saved journal, and reopened request"
        );

        assert!(
            !input.to_string().contains(held_result),
            "a canceled call must not acquire a fabricated peer result"
        );
    } else {
        assert_once(input, "function_call", FIRST, None);
        assert_once(input, "function_call_output", FIRST, Some(FIRST_RESULT));
        assert_once(input, "function_call", SECOND, None);
        assert_once(input, "function_call_output", SECOND, Some(SECOND_RESULT));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn completed_mcp_batch_delivers_both_results_once() {
    run_batch(BatchCase::Normal).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn completed_mcp_result_survives_hanging_sibling_cancellation() {
    run_batch(BatchCase::CancelExclusive).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn completed_parallel_mcp_result_survives_earlier_hanging_sibling() {
    run_batch(BatchCase::CancelParallel).await;
}
