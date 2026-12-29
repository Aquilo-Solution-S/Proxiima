use super::{
    DEFAULT_EMBED_BATCH_SIZE, DEFAULT_EMBED_REQUEST_TIMEOUT, DEFAULT_EMBED_STALE_CLAIM_TIMEOUT,
    DEFAULT_EMBED_WORKER_INTERVAL, EmbeddingClient, EmbeddingRuntimePolicy,
    EmbeddingRuntimePolicyError, LlmError, MAX_EMBED_BATCH_SIZE, MAX_EMBED_DRAIN_CONCURRENCY,
    MAX_EMBED_REQUEST_TIMEOUT, MAX_EMBED_STALE_CLAIM_TIMEOUT, embed_many_with_timeout,
    embed_with_timeout,
};
use crate::env as settings;
use crate::env_from_pairs as lookup;

const PROXIIMA_EMBED_BATCH_SIZE: &str = settings::PROXIIMA_EMBED_BATCH_SIZE.name();
const PROXIIMA_EMBED_DRAIN_CONCURRENCY: &str = settings::PROXIIMA_EMBED_DRAIN_CONCURRENCY.name();
const PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS: &str =
    settings::PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS.name();
const PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS: &str =
    settings::PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS.name();
const PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS: &str =
    settings::PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS.name();
use async_trait::async_trait;
use std::time::Duration;

#[test]
fn frozen_embedding_eligibility_matches_ledger_vectors() {
    use crate::{FactPayload, SpiiceRegistry, UtteranceV1, WriteActV1};

    let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.schemaEmbeddable"]
        .as_array()
        .expect("eligibility vectors")
    {
        let schema = match row["in"][0].as_str().expect("registry case") {
            "unknown" => "test/unknown-v1",
            "everyLayerDeclines" => WriteActV1::SCHEMA_ID,
            "aLayerEmbeds" => UtteranceV1::SCHEMA_ID,
            other => panic!("unknown registry case {other}"),
        };
        assert_eq!(
            registry.schema_is_embeddable(schema),
            row["out"].as_bool().expect("eligibility")
        );
    }
}

#[test]
fn embedding_runtime_policy_has_finite_defaults() {
    let policy = EmbeddingRuntimePolicy::default();
    assert_eq!(policy.request_timeout(), DEFAULT_EMBED_REQUEST_TIMEOUT);
    assert_eq!(policy.batch_size(), DEFAULT_EMBED_BATCH_SIZE);
    assert_eq!(policy.worker_interval(), DEFAULT_EMBED_WORKER_INTERVAL);
    assert_eq!(
        policy.stale_claim_timeout(),
        DEFAULT_EMBED_STALE_CLAIM_TIMEOUT
    );
    assert_eq!(policy.claim_heartbeat_interval(), Duration::from_mins(5));
}

#[test]
fn embedding_runtime_policy_parses_canonical_env_block() {
    let policy = EmbeddingRuntimePolicy::from_lookup(&lookup(&[
        (PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS, "30"),
        (PROXIIMA_EMBED_BATCH_SIZE, "17"),
        (PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS, "9"),
        (PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS, "91"),
    ]))
    .expect("valid policy");
    assert_eq!(policy.request_timeout(), Duration::from_secs(30));
    assert_eq!(policy.batch_size(), 17);
    assert_eq!(policy.worker_interval(), Duration::from_secs(9));
    assert_eq!(policy.stale_claim_timeout(), Duration::from_secs(91));
}

#[test]
fn drain_concurrency_defaults_to_one_batch_and_sizes_the_drain_pass() {
    let policy = EmbeddingRuntimePolicy::default();
    assert_eq!(policy.drain_concurrency(), 1);
    assert_eq!(policy.drain_pass_size(), DEFAULT_EMBED_BATCH_SIZE);
    let policy = EmbeddingRuntimePolicy::from_lookup(&lookup(&[
        (PROXIIMA_EMBED_BATCH_SIZE, "8"),
        (PROXIIMA_EMBED_DRAIN_CONCURRENCY, "4"),
    ]))
    .expect("valid policy");
    assert_eq!(policy.drain_concurrency(), 4);
    assert_eq!(policy.drain_pass_size(), 32);
}

