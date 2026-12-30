use std::sync::Mutex as SyncMutex;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::api::tests::{Reply, harness};

type Requests = Arc<SyncMutex<Vec<(String, Value)>>>;

async fn collector(status: u16) -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Requests::default();
    let captured = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            let (head, body) = loop {
                let read = stream.read(&mut buffer).await.expect("request");
                assert!(read > 0, "the request ended early");
                bytes.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n")
                    && let Ok(body) = serde_json::from_str::<Value>(body)
                {
                    break (head.to_ascii_lowercase(), body);
                }
            };
            captured.lock().expect("requests").push((head, body));
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("response");
        }
    });
    (format!("http://{address}"), requests)
}

fn analytics(endpoint: String, context: &ApiContext) -> Arc<Analytics> {
    let context = Arc::new(context.clone());
    Analytics::with_target(
        Target {
            key: "A-EU-1".into(),
            endpoint,
        },
        "WebKitGTK",
        "2.50",
        Box::new(move || Some(Arc::clone(&context))),
    )
}

fn set_enabled(context: &ApiContext, enabled: bool) {
    let database = context.backend().database();
    let mut stored = GlobalSettingsStore::load(database).expect("settings");
    stored.settings.analytics_enabled = enabled;
    GlobalSettingsStore::save(
        database,
        stored.settings,
        stored.default_model_profile_id,
        stored.revision,
    )
    .expect("saved");
}

fn names(requests: &Requests) -> Vec<Vec<String>> {
    requests
        .lock()
        .expect("requests")
        .iter()
        .map(|(_, body)| {
            body.as_array()
                .expect("events")
                .iter()
                .map(|event| event["eventName"].as_str().expect("name").to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn a_key_names_its_region() {
    assert_eq!(
        Target::parse(" A-EU-123 ").map(|target| (target.key, target.endpoint)),
        Some(("A-EU-123".into(), "https://eu.aptabase.com".into()))
    );
    assert_eq!(
        Target::parse("A-US-123").map(|target| target.endpoint),
        Some("https://us.aptabase.com".into())
    );
    for invalid in ["", "A-EU", "A-SH-123", "A-EU-1-2"] {
        assert_eq!(Target::parse(invalid), None, "{invalid}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_sends_its_start_and_exit_in_one_session() {
    let harness = harness(Reply::Text("unused"));
    let (endpoint, requests) = collector(200).await;
    let analytics = analytics(endpoint, &harness.context);
    Arc::clone(&analytics).run().await;
    analytics.finish().await;
    assert_eq!(names(&requests), [["app_started"], ["app_exited"]]);
    let requests = requests.lock().expect("requests");
    let (head, started) = &requests[0];
    assert!(head.starts_with("post /api/v0/events "));
    assert!(head.contains("app-key: a-eu-1"));
    assert_eq!(started[0]["sessionId"], requests[1].1[0]["sessionId"]);
    assert_eq!(started[0]["systemProps"]["engineName"], "WebKitGTK");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_sent_while_analytics_is_off() {
    let harness = harness(Reply::Text("unused"));
    set_enabled(&harness.context, false);
    let (endpoint, requests) = collector(200).await;
    let analytics = analytics(endpoint, &harness.context);
    let run = tokio::time::timeout(Duration::from_millis(300), Arc::clone(&analytics).run()).await;
    assert!(run.is_err(), "the start event waits for the setting");
    analytics.finish().await;
    assert!(names(&requests).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_analytics_off_during_a_session_withholds_the_exit() {
    let harness = harness(Reply::Text("unused"));
    let (endpoint, requests) = collector(200).await;
    let analytics = analytics(endpoint, &harness.context);
    Arc::clone(&analytics).run().await;
    set_enabled(&harness.context, false);
    analytics.finish().await;
    assert_eq!(names(&requests), [["app_started"]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undelivered_start_goes_out_with_the_exit() {
    let harness = harness(Reply::Text("unused"));
    let (endpoint, requests) = collector(503).await;
    let analytics = analytics(endpoint, &harness.context);
    let run = tokio::time::timeout(Duration::from_secs(2), Arc::clone(&analytics).run()).await;
    assert!(run.is_err(), "a server error is retried");
    analytics.finish().await;
    assert_eq!(
        names(&requests),
        [vec!["app_started"], vec!["app_started", "app_exited"]]
    );
}
