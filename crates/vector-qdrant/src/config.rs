use std::time::Duration;

use proxiima_core::{
    EndpointUrlError, EndpointUrlPolicy, EnvLookup, PlaintextHosts, ProcessEnv, Setting,
    validate_endpoint_url_for_hosts,
};

use crate::QdrantConfigError;
use crate::layout::CollectionPrefix;
use crate::settings::{
    PROXIIMA_QDRANT_API_KEY, PROXIIMA_QDRANT_COLLECTION_PREFIX, PROXIIMA_QDRANT_HNSW_EF,
    PROXIIMA_QDRANT_TIMEOUT_SECONDS, PROXIIMA_QDRANT_URL,
};

const DEFAULT_COLLECTION_PREFIX: &str = "proxiima";
const DEFAULT_TIMEOUT_SECONDS: u64 = proxiima_core::ledger!(Proxiima.Search.vectorRequestSeconds);
/// HNSW search breadth when unset: wide enough that the store's semantic
/// window is drawn from a graph walk several times its size.
const DEFAULT_HNSW_EF: u64 = 256;
const HNSW_EF_MIN: u64 = proxiima_core::ledger!(Proxiima.Search.hnswEfSearchMin);
const HNSW_EF_MAX: u64 = proxiima_core::ledger!(Proxiima.Search.hnswEfSearchMax);
/// The longest deadline a request, and a search's zero band, may get: an
/// hour, so every deadline the index sets from now is a time.
pub(crate) const MAX_TIMEOUT_SECONDS: u64 = 3600;

/// How the collections of a [`crate::QdrantVectorIndex`] come to be.
///
/// Every write and search checks its collection's shape and that each of
/// its shards is one active replica on the peer the index talks to,
/// whichever way it came to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentMode {
    /// A standalone Qdrant server: the index makes a space's collection on
    /// the first write to it. On a cluster of several peers, Qdrant would
    /// spread the shards of a collection made so across them, and the index
    /// would refuse it.
    Standalone,
    /// A Qdrant peer whose collections an operator makes: each space's
    /// collection under its name in the [`layout`](crate::layout), shaped
    /// as the index makes it in [`Self::Standalone`] mode, with every shard
    /// on that peer alone. The index makes no collection, and a write to a
    /// space without one fails as unavailable.
    PreProvisioned,
}

/// Where a [`crate::QdrantVectorIndex`] reaches Qdrant and how it searches.
///
/// [`Self::new`] and the readers check every value, so a configuration that
/// exists can be used. The endpoint is a root URL, its scheme, host and
/// port alone, which is all `Debug` shows of it beside the redacted API
/// key; an error names the setting, never its value.
///
/// ```compile_fail
/// let config = proxiima_vector_qdrant::QdrantVectorIndexConfig::new(
///     "http://127.0.0.1:6334",
///     &proxiima_core::PlaintextHosts::none(),
/// )
/// .unwrap();
/// let _ = config.api_key;
/// ```
#[derive(Clone)]
pub struct QdrantVectorIndexConfig {
    /// `scheme://host[:port]`, nothing more: gRPC calls every method at the
    /// root, so a path would be dropped and a request sent elsewhere than
    /// the URL said.
    pub(crate) url: String,
    pub(crate) api_key: Option<String>,
    pub(crate) collection_prefix: CollectionPrefix,
    pub(crate) timeout: Duration,
    pub(crate) hnsw_ef: u64,
    pub(crate) deployment: DeploymentMode,
}

impl std::fmt::Debug for QdrantVectorIndexConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QdrantVectorIndexConfig")
            .field("url", &self.url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("collection_prefix", &self.collection_prefix)
            .field("timeout", &self.timeout)
            .field("hnsw_ef", &self.hnsw_ef)
            .field("deployment", &self.deployment)
            .finish()
    }
}

