//! OpenAI-compatible HTTP `EmbeddingClient` impls — the reference
//! embedding adapter a host injects into the substrate (see docs/configuration.md).
//! Proxiima ships no embedding client of its own; this crate is the
//! canonical one. [`RerankHttpClient`] is its counterpart for the second ranking
//! of a recall, which the same servers offer at `/rerank`.
//!
//! The embedding surface is intentionally minimal. No retries; failures bubble up
//! through typed input refusals (HTTP 413/422 or a local cap), configuration
//! faults (HTTP 401/403/404), and retryable failures with optional HTTP
//! status and Retry-After delay. An indexing call reads its HTTP 400 by one
//! sentinel probe: an input refusal when the sentinel embeds, a configuration
//! fault when the sentinel draws 400/401/403/404 too, retryable otherwise. A
//! search query's HTTP 400 is retryable. Error-body diagnostics are bounded
//! and best-effort; they never delay a known refusal. Client construction
//! returns `LlmError::Internal`.

use std::time::Duration;

use proxiima_core::embedding::LlmError;
use proxiima_core::net::{RootCertificates, build_endpoint_client};
use proxiima_core::{EndpointUrlPolicy, PlaintextHosts, validate_endpoint_url_for_hosts};

pub mod openai_compat;
mod rerank_http;

pub use openai_compat::*;
pub use rerank_http::RerankHttpClient;

/// What a server is asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Lane {
    Embeddings,
    Rerank,
}

impl Lane {
    /// As a message names it.
    const fn name(self) -> &'static str {
        match self {
            Self::Embeddings => "embedding",
            Self::Rerank => "rerank",
        }
    }

    /// The path under the base URL.
    const fn path(self) -> &'static str {
        match self {
            Self::Embeddings => "embeddings",
            Self::Rerank => "rerank",
        }
    }
}

pub(crate) fn build_client(
    lane: Lane,
    endpoint: &reqwest::Url,
    timeout: Duration,
) -> Result<reqwest::Client, LlmError> {
    build_http_client(lane, endpoint, || {
        reqwest::Client::builder().timeout(timeout)
    })
}

fn build_http_client(
    lane: Lane,
    endpoint: &reqwest::Url,
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, LlmError> {
    // A request carries memory content. Following a redirect
    // would resend it to a provider-selected endpoint, so redirects are
    // refused at the HTTP client boundary.
    let builder = || builder().redirect(reqwest::redirect::Policy::none());
    build_endpoint_client(lane.name(), endpoint.scheme(), |roots| match roots {
        RootCertificates::System => builder().build(),
        RootCertificates::Empty => builder().tls_certs_only([]).build(),
    })
    .map_err(|causes| {
        LlmError::Internal(format!(
            "{} client could not be built: {causes}; install root certificates",
            lane.name()
        ))
    })
}

/// Append to the path component, preserving provider query parameters.
/// Validate before constructing a client that may send credentials or input.
pub(crate) fn endpoint(
    lane: Lane,
    base_url: &str,
    plaintext_hosts: &PlaintextHosts,
) -> Result<reqwest::Url, LlmError> {
    validate_endpoint_url_for_hosts(
        base_url,
        EndpointUrlPolicy::AllowLoopbackHttp,
        plaintext_hosts,
    )
    .map_err(|error| {
        // With no host named the message is the one this lane always gave.
        let permitted = if plaintext_hosts.is_empty() {
            "loopback hosts"
        } else {
            "loopback hosts and hosts named in PROXIIMA_PLAINTEXT_HOSTS"
        };
        LlmError::Internal(format!(
            "invalid or insecure {} base_url: {error}; plaintext http is only \
             permitted for {permitted}",
            lane.name()
        ))
    })?;
    let mut url = reqwest::Url::parse(base_url).map_err(|error| {
        LlmError::Internal(format!("invalid {} base_url: {error}", lane.name()))
    })?;
    if url.fragment().is_some() {
        return Err(LlmError::Internal(format!(
            "{} base_url must not contain a fragment",
            lane.name()
        )));
    }
    url.set_path(&format!(
        "{}/{}",
        url.path().trim_end_matches('/'),
        lane.path()
    ));
    Ok(url)
}
