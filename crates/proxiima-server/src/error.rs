use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("non-loopback bind refused: {0}")]
    NonLoopbackBind(std::net::IpAddr),
    #[error("bind: {0}")]
    Bind(#[from] std::io::Error),
    #[error("storage: {0}")]
    Storage(#[from] proxiima_core::StorageError),
    #[error("registry: {0}")]
    Registry(#[from] proxiima_core::SpiiceRegistryError),
    #[error("migration: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("axum: {0}")]
    Axum(String),
    #[error("invalid origin: {0}")]
    InvalidOrigin(String),
    #[error("invalid host: {0}")]
    InvalidHost(String),
    #[error("invalid request-header allowlist entry {position}{}: {reason}", named(.name.as_ref()))]
    InvalidRequestHeader {
        /// 1-based position in the supplied list, blank entries counted.
        position: usize,
        /// The header name (or prefix) the entry parsed to, when it parsed one.
        name: Option<http::HeaderName>,
        reason: &'static str,
    },
}

fn named(name: Option<&http::HeaderName>) -> String {
    name.map_or_else(String::new, |name| format!(" (`{name}`)"))
}