impl QdrantVectorIndexConfig {
    /// Reach Qdrant's gRPC endpoint at `url` with the default prefix,
    /// deadline and search breadth, no API key, as a
    /// [`DeploymentMode::Standalone`] server.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when `url` is not a URL, carries credentials, a
    /// path other than `/`, a query or a fragment, or uses plaintext `http`
    /// to a host that is neither loopback nor in `plaintext_hosts`.
    pub fn new(url: &str, plaintext_hosts: &PlaintextHosts) -> Result<Self, QdrantConfigError> {
        Ok(Self {
            url: root_url(&PROXIIMA_QDRANT_URL, url, plaintext_hosts)?,
            api_key: None,
            collection_prefix: CollectionPrefix::new(DEFAULT_COLLECTION_PREFIX)?,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECONDS),
            hnsw_ef: DEFAULT_HNSW_EF,
            deployment: DeploymentMode::Standalone,
        })
    }

    /// Send `api_key` with every request.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when `api_key` is empty or holds anything but
    /// visible ASCII, which a gRPC header cannot carry. The error never
    /// holds the key.
    pub fn with_api_key(self, api_key: impl Into<String>) -> Result<Self, QdrantConfigError> {
        let api_key = api_key.into();
        if api_key.is_empty()
            || !api_key.bytes().all(|byte| byte.is_ascii_graphic())
            || tonic::metadata::AsciiMetadataValue::try_from(api_key.as_str()).is_err()
        {
            return Err(QdrantConfigError(format!(
                "{PROXIIMA_QDRANT_API_KEY} must be visible ASCII without spaces"
            )));
        }
        Ok(Self {
            api_key: Some(api_key),
            ..self
        })
    }

    /// Name every collection after `prefix`.
    #[must_use]
    pub fn with_collection_prefix(self, prefix: CollectionPrefix) -> Self {
        Self {
            collection_prefix: prefix,
            ..self
        }
    }

    /// Bound each request, and all of a search's zero band, by `timeout`.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when `timeout` is zero or longer than an hour.
    pub fn with_timeout(self, timeout: Duration) -> Result<Self, QdrantConfigError> {
        if timeout.is_zero() || timeout > Duration::from_secs(MAX_TIMEOUT_SECONDS) {
            return Err(QdrantConfigError(format!(
                "{PROXIIMA_QDRANT_TIMEOUT_SECONDS} must be 1 to {MAX_TIMEOUT_SECONDS} seconds"
            )));
        }
        Ok(Self { timeout, ..self })
    }

    /// Run against Qdrant deployed as `deployment` says.
    #[must_use]
    pub fn with_deployment_mode(self, deployment: DeploymentMode) -> Self {
        Self { deployment, ..self }
    }

    /// Search with HNSW breadth `hnsw_ef`.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when `hnsw_ef` is outside the admitted range.
    pub fn with_hnsw_ef(self, hnsw_ef: u64) -> Result<Self, QdrantConfigError> {
        if !(HNSW_EF_MIN..=HNSW_EF_MAX).contains(&hnsw_ef) {
            return Err(QdrantConfigError(format!(
                "{PROXIIMA_QDRANT_HNSW_EF} must be {HNSW_EF_MIN} to {HNSW_EF_MAX}"
            )));
        }
        Ok(Self { hnsw_ef, ..self })
    }

    /// Read the configuration from the process environment.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when `PROXIIMA_QDRANT_URL` is unset or a setting
    /// cannot be used.
    pub fn from_env() -> Result<Self, QdrantConfigError> {
        Self::from_lookup_source(&ProcessEnv)?
            .ok_or_else(|| QdrantConfigError(format!("missing {PROXIIMA_QDRANT_URL}")))
    }

    /// Read the configuration from an injected environment: `Ok(None)` when
    /// `PROXIIMA_QDRANT_URL` is unset.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when a setting cannot be used.
    pub fn from_lookup(
        lookup: &(impl Fn(&str) -> Option<String> + ?Sized),
    ) -> Result<Option<Self>, QdrantConfigError> {
        Self::from_lookup_source(lookup)
    }

    /// [`Self::from_lookup`] from a typed setting source.
    ///
    /// # Errors
    ///
    /// As [`Self::from_lookup`].
    pub fn from_lookup_source(
        lookup: &(impl EnvLookup + ?Sized),
    ) -> Result<Option<Self>, QdrantConfigError> {
        let Some(url) = PROXIIMA_QDRANT_URL.read_source(lookup) else {
            return Ok(None);
        };
        let plaintext_hosts = PlaintextHosts::from_lookup(lookup)
            .map_err(|_| QdrantConfigError("PROXIIMA_PLAINTEXT_HOSTS is not a host list".into()))?;
        let mut config = Self::new(&url, &plaintext_hosts)?;
        if let Some(api_key) = PROXIIMA_QDRANT_API_KEY.read_source(lookup) {
            config = config.with_api_key(api_key)?;
        }
        if let Some(prefix) = PROXIIMA_QDRANT_COLLECTION_PREFIX.read_source(lookup) {
            config = config.with_collection_prefix(
                CollectionPrefix::new(prefix)
                    .map_err(|error| setting_error(&PROXIIMA_QDRANT_COLLECTION_PREFIX, &error))?,
            );
        }
        if let Some(seconds) = read_u64(lookup, &PROXIIMA_QDRANT_TIMEOUT_SECONDS)? {
            config = config.with_timeout(Duration::from_secs(seconds))?;
        }
        if let Some(hnsw_ef) = read_u64(lookup, &PROXIIMA_QDRANT_HNSW_EF)? {
            config = config.with_hnsw_ef(hnsw_ef)?;
        }
        Ok(Some(config))
    }
}

