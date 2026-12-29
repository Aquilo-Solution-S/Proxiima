use proxiima_core::{RerankClient, RerankError, RerankScores};

use super::RerankHttpClient;
use crate::OpenAiCompatConfig;
use crate::openai_compat::redirect_tests::{http, sent_body, spawn_exchanges};

/// What a server that answers with `response` makes of two texts, and the
/// request it got.
async fn asked(response: String) -> (Result<RerankScores, RerankError>, String) {
    asked_of(&["the hut".to_owned(), "the van".to_owned()], response).await
}

async fn asked_of(
    texts: &[String],
    response: String,
) -> (Result<RerankScores, RerankError>, String) {
    let (addr, mut requests, server) = spawn_exchanges(vec![response]).await;
    let config = OpenAiCompatConfig::new(format!("http://{addr}/v1"), Some("test-token".into()));
    let client = RerankHttpClient::new("test-rerank", config).expect("loopback endpoint");
    let scores = client.rerank("who books the van?", texts).await;
    server.complete().await;
    (scores, requests.recv().await.expect("one request"))
}

#[tokio::test]
async fn scores_stand_in_the_order_of_the_texts() {
    // As vLLM answers: best first, with the text and its use beside the score.
    let answer = r#"{"id":"rerank-1","model":"test-rerank","usage":{"total_tokens":9},"results":[
        {"index":1,"document":{"text":"the van"},"relevance_score":0.9},
        {"index":0,"document":{"text":"the hut"},"relevance_score":-4.5}]}"#;
    let (scores, request) = asked(http(200, "", answer)).await;
    assert_eq!(scores, RerankScores::of(2, [(0, -4.5), (1, 0.9)]));
    assert!(request.starts_with("POST /v1/rerank HTTP/1.1\r\n"));
    assert!(request.contains("authorization: Bearer test-token\r\n"));
    assert_eq!(
        sent_body(&request),
        serde_json::json!({
            "model": "test-rerank",
            "query": "who books the van?",
            "documents": ["the hut", "the van"],
        })
    );
}

#[tokio::test]
async fn an_answer_may_repeat_the_texts_escaped() {
    let texts = vec!["🛖".repeat(20_000); 2];
    let escaped = r"\ud83d\uded6".repeat(20_000);
    let result = |index| {
        format!(r#"{{"index":{index},"document":{{"text":"{escaped}"}},"relevance_score":0.5}}"#)
    };
    let answer = format!(r#"{{"results":[{},{}]}}"#, result(0), result(1));
    let (scores, _) = asked_of(&texts, http(200, "", &answer)).await;
    assert_eq!(scores, RerankScores::of(2, [(0, 0.5), (1, 0.5)]));
}

#[tokio::test]
async fn an_answer_that_does_not_score_each_text_once_is_refused() {
    let score = |index: &u8| serde_json::json!({ "index": index, "relevance_score": 0.5 });
    let results = |of: &[u8]| {
        let results: Vec<_> = of.iter().map(score).collect();
        serde_json::json!({ "results": results }).to_string()
    };
    let forms = [
        r#"{"data":[]}"#,
        r#"{"results":"the van"}"#,
        r#"{"results":[[0,0.1],[1,0.9]]}"#,
        r#"[[{"index":0,"relevance_score":0.1},{"index":1,"relevance_score":0.9}]]"#,
        r#"{"results":[{"index":0,"relevance_score":0.1},{"index":1,"index":1,"relevance_score":0.9}]}"#,
        r#"{"results":[{"index":0,"relevance_score":0.1},{"index":1,"relevance_score":1e999}]}"#,
        "the van",
    ];
    let wrong = [results(&[0]), results(&[0, 0]), results(&[0, 2])];
    let too_long = "the van".repeat(20_000);
    let wrong = wrong.into_iter().chain(forms.map(str::to_owned));
    for answer in wrong.chain([too_long]) {
        let (scores, _) = asked(http(200, "", &answer)).await;
        assert_eq!(scores, Err(RerankError::Unusable), "{answer:.90}");
    }
}

#[tokio::test]
async fn a_server_that_refuses_is_named_by_its_status() {
    let elsewhere = "Location: http://127.0.0.1:1/v1/rerank\r\n";
    for (status, headers) in [(500, ""), (307, elsewhere)] {
        let (scores, _) = asked(http(status, headers, "the van")).await;
        assert_eq!(scores, Err(RerankError::Refused(status)));
    }
}

#[test]
fn a_client_that_could_not_ask_is_refused() {
    let of = |model: &str, url: &str, token: Option<&str>| {
        let config = OpenAiCompatConfig::new(url, token.map(str::to_owned));
        RerankHttpClient::new(model, config).map(|client| client.endpoint.to_string())
    };
    let local = "http://127.0.0.1:1/v1/?tenant=a";
    let endpoint = of("m", local, None).expect("loopback");
    assert_eq!(endpoint, "http://127.0.0.1:1/v1/rerank?tenant=a");
    for (model, url, token) in [
        (" ", local, None),
        ("m", local, Some(" ")),
        ("m", "http://rerank.example.com/v1", None),
        ("m", "http://127.0.0.1:1/v1#a", None),
    ] {
        assert!(of(model, url, token).is_err(), "{model} {url} {token:?}");
    }
}
