//! The `reqwest` side of [`build_endpoint_client`], for the clients of this
//! crate.

use proxiima_core::net::{RootCertificates, build_endpoint_client};

use crate::ProxiimaError;

/// The client `name` for `url`, from the settings `builder` makes. A refusal
/// ends with `way_out`: what the operator does about it.
pub(crate) fn endpoint_client(
    name: &str,
    url: &reqwest::Url,
    way_out: &str,
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, ProxiimaError> {
    build_endpoint_client(name, url.scheme(), |roots| match roots {
        RootCertificates::System => builder().build(),
        RootCertificates::Empty => builder().tls_certs_only([]).build(),
    })
    .map_err(|causes| {
        ProxiimaError::Config(format!(
            "{name} client could not be built: {causes}; {way_out}"
        ))
    })
}

#[cfg(test)]
#[path = "http_client_tests.rs"]
mod tests;
