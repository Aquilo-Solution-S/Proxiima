//! Facade settings and renderers for the operator table and help.

use proxiima_core::Setting;

crate::settings! {
    DATABASE_URL: Url {
        purpose: "serving database connection",
        when_needed: "required for migrate, boot and maintenance",
    }
    PROXIIMA_PLATFORM_DATABASE_URL: Url {
        purpose: "platform database connection",
        when_needed: "required for migrate, boot and maintenance",
    }
    PROXIIMA_MIGRATION_DATABASE_URL: Url {
        purpose: "direct/session-mode connection of the migrate step and of schema validation at boot and maintenance; same role and database as `PROXIIMA_PLATFORM_DATABASE_URL`, which serves both when this is unset",
        when_needed: "platform URL behind a transaction-mode pooler ([behind a connection pooler](operate.md#behind-a-connection-pooler))",
    }
    PROXIIMA_STORE_NUMBER: Integer {
        purpose: "immutable host-assigned store number, 0 to 65535, persisted by the migrate step and checked by every boot",
        when_needed: "required for migrate, boot and maintenance",
    }
    PROXIIMA_MISSING_MIGRATION_POLICY: Choice {
        purpose: "missing-version policy: `reject` or `allow`",
        when_needed: "releases intentionally share a database",
        default: "reject",
    }
    PROXIIMA_RUNTIME_GRANTS: Boolean {
        purpose: "runtime grants of the migrate step; serving never grants",
        when_needed: "owner-RLS deployment",
        default: "false",
    }
    PROXIIMA_MCP_BIND: SocketAddress {
        purpose: "MCP listener address; unset leaves facade hosts without a listener and the canonical host uses its loopback default",
        when_needed: "serving MCP",
    }
    PROXIIMA_EXPOSE_NETWORK: Boolean {
        purpose: "non-loopback exposure gate",
        when_needed: "public listener",
        default: "false",
    }
    PROXIIMA_REST_ENABLED: Boolean {
        purpose: "REST projection switch",
        when_needed: "serving `/v1`",
        default: "false",
    }
    PROXIIMA_ALLOWED_ORIGINS: List {
        purpose: "CORS origin allowlist (no port = any port; an explicit port also matches a browser Origin that omits it when it is the scheme default, HTTP 80 or HTTPS 443)",
        when_needed: "browser clients",
    }
    PROXIIMA_ALLOWED_HOSTS: List {
        purpose: "Host allowlist; when unset, the host of `PROXIIMA_PUBLIC_URL` and the allowed origins; loopback is always allowed",
        when_needed: "non-loopback listener",
    }
    PROXIIMA_STREAM_MAX_LIFETIME: Seconds {
        purpose: "authenticated stream lifetime",
        when_needed: "long-lived MCP streams",
        default: "3600",
    }
    PROXIIMA_REQUEST_HEADERS: List {
        purpose: "forwarded request-header names",
        when_needed: "tools need selected headers",
    }
    PROXIIMA_FORWARDER_SUBJECTS: List {
        purpose: "logins (`sub`) of the issuer that act for the owner their token claims; set with `PROXIIMA_FORWARDER_ROLE` and `PROXIIMA_OIDC_ISSUER`. They sign in without standing in `PROXIIMA_OIDC_ALLOWED_SUBJECTS`",
        when_needed: "forwarded owner access",
    }
    PROXIIMA_FORWARDER_ROLE: Choice {
        purpose: "non-managing forwarding ceiling: `viewer`, `ingest` or `editor`",
        when_needed: "forwarded owner access",
    }
    PROXIIMA_HEALTH_ENDPOINTS: Boolean {
        purpose: "health route switch",
        when_needed: "probes need HTTP health",
        default: "false",
    }
    PROXIIMA_MAX_REQUEST_BODY_BYTES: Integer {
        purpose: concat!("request body ceiling in bytes, at least ", proxiima_core::ledger!(Proxiima.Transport.minBodyBytes)),
        when_needed: "listener sizing",
        default: "4194304",
    }
    PROXIIMA_MCP_SSE_KEEP_ALIVE_SECS: Seconds {
        purpose: "SSE ping interval; `0` sends none",
        when_needed: "proxy idle timeout",
        default: "15",
    }
    PROXIIMA_MCP_SESSION_IDLE_SECS: Seconds {
        purpose: "session idle timeout; `0` turns it off",
        when_needed: "session serving",
        default: "300",
    }
    PROXIIMA_MCP_SSE_RETRY_SECS: Seconds {
        purpose: "SSE retry hint; `0` sends none",
        when_needed: "client reconnect tuning",
        default: "3",
    }
    PROXIIMA_MCP_SESSIONS: Boolean {
        purpose: "server-side session switch",
        when_needed: "stateful MCP clients",
        default: "true",
    }
    PROXIIMA_MCP_JSON_RESPONSE: Boolean {
        purpose: "JSON response switch",
        when_needed: "stateless MCP clients",
        default: "false",
    }
    PROXIIMA_PUBLIC_URL: Url {
        purpose: "public OAuth URL: `http` or `https`, with a host and no credentials, query or fragment",
        when_needed: "OIDC/public serving",
    }
    PROXIIMA_OIDC_ISSUER: Url {
        purpose: "turns on OIDC authentication when code supplies no authenticator. Requires `PROXIIMA_OIDC_AUDIENCE`, `PROXIIMA_PUBLIC_URL` and who may sign in: `PROXIIMA_OIDC_ALLOWED_SUBJECTS` or `PROXIIMA_FORWARDER_SUBJECTS`",
        when_needed: "OIDC serving",
    }
    PROXIIMA_OIDC_AUDIENCE: Text {
        purpose: "token audience: this resource server, never an OAuth client id",
        when_needed: "OIDC serving",
    }
    PROXIIMA_OIDC_REQUIRE_ACCESS_TOKEN_TYP: Boolean {
        purpose: concat!(
            "require JWT `typ` `",
            proxiima_core::ledger!(Proxiima.Authentication.shortAccessTokenType),
            "` or `",
            proxiima_core::ledger!(Proxiima.Authentication.fullAccessTokenType),
            "`; off, an absent `typ` or `",
            proxiima_core::ledger!(Proxiima.Authentication.genericTokenType),
            "` also passes and any other is refused"
        ),
        when_needed: "whenever the issuer sends RFC 9068 access tokens",
        default: "false",
    }
    PROXIIMA_OIDC_JWKS_URI: Url {
        purpose: "explicit JWKS endpoint; discovered from the issuer when unset",
        when_needed: "pinned discovery override",
    }
    PROXIIMA_OIDC_JWKS_JSON: Json {
        purpose: "pinned JWKS document; nothing is fetched from the issuer; excludes `PROXIIMA_OIDC_JWKS_URI`",
        when_needed: "issuer network unavailable",
    }
    PROXIIMA_OIDC_HTTP_TIMEOUT_SECONDS: Seconds {
        purpose: concat!("OIDC discovery and JWKS request timeout, 1 to ", proxiima_core::ledger!(Proxiima.Authentication.maxKeyRequestSeconds), " seconds"),
        when_needed: "tune issuer requests",
        default: "10",
    }
    PROXIIMA_OIDC_ALLOWED_SUBJECTS: List {
        purpose: "logins (`sub`) that may sign in, or `*` alone for everyone the issuer signs in. A login that holds a comma cannot stand here; a host names it in Rust, in `AllowedSubjects::Only`",
        when_needed: "OIDC serving to people",
    }
    PROXIIMA_PUBLICATION_SOURCE: Text {
        purpose: "`CloudEvent` source identity: an absolute URI or URN",
        when_needed: "listenable Fact publication",
    }
    PROXIIMA_OUTBOX_MAX_PENDING: Integer {
        purpose: "pending outbox ceiling, at least 1",
        when_needed: "outbox backpressure tuning",
        default: "100000",
    }
    PROXIIMA_OUTBOX_MAX_PAYLOAD_BYTES: Integer {
        purpose: "captured payload ceiling in bytes, at least 1",
        when_needed: "outbox export sizing",
        default: "524288",
    }
    PROXIIMA_OUTBOX_PUBLISHED_RETENTION_SECS: Seconds {
        purpose: "published-record retention, at least 60 seconds; `0` keeps published records forever",
        when_needed: "reclaim delivered records",
        default: "604800",
    }
    PROXIIMA_OUTBOX_HTTP_URL: Url {
        purpose: "HTTP outbox receiver: `https`, or `http` to loopback or a host in `PROXIIMA_PLAINTEXT_HOSTS`",
        when_needed: "HTTP delivery",
    }
    PROXIIMA_OUTBOX_HTTP_TOKEN_FILE: Path {
        purpose: "HTTP bearer token file, re-read on every delivery",
        when_needed: "authenticated HTTP delivery",
    }
    PROXIIMA_OUTBOX_HTTP_CA_FILE: Path {
        purpose: "HTTP CA bundle (PEM); when set, the only trusted roots",
        when_needed: "private receiver CA",
    }
    PROXIIMA_OBJECT_PURGE_INTERVAL_SECS: Seconds {
        purpose: "object-purge drain cadence; `0` turns it off",
        when_needed: "in-process expired-upload sweep and purge drain",
        default: "60",
    }
}

