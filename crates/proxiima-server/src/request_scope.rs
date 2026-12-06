//! Request-scoped values on the served tool path.
//!
//! Two per-request inputs reach a tool through its service set, beside the
//! boot-built one:
//!
//! - [`RequestHeaders`]: the inbound headers a host allowlists
//!   ([`RequestHeaderAllowlist`], `PROXIIMA_REQUEST_HEADERS`), as opaque values.
//! - A [`SpiiceServices`] a host middleware placed in the request's
//!   extensions, merged onto the boot set with
//!   [`SpiiceServices::try_extend`] — the served-path twin of
//!   `BuiltProxiima::core_mcp_tools_with_request_services`.

use http::{HeaderMap, HeaderName};
use proxiima_core::{RequestHeaders, SpiiceServices, ToolError};

use crate::ServerError;

const CREDENTIAL_HEADERS: [&str; 3] = proxiima_core::ledger!(Proxiima.Transport.credentialHeaders);

/// Which inbound request headers the served path copies into
/// [`RequestHeaders`].
///
/// Each entry is a header name (`x-spiice-ticket`) or a prefix ending in `*`
/// (`x-spiice-env-*`). Matching is case-insensitive. Empty — the default —
/// copies nothing and publishes no [`RequestHeaders`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestHeaderAllowlist {
    exact: Vec<HeaderName>,
    prefixes: Vec<String>,
}

impl RequestHeaderAllowlist {
    /// Parse allowlist entries. Blank entries are skipped.
    ///
    /// # Errors
    ///
    /// [`ServerError::InvalidRequestHeader`] for an entry that is not a
    /// valid header name, a bare `*`, or an entry that names or prefixes a
    /// credential header (`authorization`, `proxy-authorization`, `cookie`).
    /// The error names the entry's position and, where one parsed, its
    /// normalized (lowercase) header name.
    pub fn parse<I, S>(entries: I) -> Result<Self, ServerError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowlist = Self::default();
        for (index, raw) in entries.into_iter().enumerate() {
            let position = index + 1;
            let entry = raw.as_ref().trim().to_ascii_lowercase();
            if entry.is_empty() {
                continue;
            }
            if let Some(prefix) = entry.strip_suffix('*') {
                let Ok(prefix_name) = HeaderName::from_bytes(prefix.as_bytes()) else {
                    return Err(invalid(
                        position,
                        None,
                        "a prefix must be a non-empty header name",
                    ));
                };
                if CREDENTIAL_HEADERS
                    .iter()
                    .any(|credential| credential.starts_with(prefix))
                {
                    return Err(invalid(
                        position,
                        Some(prefix_name),
                        "the prefix matches a credential header",
                    ));
                }
                if !allowlist.prefixes.contains(&prefix.to_owned()) {
                    allowlist.prefixes.push(prefix.to_owned());
                }
                continue;
            }
            let name = HeaderName::from_bytes(entry.as_bytes())
                .map_err(|_| invalid(position, None, "not a header name"))?;
            if CREDENTIAL_HEADERS.contains(&name.as_str()) {
                return Err(invalid(
                    position,
                    Some(name),
                    "credential headers never reach tools",
                ));
            }
            if !allowlist.exact.contains(&name) {
                allowlist.exact.push(name);
            }
        }
        Ok(allowlist)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.prefixes.is_empty()
    }

    /// Whether `name` is copied.
    #[must_use]
    pub fn allows(&self, name: &HeaderName) -> bool {
        self.exact.contains(name)
            || self
                .prefixes
                .iter()
                .any(|prefix| name.as_str().starts_with(prefix.as_str()))
    }

    /// Copy the allowlisted headers of one request. `None` when the
    /// allowlist is empty.
    ///
    /// # Errors
    ///
    /// [`ToolError::InvalidInput`] when an allowlisted header appears more
    /// than once (which copy a proxy appended is ambiguous) or its value is
    /// not visible ASCII.
    pub fn extract(&self, headers: &HeaderMap) -> Result<Option<RequestHeaders>, ToolError> {
        if self.is_empty() {
            return Ok(None);
        }
        let mut pairs = Vec::new();
        // `Proxiima.Transport.projectedHeader`.
        for name in headers.keys().filter(|name| self.allows(name)) {
            let mut values = headers.get_all(name).iter();
            let Some(value) = values.next() else {
                continue;
            };
            if values.next().is_some() {
                return Err(ToolError::InvalidInput(format!(
                    "request header `{name}` must appear at most once"
                )));
            }
            let value = value.to_str().map_err(|_| {
                ToolError::InvalidInput(format!("request header `{name}` must be visible ASCII"))
            })?;
            pairs.push((name.as_str(), value.to_owned()));
        }
        Ok(Some(RequestHeaders::from_pairs(pairs)))
    }
}

