mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::ImageEncoder;
use image::codecs::png::PngEncoder;

use code_core::protocol::{EventMsg, InputItem, Op};
use code_core::{CodexAuth, ConversationManager, ModelProviderInfo, built_in_model_providers};
use common::load_default_config_for_test;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn rejected_image_attempts(sse: bool) {
    let server = MockServer::start().await;
    let error = json!({
        "type": "invalid_request_error",
        "code": "invalid_value",
        "param": "input",
        "message": if sse {
            "Image exceeds the maximum of 30 megapixels"
        } else {
            "The image requires 33174 patches after processing, which exceeds the maximum of 30000 patches."
        },
    });
    let response = if sse {
        let failure = json!({
            "type": "response.failed",
            "response": { "status": "failed", "error": error },
        });
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("event: response.failed\ndata: {failure}\n\n"))
    } else {
        ResponseTemplate::new(400).set_body_json(json!({ "error": error }))
    };
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().expect("isolated Code home");
    let work = TempDir::new().expect("isolated working directory");
    let mut config = load_default_config_for_test(&home);
    config.cwd = work.path().to_owned();
    config.model = "gpt-5.1-codex".into();
    config.model_provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        stream_max_retries: Some(2),
        ..built_in_model_providers(None)["openai"].clone()
    };
    let manager = ConversationManager::with_auth(CodexAuth::from_api_key("local-fixture-only"));
    let conversation = manager
        .new_conversation(config)
        .await
        .expect("conversation")
        .conversation;
    let (width, height) = if sse { (8_000, 4_000) } else { (6_001, 5_000) };
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(
            &vec![96; (width * height) as usize],
            width,
            height,
            image::ColorType::L8.into(),
        )
        .expect("encode image fixture");
    let original_url = format!("data:image/png;base64,{}", BASE64.encode(png));
    conversation
        .submit(Op::UserInput {
            items: vec![
                InputItem::Text {
                    text: "Run the image rejection fixture.".into(),
                },
                InputItem::Image {
                    image_url: original_url.clone(),
                },
            ],
            final_output_json_schema: None,
        })
        .await
        .expect("submit");
    timeout(Duration::from_secs(20), async {
        loop {
            let event = conversation.next_event().await.expect("turn event");
            if let EventMsg::Error(error) = event.msg {
                assert!(error.message.contains("did not retry"), "{}", error.message);
                break;
            }
        }
    })
    .await
    .expect("provider rejection ended the turn");
    server.verify().await;
    let requests = server.received_requests().await.expect("request log");
    let sent: serde_json::Value = requests
        .iter()
        .find(|request| request.url.path().ends_with("/responses"))
        .expect("provider request")
        .body_json()
        .expect("JSON request");
    let url = sent["input"]
        .as_array()
        .expect("provider input")
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .find_map(|item| item["image_url"].as_str())
        .expect("serialized image");
    let (_, payload) = url.split_once(',').expect("image payload");
    let bytes = BASE64.decode(payload).expect("base64");
    let result = image::load_from_memory(&bytes).expect("decode sent image");
    assert!(u64::from(result.width()) * u64::from(result.height()) < 30_000_000);
    assert_ne!(
        url, original_url,
        "the first request must contain the resized image"
    );
    conversation.submit(Op::Shutdown).await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn does_not_retry_http_image_rejection() {
    rejected_image_attempts(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn does_not_retry_sse_image_rejection() {
    rejected_image_attempts(true).await;
}