/// The facade, core, Postgres, and object-store settings in table order.
pub fn all() -> impl Iterator<Item = &'static Setting> {
    // `Proxiima.Configuration.documentationSources`
    SETTINGS
        .iter()
        .chain(proxiima_core::env::SETTINGS)
        .chain(proxiima_storage_pg::settings::SETTINGS)
        .chain(proxiima_blob_s3::settings::SETTINGS)
}

/// `rows` as the operator's Markdown table, one row per setting, in order:
/// `Setting | Purpose | When needed | Type | Default`.
///
/// ```
/// let table = proxiima::settings::markdown_table(proxiima::settings::all());
/// assert!(table.starts_with("| Setting | Purpose | When needed | Type | Default |\n"));
/// assert!(table.contains("\n| PROXIIMA_STORE_NUMBER | "));
/// ```
pub fn markdown_table<'a>(rows: impl IntoIterator<Item = &'a Setting>) -> String {
    let header = "| Setting | Purpose | When needed | Type | Default |\n|---|---|---|---|---|\n";
    let body = rows.into_iter().map(|row| {
        let default = row
            .default()
            .map(|value| format!("`{value}`"))
            .unwrap_or_default();
        format!(
            "| {} | {} | {} | {} | {default} |\n",
            row.name(),
            row.purpose(),
            row.when_needed(),
            row.kind().label(),
        )
    });
    std::iter::once(header.to_owned()).chain(body).collect()
}

