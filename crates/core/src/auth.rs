//! Credential material consumed by the host [`Authenticator`](crate::Authenticator).
//!
//! See docs/protocol.md §"Auth model".

#[derive(Clone, PartialEq, Eq)]
pub enum Credentials {
    /// Host token material, opaque to core; interpreted only by the
    /// host-provided `Authenticator`.
    Bearer(String),
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(***)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("authentication required")]
    AuthRequired,
    #[error("invalid credentials")]
    InvalidCredentials,
    /// A dependency needed to verify the credential or bind its owner is temporarily unavailable.
    #[error("authentication temporarily unavailable")]
    Unavailable,
}

impl From<crate::AccessError> for AuthError {
    fn from(error: crate::AccessError) -> Self {
        use crate::AccessError;

        match error {
            AccessError::Unavailable(_) => Self::Unavailable,
            AccessError::Resolution(_)
            | AccessError::InvalidRow(_)
            | AccessError::WriteExceedsRead
            | AccessError::DerivedOwnerOverride
            | AccessError::SubjectIsGroup(_) => Self::InvalidCredentials,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Credentials;

    #[test]
    fn bearer_debug_redacts_token_material() {
        let credentials = Credentials::Bearer("secret-token".to_string());
        assert_eq!(format!("{credentials:?}"), "Bearer(***)");
    }
}
