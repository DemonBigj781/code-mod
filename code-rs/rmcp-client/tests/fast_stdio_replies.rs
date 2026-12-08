use code_rmcp_client::RmcpClient;
use futures::future::try_join_all;
use serde_json::json;
use std::ffi::OsString;
use std::time::Duration;

const PYTHON_FIXTURE: &str = include_str!("fixtures/fast_stdio_peer.py");
const DEADLINE: Duration = Duration::from_secs(10);

async fn check_batch(client: &RmcpClient, method: &str, batch: usize) {
    let replies = try_join_all((0..4).map(|index| async move {
        let marker = format!("{method}-{batch}-{index}");
        let result = client
            .call_tool(
                method.to_owned(),
                Some(json!({ "marker": &marker })),
                Some(DEADLINE),
            )
            .await
            .map_err(|err| anyhow::anyhow!("{marker}: {err:#}"))?;
        Ok::<_, anyhow::Error>((marker, serde_json::to_value(result)?))
    }))
    .await
    .expect("every call must receive a bounded response");

    for (marker, result) in replies {
        assert_ne!(result["isError"], true, "{marker}: {result}");
        assert_eq!(
            result["content"][0]["text"], marker,
            "reply routed to the wrong call"
        );
    }
}

#[tokio::test]
async fn stdio_correlates_immediate_and_out_of_order_replies() {
    let client = RmcpClient::new_stdio_client(
        OsString::from("python3"),
        vec!["-u".into(), "-c".into(), PYTHON_FIXTURE.into()],
        None,
    )
    .await
    .expect("start test-only stdio peer");
    let params = serde_json::from_value(json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "fast-replies-regression", "version": "1" }
    }))
    .expect("build initialization parameters");
    let peer = client
        .initialize(
            params,
            Some(DEADLINE),
            Box::new(|_, _| Box::pin(async { anyhow::bail!("unexpected elicitation") })),
        )
        .await
        .expect("negotiate the legacy stdio protocol used by CDAL");
    assert_eq!(peer.protocol_version, "2024-11-05");

    for batch in 0..32 {
        check_batch(&client, "instant", batch).await;
        check_batch(&client, "reverse", batch).await;
    }
    client.shutdown().await;
}