fn invalid(position: usize, name: Option<HeaderName>, reason: &'static str) -> ServerError {
    ServerError::InvalidRequestHeader {
        position,
        name,
        reason,
    }
}

/// The per-request service set: the host's request-extension bag plus the
/// allowlisted headers.
///
/// # Errors
///
/// As [`RequestHeaderAllowlist::extract`], and [`ToolError::Other`] when
/// the extension bag already carries a [`RequestHeaders`] — only the
/// allowlist may produce one.
pub(crate) fn request_services(
    allowlist: &RequestHeaderAllowlist,
    headers: &HeaderMap,
    extensions: &http::Extensions,
) -> Result<SpiiceServices, ToolError> {
    let mut services = extensions
        .get::<SpiiceServices>()
        .cloned()
        .unwrap_or_default();
    let forged = || {
        ToolError::Other(
            "request extensions carry RequestHeaders; only the header allowlist may".into(),
        )
    };
    // `Proxiima.Composition.maySupplyRequestHeaders`.
    if services.get::<RequestHeaders>().is_some() {
        return Err(forged());
    }
    if let Some(values) = allowlist.extract(headers)? {
        services.try_insert(values).map_err(|_| forged())?;
    }
    Ok(services)
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn copies_exact_and_prefixed_names_only() {
        let allowlist = RequestHeaderAllowlist::parse(["X-Spiice-Ticket", "x-spiice-env-*", " "])
            .expect("valid entries");
        let copied = allowlist
            .extract(&headers(&[
                ("x-spiice-ticket", "t1"),
                ("x-spiice-env-forgejo-base-url", "https://git.test"),
                ("x-other", "no"),
                ("authorization", "Bearer secret"),
            ]))
            .expect("well-formed")
            .expect("allowlist is non-empty");

        assert_eq!(copied.get("X-SPIICE-TICKET"), Some("t1"));
        assert_eq!(
            copied.get("x-spiice-env-forgejo-base-url"),
            Some("https://git.test")
        );
        assert_eq!(copied.len(), 2);
        assert_eq!(copied.get("authorization"), None);
    }

    #[test]
    fn an_empty_allowlist_publishes_nothing() {
        assert!(
            RequestHeaderAllowlist::default()
                .extract(&headers(&[("x-spiice-ticket", "t1")]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn credential_headers_cannot_be_allowlisted() {
        for entry in [
            "authorization",
            "Cookie",
            "proxy-authorization",
            "auth*",
            "*",
        ] {
            assert!(
                RequestHeaderAllowlist::parse([entry]).is_err(),
                "{entry} must be refused"
            );
        }
        assert!(RequestHeaderAllowlist::parse(["not a header"]).is_err());
    }

    #[test]
    fn a_refused_entry_is_named_by_position_and_normalized_header_name() {
        use std::error::Error as _;

        const NOT_A_NAME: &str = "invalid request-header allowlist entry 2: not a header name";
        const BAD_PREFIX: &str =
            "invalid request-header allowlist entry 2: a prefix must be a non-empty header name";
        let cases: [(&[&str], usize, Option<&str>, &str); 8] = [
            (&["x-ok", "ZQalpha zqbeta"], 2, None, NOT_A_NAME),
            (&["x-ok", "zqalpha\nzqbeta"], 2, None, NOT_A_NAME),
            (&["x-ok", "zqalpha=zqbeta*"], 2, None, BAD_PREFIX),
            (&["x-ok", "zqalpha\u{0}*"], 2, None, BAD_PREFIX),
            (&["x-ok", "*"], 2, None, BAD_PREFIX),
            (
                &["", "Cookie"],
                2,
                Some("cookie"),
                "invalid request-header allowlist entry 2 (`cookie`): credential headers never reach tools",
            ),
            (
                &["Auth*"],
                1,
                Some("auth"),
                "invalid request-header allowlist entry 1 (`auth`): the prefix matches a credential header",
            ),
            (
                &["x-ok", "Proxy-Authorization"],
                2,
                Some("proxy-authorization"),
                "invalid request-header allowlist entry 2 (`proxy-authorization`): credential headers never reach tools",
            ),
        ];
        for (entries, position, name, display) in cases {
            let err = RequestHeaderAllowlist::parse(entries).expect_err("refused entry");
            let ServerError::InvalidRequestHeader {
                position: got_position,
                name: got_name,
                ..
            } = &err
            else {
                panic!("{err:?}");
            };
            assert_eq!(*got_position, position, "{entries:?}");
            assert_eq!(
                got_name.as_ref().map(HeaderName::as_str),
                name,
                "{entries:?}"
            );
            assert_eq!(err.to_string(), display, "{entries:?}");
            assert!(err.source().is_none(), "{entries:?}");
            if name.is_none() {
                // Neither rendering holds the entry or any piece of it.
                let refused = entries[position - 1].to_ascii_lowercase();
                let shown = format!("{err} {err:?}").to_ascii_lowercase();
                let pieces = refused
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .filter(|piece| !piece.is_empty());
                for piece in std::iter::once(refused.as_str()).chain(pieces) {
                    assert!(!shown.contains(piece), "{piece:?} in {shown}");
                }
                assert!(!shown.contains('*'), "{shown}");
            }
        }
    }

    #[test]
    fn a_repeated_or_non_ascii_header_is_refused() {
        let allowlist = RequestHeaderAllowlist::parse(["x-spiice-ticket"]).unwrap();
        let err = allowlist
            .extract(&headers(&[
                ("x-spiice-ticket", "a"),
                ("x-spiice-ticket", "b"),
            ]))
            .unwrap_err();
        assert!(err.to_string().contains("at most once"), "{err}");

        let mut map = HeaderMap::new();
        map.insert(
            "x-spiice-ticket",
            HeaderValue::from_bytes(b"caf\xc3\xa9").unwrap(),
        );
        assert!(allowlist.extract(&map).is_err());
    }

    #[test]
    fn request_services_merges_the_extension_bag_and_the_headers() {
        #[derive(Debug)]
        struct Budget;
        let allowlist = RequestHeaderAllowlist::parse(["x-spiice-ticket"]).unwrap();
        let mut extensions = http::Extensions::new();
        extensions.insert(SpiiceServices::with(Budget));

        let services = request_services(
            &allowlist,
            &headers(&[("x-spiice-ticket", "t1")]),
            &extensions,
        )
        .expect("merge");
        assert!(services.get::<Budget>().is_some());
        assert_eq!(
            services
                .get::<RequestHeaders>()
                .unwrap()
                .get("x-spiice-ticket"),
            Some("t1")
        );

        let mut forged = http::Extensions::new();
        forged.insert(SpiiceServices::with(RequestHeaders::from_pairs([(
            "x-spiice-ticket",
            "forged",
        )])));
        assert!(
            request_services(&allowlist, &headers(&[("x-spiice-ticket", "t1")]), &forged).is_err()
        );
        assert!(
            request_services(
                &RequestHeaderAllowlist::default(),
                &HeaderMap::new(),
                &forged
            )
            .is_err(),
            "an empty allowlist does not make a forged value legitimate"
        );
    }
}
