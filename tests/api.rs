use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use rorch::api::Api;
use rorch::config::Config;

struct Sequenced {
    calls: AtomicUsize,
    busy_calls: usize,
    status: u16,
}

impl Respond for Sequenced {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.status != 200 && n == 0 {
            return ResponseTemplate::new(self.status).set_body_string("boom");
        }
        if n < self.busy_calls {
            return ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"id":"ses_test","time":{}}}));
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "ses_test",
                "outcome": "succeeded",
                "time": {"idle": 1},
                "tokens": {"output": 5},
                "cost": 0.1
            }
        }))
    }
}

fn cfg(server: &MockServer) -> Config {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.api_url = server.uri();
    cfg.api_password = "test".into();
    cfg.workdir = dir.path().display().to_string();
    cfg.allowed_roots = vec![cfg.workdir.clone()];
    // Keep the temp dir alive for the duration of the test by leaking it.
    std::mem::forget(dir);
    cfg
}

#[tokio::test]
async fn create_prompt_poll_export() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"id":"ses_test"}})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/session/ses_test/prompt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_test"))
        .respond_with(Sequenced {
            calls: AtomicUsize::new(0),
            busy_calls: 2,
            status: 200,
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/experimental/session/ses_test/export"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "info": {"tokens": {"output": 7}, "cost": 0.25},
                "messages": [
                    {"type":"user","text":"ignored"},
                    {"type":"assistant","content":[{"type":"text","text":"hello"},{"type":"text","text":"world"}]}
                ]
            }
        })))
        .mount(&server)
        .await;

    let api = Api::new(&cfg(&server)).unwrap();
    let id = api
        .create_session("ses_parent", "title", "explore", None)
        .await
        .unwrap();
    assert_eq!(id, "ses_test");
    api.prompt(&id, "do it").await.unwrap();
    let info = api.wait_idle(&id, 0, Duration::from_secs(5)).await.unwrap();
    assert_eq!(info.outcome.as_deref(), Some("succeeded"));
    let (text, tokens, cost) = api.export_text(&id).await.unwrap();
    assert_eq!(text, "hello\n\nworld");
    assert_eq!(tokens, 7);
    assert!((cost - 0.25).abs() < 1e-9);
}

#[tokio::test]
async fn wait_times_out_without_an_outcome() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_test"))
        .respond_with(Sequenced {
            calls: AtomicUsize::new(0),
            busy_calls: 1000,
            status: 200,
        })
        .mount(&server)
        .await;
    let api = Api::new(&cfg(&server)).unwrap();
    let error = api
        .wait_idle("ses_test", 0, Duration::from_millis(250))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("did not finish"), "{error}");
}

#[tokio::test]
async fn transient_500_is_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_test"))
        .respond_with(Sequenced {
            calls: AtomicUsize::new(0),
            busy_calls: 0,
            status: 500,
        })
        .mount(&server)
        .await;
    let api = Api::new(&cfg(&server)).unwrap();
    let info = api.info("ses_test").await.unwrap();
    assert_eq!(info.outcome.as_deref(), Some("succeeded"));
}

#[tokio::test]
async fn health_counts_sessions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[{},{}]})))
        .mount(&server)
        .await;
    let api = Api::new(&cfg(&server)).unwrap();
    assert_eq!(api.health().await.unwrap(), 2);
}

#[tokio::test]
async fn link_subagent_posts_one_card_per_worker() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"id":"ses_child1"}})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/session/ses_parent/synthetic"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{}})))
        .expect(1)
        .mount(&server)
        .await;

    let api = Api::new(&cfg(&server)).unwrap();
    let child = api
        .create_session("ses_parent", "rorch: coder · task · run", "rorch", None)
        .await
        .unwrap();
    assert_eq!(child, "ses_child1");
    api.link_subagent("ses_parent", &child, "rorch: coder · task · run", "rorch")
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let card: Vec<&Request> = requests
        .iter()
        .filter(|request| request.url.path() == "/api/session/ses_parent/synthetic")
        .collect();
    assert_eq!(card.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&card[0].body).unwrap();
    assert_eq!(body["id"], "msg_rorch_child1");
    assert_eq!(body["description"], "rorch: coder · task · run");
    assert_eq!(body["resume"], false);
    assert_eq!(body["metadata"]["source"], "subagent");
    assert_eq!(body["metadata"]["childID"], "ses_child1");
    assert_eq!(body["metadata"]["agent"], "rorch");
    assert_eq!(body["metadata"]["state"], "running");
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("<background-result kind=\"subagent\""));
    assert!(text.contains("sessionID=\"ses_child1\""));
}

#[tokio::test]
async fn link_subagent_missing_endpoint_is_an_error_but_not_a_panic() {
    let server = MockServer::start().await;
    let api = Api::new(&cfg(&server)).unwrap();
    let error = api
        .link_subagent("ses_parent", "ses_child1", "title", "rorch")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not found"), "{error}");
}

#[test]
fn worker_card_id_is_stable_per_child() {
    let first = rorch::api::subagent_card_id("ses_child1");
    let second = rorch::api::subagent_card_id("ses_child1");
    assert_eq!(first, second);
    assert_eq!(first, "msg_rorch_child1");
    assert_ne!(first, rorch::api::subagent_card_id("ses_child2"));
}