fn read_u64(
    lookup: &(impl EnvLookup + ?Sized),
    key: &Setting,
) -> Result<Option<u64>, QdrantConfigError> {
    key.read_source(lookup)
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| QdrantConfigError(format!("{key} must be an unsigned integer")))
        })
        .transpose()
}

fn setting_error(key: &Setting, error: &QdrantConfigError) -> QdrantConfigError {
    QdrantConfigError(format!("{key}: {error}"))
}

/// `raw` as `scheme://host[:port]`, where it is a root URL the transport
/// policy admits.
fn root_url(
    key: &Setting,
    raw: &str,
    plaintext_hosts: &PlaintextHosts,
) -> Result<String, QdrantConfigError> {
    // Every message is fixed: the URL may hold a secret.
    let parsed =
        url::Url::parse(raw).map_err(|_| QdrantConfigError(format!("{key} is not a valid URL")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(QdrantConfigError(format!(
            "{key} must not carry credentials; set {PROXIIMA_QDRANT_API_KEY}"
        )));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(QdrantConfigError(format!(
            "{key} must not carry a query or a fragment"
        )));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(QdrantConfigError(format!(
            "{key} must be a root URL: gRPC sends every call to the root, never to a path"
        )));
    }
    // `Proxiima.Transport.outboundTransport`.
    validate_endpoint_url_for_hosts(raw, EndpointUrlPolicy::AllowLoopbackHttp, plaintext_hosts)
        .map_err(|error| match error {
            EndpointUrlError::InvalidUrl(_) => {
                QdrantConfigError(format!("{key} is not a valid URL"))
            }
            EndpointUrlError::InsecureTransport => QdrantConfigError(format!(
                "{key} must use https (plaintext http allowed only for loopback or a host named in PROXIIMA_PLAINTEXT_HOSTS)"
            )),
        })?;
    Ok(parsed.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, &str)]) -> Result<Option<QdrantVectorIndexConfig>, QdrantConfigError> {
        QdrantVectorIndexConfig::from_lookup(&proxiima_core::env_from_pairs(pairs))
    }

    #[test]
    fn no_url_is_no_index() {
        assert!(read(&[]).unwrap().is_none());
        assert!(read(&[("PROXIIMA_QDRANT_URL", "  ")]).unwrap().is_none());
    }

    #[test]
    fn every_setting_is_read_and_checked() {
        let config = read(&[
            ("PROXIIMA_QDRANT_URL", "https://qdrant.example:6334"),
            ("PROXIIMA_QDRANT_API_KEY", "key-material"),
            ("PROXIIMA_QDRANT_COLLECTION_PREFIX", "tenant-7"),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", "3"),
            ("PROXIIMA_QDRANT_HNSW_EF", "1000"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(config.url, "https://qdrant.example:6334");
        assert_eq!(config.api_key.as_deref(), Some("key-material"));
        assert_eq!(config.collection_prefix.as_str(), "tenant-7");
        assert_eq!(config.timeout, Duration::from_secs(3));
        assert_eq!(config.hnsw_ef, 1000);

        for (key, value) in [
            ("PROXIIMA_QDRANT_URL", "http://qdrant.example:6334"),
            ("PROXIIMA_QDRANT_URL", "not a url"),
            ("PROXIIMA_QDRANT_COLLECTION_PREFIX", "a_b"),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", "0"),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", "3601"),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", "18446744073709551615"),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", "soon"),
            ("PROXIIMA_QDRANT_HNSW_EF", "0"),
            ("PROXIIMA_QDRANT_HNSW_EF", "1001"),
        ] {
            let mut pairs = vec![("PROXIIMA_QDRANT_URL", "http://127.0.0.1:6334")];
            pairs.push((key, value));
            assert!(read(&pairs).is_err(), "{key}={value}");
        }
    }

    #[test]
    fn a_timeout_is_a_time_every_deadline_can_reach() {
        let config =
            QdrantVectorIndexConfig::new("http://127.0.0.1:6334", &PlaintextHosts::none()).unwrap();
        let most = Duration::from_secs(MAX_TIMEOUT_SECONDS);
        assert_eq!(config.clone().with_timeout(most).unwrap().timeout, most);
        let tick = Duration::from_millis(1);
        assert!(config.clone().with_timeout(tick).is_ok());
        for bad in [Duration::ZERO, most + tick, Duration::MAX] {
            assert!(config.clone().with_timeout(bad).is_err(), "{bad:?}");
        }
        let hour = read(&[
            ("PROXIIMA_QDRANT_URL", "http://127.0.0.1:6334"),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", "3600"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(hour.timeout, most);
    }

    #[test]
    fn an_index_makes_its_collections_unless_an_operator_does() {
        let config =
            QdrantVectorIndexConfig::new("http://127.0.0.1:6334", &PlaintextHosts::none()).unwrap();
        assert_eq!(config.deployment, DeploymentMode::Standalone);
        let config = config.with_deployment_mode(DeploymentMode::PreProvisioned);
        assert_eq!(config.deployment, DeploymentMode::PreProvisioned);
        assert!(format!("{config:?}").contains("deployment: PreProvisioned"));
    }

    #[test]
    fn a_named_plaintext_host_may_serve_qdrant() {
        let pairs = [
            ("PROXIIMA_QDRANT_URL", "http://qdrant:6334"),
            ("PROXIIMA_PLAINTEXT_HOSTS", "qdrant"),
        ];
        assert!(read(&pairs).unwrap().is_some());
    }

    const MARKER: &str = "synthetic-secret-marker";

    /// `error` and its `Debug` form, which must not hold the marker.
    fn hides_marker(error: &QdrantConfigError) {
        assert!(!error.to_string().contains(MARKER), "{error}");
        assert!(!format!("{error:?}").contains(MARKER), "{error:?}");
    }

    #[test]
    fn a_bad_api_key_is_refused_without_echoing_it() {
        for bad in [
            String::new(),
            " ".into(),
            format!("{MARKER}\nsuffix"),
            format!("{MARKER}\r\nx-injected: 1"),
            format!("{MARKER}\tsuffix"),
            format!("{MARKER} spaced"),
            format!("{MARKER}\u{7f}"),
            format!("{MARKER}ä"),
        ] {
            let error = read(&[
                ("PROXIIMA_QDRANT_URL", "http://127.0.0.1:6334"),
                ("PROXIIMA_QDRANT_API_KEY", &bad),
            ])
            .map(|config| config.map(|_| ()));
            // Blank values read as unset.
            if bad.trim().is_empty() {
                assert!(error.is_ok(), "{bad:?}");
                let built =
                    QdrantVectorIndexConfig::new("http://127.0.0.1:6334", &PlaintextHosts::none())
                        .unwrap()
                        .with_api_key(bad.clone());
                assert!(built.is_err(), "{bad:?}");
                continue;
            }
            let error = error.expect_err(&bad);
            hides_marker(&error);
        }
    }

    #[test]
    fn an_endpoint_url_never_carries_or_echoes_a_secret() {
        for bad in [
            format!("https://user:{MARKER}@qdrant.example:6334"),
            format!("https://{MARKER}@qdrant.example:6334"),
            format!("https://qdrant.example:6334/?api-key={MARKER}"),
            format!("https://qdrant.example:6334/#{MARKER}"),
            format!("https://qdrant.example:6334/{MARKER}"),
            format!("http://127.0.0.1:6334/{MARKER}/"),
            format!("http://qdrant.example:6334/{MARKER}"),
            format!("http://user:{MARKER}@qdrant.example:6334"),
            format!("not a url {MARKER}"),
        ] {
            let error = read(&[("PROXIIMA_QDRANT_URL", &bad)]).expect_err(&bad);
            hides_marker(&error);
        }
    }

    /// gRPC sends every call to the root, so the index reaches the root the
    /// URL names, and a URL with a path is refused rather than reached at
    /// another place than it says.
    #[test]
    fn an_endpoint_is_a_root_url() {
        for (url, root) in [
            ("http://127.0.0.1:6334", "http://127.0.0.1:6334"),
            ("http://127.0.0.1:6334/", "http://127.0.0.1:6334"),
            ("https://qdrant.example", "https://qdrant.example"),
            (
                "https://qdrant.example:6334/",
                "https://qdrant.example:6334",
            ),
        ] {
            let config = read(&[("PROXIIMA_QDRANT_URL", url)]).unwrap().unwrap();
            assert_eq!(config.url, root);
            assert!(format!("{config:?}").contains(&format!("url: {root:?}")));
        }
        for path in [
            "https://gateway.example/store-a",
            "https://gateway.example/store-a/",
            "http://127.0.0.1:6334//",
        ] {
            let error = read(&[("PROXIIMA_QDRANT_URL", path)]).expect_err(path);
            assert!(error.to_string().contains("root URL"), "{error}");
        }
    }

    #[test]
    fn a_bad_setting_is_named_without_its_value() {
        for (key, value) in [
            ("PROXIIMA_QDRANT_HNSW_EF", format!("{MARKER}-int")),
            ("PROXIIMA_QDRANT_HNSW_EF", "99999".to_owned()),
            ("PROXIIMA_QDRANT_TIMEOUT_SECONDS", format!("{MARKER}-int")),
            (
                "PROXIIMA_QDRANT_COLLECTION_PREFIX",
                format!("{MARKER}_prefix"),
            ),
            ("PROXIIMA_PLAINTEXT_HOSTS", format!("*.{MARKER}")),
        ] {
            let error = read(&[
                ("PROXIIMA_QDRANT_URL", "http://127.0.0.1:6334"),
                (key, &value),
            ])
            .expect_err(key);
            hides_marker(&error);
            assert!(!error.to_string().contains(&value), "{error}");
            assert!(error.to_string().contains(key), "{error}");
        }
    }

    #[test]
    fn the_api_key_never_reaches_debug_output() {
        let config = read(&[
            ("PROXIIMA_QDRANT_URL", "http://127.0.0.1:6334"),
            ("PROXIIMA_QDRANT_API_KEY", MARKER),
        ])
        .unwrap()
        .unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains(MARKER), "api key leaked into Debug output");
        assert!(
            debug.contains("[REDACTED]"),
            "expected redacted marker in Debug output"
        );
    }
}
