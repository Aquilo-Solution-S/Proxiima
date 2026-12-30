//! Generic OIDC bearer-JWT host authenticator for Proxiima.
//!
//! Validates a Zitadel/OIDC access token (signature via JWKS with RSA,
//! P-256 or Ed25519 keys, `iss`/`aud`/`exp`, [`AllowedSubjects`] and
//! [`AuthorizedPartyPolicy`] per binding). [`OidcTokenValidator`] is the
//! validation-only boundary; [`OidcAuthenticator`] composes it with the ID
//! every login has ([`proxiima_core::UserId::of_login`]) and the roles an
//! `OwnerAccessPort` resolves for it. [`OidcBindingSet`] composes several validated `(issuer, audience)` bindings into one
//! fail-closed [`proxiima_core::Authenticator`].

mod authenticator;
mod authorized_party;
mod binding_set;
mod config;
mod keys;

pub use authenticator::{
    OidcAuthenticator, OidcRejection, OidcTokenValidator, ValidatedOidcClaims, ValidatedOidcToken,
};
pub use authorized_party::{AuthorizedPartyPolicy, AuthorizedPartyPolicyError};
pub use binding_set::{
    OidcBinding, OidcBindingRoute, OidcBindingSet, OidcBindingSetError, OidcClaimMap,
    OidcRoleShape, OidcRoleShaper,
};
pub use config::{AllowedSubjects, OidcAuthConfig, OidcConfigError, validate_issuer_url};
pub use keys::{
    DEFAULT_HTTP_REQUEST_TIMEOUT, HttpJwksResolver, KeyError, KeyResolver,
    MAX_HTTP_REQUEST_TIMEOUT, StaticJwksResolver,
};
