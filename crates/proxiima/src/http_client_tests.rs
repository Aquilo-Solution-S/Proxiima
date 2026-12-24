//! What every HTTP client of the facade does with root certificates and with
//! a failed request.

use std::sync::{Arc, Mutex};

use proxiima_core::embedding::EmbeddingRouter;
use proxiima_core::storage_ports::VectorIndex;
#[cfg(target_os = "linux")]
use proxiima_core::test_fixtures::without_root_certificates;
use proxiima_core::{
    EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace, GoalId, OwnerId, PlaintextHosts, SpaceVector,
};
use tracing_subscriber::prelude::*;

use crate::ProxiimaError;
use crate::embedding_router_http::{EmbeddingRouterClient, EmbeddingRouterConfig};
use crate::outbox_http::HttpIntake;
use crate::outbox_http::tests::{Ca, Receiver};
use crate::vector_index_http::{VectorIndexClient, VectorIndexToken};

fn vector_index(url: &str) -> Result<VectorIndexClient, ProxiimaError> {
    let token = VectorIndexToken::new("t".repeat(64)).expect("token");
    VectorIndexClient::new(url, 0, &PlaintextHosts::none(), token)
}

fn router(url: &str) -> Result<EmbeddingRouterClient, ProxiimaError> {
    EmbeddingRouterClient::new(EmbeddingRouterConfig::new(url, None))
}

/// The events at warning level or above that `body` logs, each as its
/// `field=value` pairs.
fn warnings(body: impl FnOnce()) -> Vec<String> {
    #[derive(Clone, Default)]
    struct Warnings(Arc<Mutex<Vec<String>>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Fields(String);
            impl tracing::field::Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write as _;
                    write!(&mut self.0, "{}={value:?} ", field.name()).expect("string write");
                }
            }
            if *event.metadata().level() <= tracing::Level::WARN {
                let mut fields = Fields(String::new());
                event.record(&mut fields);
                self.0.lock().expect("log").push(fields.0);
            }
        }
    }
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    tracing::subscriber::with_default(subscriber, body);
    warnings.0.lock().expect("log").clone()
}

#[cfg(target_os = "linux")]
const SECRET_URL: &str = "https://user:hunter2@localhost/base?key=sesame";

fn assert_no_secret(text: &str) {
    assert!(!text.contains("hunter2"), "{text}");
    assert!(!text.contains("sesame"), "{text}");
}

#[cfg(target_os = "linux")]
fn assert_refused_without_roots(error: &ProxiimaError) {
    let error = error.to_string();
    assert!(error.contains("No CA certificates"), "{error}");
    assert!(error.contains("install root certificates"), "{error}");
    assert_no_secret(&error);
}

/// `lines` is one warning per client in `clients`, in that order.
#[cfg(target_os = "linux")]
fn assert_warned(lines: &[String], clients: &[&str]) {
    assert_eq!(lines.len(), clients.len(), "{lines:#?}");
    for (line, client) in lines.iter().zip(clients) {
        assert!(line.contains(&format!("client=\"{client}\"")), "{line}");
        assert!(line.contains("No CA certificates"), "{line}");
        assert_no_secret(line);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn without_root_certificates_an_https_vector_index_is_refused_with_the_cause() {
    without_root_certificates(
        module_path!(),
        "without_root_certificates_an_https_vector_index_is_refused_with_the_cause",
        || {
            assert_refused_without_roots(&vector_index(SECRET_URL).expect_err("no roots"));
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn without_root_certificates_an_https_embedding_router_is_refused_with_the_cause() {
    without_root_certificates(
        module_path!(),
        "without_root_certificates_an_https_embedding_router_is_refused_with_the_cause",
        || {
            assert_refused_without_roots(&router(SECRET_URL).expect_err("no roots"));
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn without_root_certificates_an_http_vector_index_starts_and_says_so_once() {
    without_root_certificates(
        module_path!(),
        "without_root_certificates_an_http_vector_index_starts_and_says_so_once",
        || {
            let lines = warnings(|| {
                vector_index("http://user:hunter2@127.0.0.1:9090/base?key=sesame")
                    .expect("plaintext needs no certificate");
            });
            assert_warned(&lines, &["vector index"]);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn without_root_certificates_an_http_embedding_router_starts_and_says_so_once() {
    without_root_certificates(
        module_path!(),
        "without_root_certificates_an_http_embedding_router_starts_and_says_so_once",
        || {
            let lines = warnings(|| {
                router("http://user:hunter2@127.0.0.1:9090/base?key=sesame")
                    .expect("plaintext needs no certificate");
            });
            // The router asks for routes with one client and embeds with another.
            assert_warned(&lines, &["embedding router", "embedding"]);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn without_root_certificates_an_http_outbox_says_so_once() {
    without_root_certificates(
        module_path!(),
        "without_root_certificates_an_http_outbox_says_so_once",
        || {
            let lines = warnings(|| {
                HttpIntake::new(
                    "http://user:hunter2@127.0.0.1:9090/events?key=sesame",
                    None,
                    None,
                    &PlaintextHosts::none(),
                )
                .expect("plaintext needs no certificate");
            });
            assert_warned(&lines, &["outbox HTTP"]);
        },
    );
}

#[test]
fn with_root_certificates_no_client_warns() {
    let url = "http://127.0.0.1:9090/base";
    let lines = warnings(|| {
        vector_index(url).expect("vector index");
        router(url).expect("router");
        HttpIntake::new(url, None, None, &PlaintextHosts::none()).expect("outbox");
        // Shows that a warning would have been captured.
        tracing::warn!("control");
    });
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains("control"), "{lines:#?}");
}

/// A server whose certificate the client does not trust, at a URL with a
/// credential.
async fn untrusted_server() -> (Receiver, String) {
    let receiver = Receiver::start(&Ca::new(), &[]).await;
    let url = receiver.url.replace("https://", "https://user:hunter2@") + "?key=sesame";
    (receiver, url)
}

fn assert_names_the_certificate(error: &str) {
    assert!(error.contains("invalid peer certificate"), "{error}");
    assert_no_secret(error);
}

#[tokio::test]
async fn a_failed_vector_index_request_names_the_cause() {
    let (_receiver, url) = untrusted_server().await;
    let index = vector_index(&url).expect("vector index");

    let read = index.entries(None, 1).await.expect_err("untrusted index");
    assert_names_the_certificate(&read.to_string());
    // A put reports its failure on a path of its own.
    let space = EmbeddingSpace::new("wire", EmbeddingDim::D384);
    let vector = SpaceVector::new(space, vec![0.0; 384]).expect("vector");
    let goal = EmbeddableEntityRef::Goal(GoalId::new(uuid::Uuid::from_u128(2)));
    let owner = OwnerId::new(uuid::Uuid::from_u128(1));
    let write = index
        .put(goal, owner, 1, 1, true, &[vector])
        .await
        .expect_err("untrusted index");
    assert_names_the_certificate(&write.to_string());
}

#[tokio::test]
async fn a_failed_route_lookup_names_the_cause() {
    let (_receiver, url) = untrusted_server().await;
    let router = router(&url).expect("router");

    let error = router
        .route(&OwnerId::new(uuid::Uuid::from_u128(1)))
        .await
        .expect_err("untrusted gateway");
    assert_names_the_certificate(&error.to_string());
}