#[test]
fn embedding_runtime_policy_rejects_bad_values_and_unsafe_relation() {
    let duration = |field, max, actual| EmbeddingRuntimePolicyError::DurationOutOfRange {
        field,
        min: 1,
        max,
        actual,
    };
    for (key, value, expected) in [
        (
            PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS,
            "0",
            duration(
                PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS,
                MAX_EMBED_REQUEST_TIMEOUT.as_secs(),
                0,
            ),
        ),
        (
            PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS,
            "3601",
            duration(
                PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS,
                MAX_EMBED_REQUEST_TIMEOUT.as_secs(),
                3_601,
            ),
        ),
        (
            PROXIIMA_EMBED_BATCH_SIZE,
            "0",
            EmbeddingRuntimePolicyError::BatchSizeOutOfRange {
                max: MAX_EMBED_BATCH_SIZE,
                actual: 0,
            },
        ),
        (
            PROXIIMA_EMBED_BATCH_SIZE,
            "1025",
            EmbeddingRuntimePolicyError::BatchSizeOutOfRange {
                max: MAX_EMBED_BATCH_SIZE,
                actual: 1_025,
            },
        ),
        (
            PROXIIMA_EMBED_DRAIN_CONCURRENCY,
            "0",
            EmbeddingRuntimePolicyError::DrainConcurrencyOutOfRange {
                max: MAX_EMBED_DRAIN_CONCURRENCY,
                actual: 0,
            },
        ),
        (
            PROXIIMA_EMBED_DRAIN_CONCURRENCY,
            "65",
            EmbeddingRuntimePolicyError::DrainConcurrencyOutOfRange {
                max: MAX_EMBED_DRAIN_CONCURRENCY,
                actual: 65,
            },
        ),
        (
            PROXIIMA_EMBED_DRAIN_CONCURRENCY,
            "many",
            EmbeddingRuntimePolicyError::MalformedCount {
                key: PROXIIMA_EMBED_DRAIN_CONCURRENCY,
                value: "many".into(),
            },
        ),
        (
            PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS,
            "nope",
            EmbeddingRuntimePolicyError::MalformedSeconds {
                key: PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS,
                value: "nope".into(),
            },
        ),
        (
            PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS,
            "86401",
            duration(
                PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS,
                MAX_EMBED_STALE_CLAIM_TIMEOUT.as_secs(),
                86_401,
            ),
        ),
    ] {
        let err = EmbeddingRuntimePolicy::from_lookup(&lookup(&[(key, value)]))
            .expect_err("invalid setting must fail");
        assert_eq!(err, expected, "{key}={value}");
    }

    let err = EmbeddingRuntimePolicy::from_lookup(&lookup(&[
        (PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS, "120"),
        (PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS, "120"),
    ]))
    .expect_err("stale claim must outlive one request");
    assert_eq!(
        err,
        EmbeddingRuntimePolicyError::StaleClaimNotLongerThanRequest {
            stale_seconds: 120,
            request_seconds: 120,
        },
        "{err:?}"
    );
}

#[test]
fn embedding_runtime_policy_rejects_fractional_programmatic_durations() {
    for (field, result) in [
        (
            PROXIIMA_EMBED_REQUEST_TIMEOUT_SECONDS,
            EmbeddingRuntimePolicy::new(
                Duration::from_millis(1_500),
                2,
                Duration::from_secs(1),
                Duration::from_secs(3),
            ),
        ),
        (
            PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS,
            EmbeddingRuntimePolicy::new(
                Duration::from_secs(1),
                2,
                Duration::from_millis(1_500),
                Duration::from_secs(3),
            ),
        ),
        (
            PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS,
            EmbeddingRuntimePolicy::new(
                Duration::from_secs(1),
                2,
                Duration::from_secs(1),
                Duration::from_millis(3_500),
            ),
        ),
    ] {
        assert!(
            matches!(
                result,
                Err(EmbeddingRuntimePolicyError::NonIntegralSeconds { field: actual })
                    if actual == field
            ),
            "fractional {field} must be rejected"
        );
    }
}

#[derive(Debug)]
struct HangingEmbedding;

#[async_trait]
impl EmbeddingClient for HangingEmbedding {
    async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
        std::future::pending().await
    }

    async fn embed_many(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        std::future::pending().await
    }

    fn batches_requests(&self) -> bool {
        true
    }

    fn model_id(&self) -> &'static str {
        "hanging"
    }

    fn dim(&self) -> usize {
        4
    }
}

#[tokio::test(start_paused = true)]
async fn request_timeout_bounds_single_and_batch_custom_client_calls() {
    let timeout = Duration::from_secs(1);
    for result in [
        embed_with_timeout(&HangingEmbedding, "one", timeout)
            .await
            .map(|_| ()),
        embed_many_with_timeout(&HangingEmbedding, &["one".to_owned()], timeout)
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(LlmError::Retryable { ref message, .. }) if message.contains("timed out")),
            "timeout must be a retryable embedding error: {result:?}"
        );
    }
}
