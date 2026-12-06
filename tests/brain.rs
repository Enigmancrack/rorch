//! Brain behaviour against a stubbed endpoint: status classification and the
//! fallback chain that keeps a run alive when the primary model is gone.

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use rorch::brain::{Brain, ErrorClass, HttpBrain, classify_status};
use rorch::config::Config;

struct ByModel;

impl Respond for ByModel {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let model = body["model"].as_str().unwrap_or_default().to_string();
        if model == "primary" {
            return ResponseTemplate::new(404).set_body_string("no such model");
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "from backup"}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        }))
    }
}

fn cfg(server: &MockServer) -> Config {
    Config {
        base_url: server.uri(),
        api_key: "test".into(),
        via: "http".into(),
        model: "primary".into(),
        fallback_models: vec!["backup".into()],
        brain_timeout: 5,
        ..Config::default()
    }
}

#[tokio::test]
async fn a_missing_primary_model_falls_back_to_the_next_one() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ByModel)
        .mount(&server)
        .await;

    let brain = HttpBrain::new(&cfg(&server)).await.unwrap();
    let reply = brain
        .chat(&[json!({"role": "user", "content": "hello"})], None)
        .await
        .unwrap();
    assert_eq!(reply.text, "from backup");
    assert_eq!(brain.model(), "primary");
}

#[tokio::test]
async fn a_fatal_status_on_the_primary_still_tries_the_fallback() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ByModel)
        .mount(&server)
        .await;
    let brain = HttpBrain::new(&cfg(&server)).await.unwrap();
    let reply = brain
        .chat(&[json!({"role": "user", "content": "again"})], None)
        .await
        .unwrap();
    assert!(reply.text.contains("backup"), "{:?}", reply.text);
}

#[test]
fn status_classes_keep_retryable_and_fatal_apart() {
    for status in [500, 502, 503, 504, 408, 429] {
        assert_eq!(classify_status(status), ErrorClass::Retryable, "{status}");
    }
    for status in [400, 401, 403, 404, 422] {
        assert_eq!(classify_status(status), ErrorClass::Fatal, "{status}");
    }
}