/// `rows` as terminal text, in order: the name, kind and default on one
/// line, then the purpose and when the setting is needed, indented below.
///
/// ```
/// proxiima::settings! {
///     EXAMPLE_MODE: Text {
///         purpose: "example mode",
///         when_needed: "never",
///         default: "fast",
///     }
///     EXAMPLE_PATH: Path {
///         purpose: "example path",
///         when_needed: "always",
///     }
/// }
///
/// let expected = "  EXAMPLE_MODE  [text]  default: fast
///       example mode
///       Needed: never
///   EXAMPLE_PATH  [file path]
///       example path
///       Needed: always
/// ";
/// assert_eq!(proxiima::settings::plain_text(SETTINGS), expected);
/// ```
pub fn plain_text<'a>(rows: impl IntoIterator<Item = &'a Setting>) -> String {
    use std::fmt::Write as _;

    let mut text = String::new();
    for row in rows {
        let default = row
            .default()
            .map(|value| format!("  default: {value}"))
            .unwrap_or_default();
        let _ = write!(
            text,
            "  {}  [{}]{default}\n      {}\n      Needed: {}\n",
            row.name(),
            row.kind().label(),
            row.purpose(),
            row.when_needed(),
        );
    }
    text
}

/// Warn once for each undeclared `PROXIIMA_*` variable name while allowing startup.
///
/// Warnings include names only. A host may define names of its own and
/// pass them here to mark them as declared
/// (`Proxiima.Configuration.warnForName`).
pub fn warn_unknown_env<'a>(host: impl IntoIterator<Item = &'a Setting>) {
    let names: Vec<String> = std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    let mut declared: Vec<&Setting> = all().collect();
    declared.extend(host);
    // `Proxiima.Configuration.warnForName`
    for name in unknown_names(names.iter().map(String::as_str), &declared) {
        tracing::warn!(
            variable = name,
            "environment variable {name} starts with PROXIIMA_ but is not a declared setting; it is ignored"
        );
    }
}

/// The `PROXIIMA_*` names among `names` that no row of `declared` names.
fn unknown_names<'n>(
    names: impl IntoIterator<Item = &'n str>,
    declared: &[&Setting],
) -> Vec<&'n str> {
    names
        .into_iter()
        .filter(|name| name.starts_with("PROXIIMA_"))
        .filter(|name| !declared.iter().any(|setting| setting.name() == *name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{all, unknown_names};

    #[test]
    fn unknown_names_match_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            inputs: [String; 1],
            out: bool,
        }

        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json")).unwrap();
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Configuration.warnForName"].clone()).unwrap();
        let declared: Vec<_> = all().collect();
        assert_eq!(rows.len(), 3);
        for Vector {
            inputs: [class],
            out,
        } in rows
        {
            let names: &[&str] = match class.as_str() {
                "declared" => &["PROXIIMA_STORE_NUMBER", "DATABASE_URL"],
                "unknownProductName" => &["PROXIIMA_STORE_NUMBR"],
                "unrelated" => &["PATH", "XPROXIIMA_STORE_NUMBER"],
                other => panic!("unknown environment name class: {other}"),
            };
            let expected = if out { names } else { &[] };
            assert_eq!(
                unknown_names(names.iter().copied(), &declared),
                expected,
                "{class}"
            );
        }
    }

    #[test]
    fn every_declared_name_is_declared_once() {
        let mut names: Vec<_> = all().map(proxiima_core::Setting::name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "a setting is declared in two crates");
    }
}

#[cfg(test)]
mod migration_tests {
    use super::PROXIIMA_MISSING_MIGRATION_POLICY;
    use crate::{MissingMigrationPolicy, missing_migration_policy_from_lookup};

    #[test]
    fn missing_version_default_agrees_with_the_ledger() {
        let declared = PROXIIMA_MISSING_MIGRATION_POLICY.default();
        let expected: &str = proxiima_core::ledger!(Proxiima.Migrations.missingVersionDefault);
        assert_eq!(declared, Some(expected));
        let pairs = [(PROXIIMA_MISSING_MIGRATION_POLICY.name(), expected)];
        let lookup = proxiima_core::env_from_pairs(&pairs);
        assert_eq!(
            missing_migration_policy_from_lookup(&lookup).expect("declared policy parses"),
            Some(MissingMigrationPolicy::default())
        );
    }
}
