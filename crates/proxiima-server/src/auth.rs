//! MCP edge authentication: typed wire-token dispatch onto the core
//! authz contracts. Bearer credentials are interpreted by the host authenticator.

use std::sync::Arc;

use proxiima_core::{
    AuthError, AuthProvenance, Authenticator, AuthzContext, Credentials, ForwardedBinding,
    OwnerAccessPort, OwnerId, ServedSurface, authenticate,
};

/// Per-request MCP auth context injected by the edge middleware.
/// `authz` is the core authorization currency; `owner` is the
/// MCP-session specific the tool host needs.
///
/// There is no model-id slot here. Trusted model provenance lives on
/// `authz` ([`AuthzContext::trusted_model_id`]) because that is the value
/// an authenticator produced; a second, edge-local copy could only ever
/// disagree with it.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub owner: OwnerId,
    pub authz: AuthzContext,
}

impl AuthContext {
    #[must_use]
    fn bound(authz: AuthzContext, owner: OwnerId) -> Self {
        Self { owner, authz }
    }
}

/// A verified forwarded credential for an owner the store does not hold. It
/// holds no owner role, and the stock host hands it to the owner erase and
/// content routes alone (`Proxiima.Authentication.ownerEraseForwardingChecks`). It has no
/// conversion into an [`AuthContext`]:
///
/// ```compile_fail
/// fn act(caller: proxiima_server::UnregisteredOwner) -> proxiima_server::AuthContext {
///     caller.into()
/// }
/// ```
#[derive(Debug, Clone)]
pub struct UnregisteredOwner {
    owner: OwnerId,
    authz: AuthzContext,
}

impl UnregisteredOwner {
    /// The owner the credential names and the request selected.
    #[must_use]
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// The verified credential, with no owner role.
    #[must_use]
    pub const fn authz(&self) -> &AuthzContext {
        &self.authz
    }
}

/// The caller of the owner erase and content routes, the routes that also take
/// a verified forwarded credential for an owner the store does not hold.
#[derive(Debug, Clone)]
pub enum EraseCaller {
    /// A request bound to its owner, as every other route takes it.
    Bound(AuthContext),
    /// A verified forwarded credential for an unregistered owner.
    Unregistered(UnregisteredOwner),
}

impl EraseCaller {
    /// The owner the request is bound to.
    #[must_use]
    pub const fn owner(&self) -> OwnerId {
        match self {
            Self::Bound(auth) => auth.owner,
            Self::Unregistered(caller) => caller.owner,
        }
    }

    /// The caller's authorization context and verified claims.
    #[must_use]
    pub const fn authz(&self) -> &AuthzContext {
        match self {
            Self::Bound(auth) => &auth.authz,
            Self::Unregistered(caller) => &caller.authz,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedAuth {
    authz: AuthzContext,
}

impl ResolvedAuth {
    /// The authenticated principal that owns transport-session continuity.
    pub(crate) fn principal(&self) -> OwnerId {
        self.authz.principal()
    }

    /// The owner the host named for a request that selects none.
    pub(crate) const fn default_owner(&self) -> Option<OwnerId> {
        self.authz.default_owner()
    }

    /// The mandatory owner carried by a verified forwarding credential.
    pub(crate) fn verified_forwarded_owner(&self) -> Option<OwnerId> {
        self.authz.verified_forwarded_owner()
    }

    /// The verified authorization context and claims before owner binding.
    pub(crate) const fn authz(&self) -> &AuthzContext {
        &self.authz
    }
}

/// Edge resolver replacing the probe-by-UUID auth store. Composition
/// decides whether a host authenticator exists.
pub struct EdgeAuth {
    host: Option<Arc<dyn Authenticator>>,
    owner_access: Option<Arc<dyn OwnerAccessPort>>,
    served_surface: ServedSurface,
}

impl std::fmt::Debug for EdgeAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeAuth")
            .field("host_path", &self.host.is_some())
            .field("per_owner_resolution", &self.owner_access.is_some())
            .finish_non_exhaustive()
    }
}

impl EdgeAuth {
    /// Headless composition. No local bearer tokens are accepted.
    #[must_use]
    pub fn headless() -> Self {
        Self {
            host: None,
            owner_access: None,
            served_surface: ServedSurface::All,
        }
    }

    /// Restrict the deployment surface independently of each caller's exact
    /// scope. Registered reads remain served without granting caller keys.
    #[must_use]
    pub fn with_served_surface(mut self, served_surface: ServedSurface) -> Self {
        self.served_surface = match self.served_surface {
            ServedSurface::All => served_surface,
            current @ ServedSurface::Palette(_) => current.intersect(&served_surface),
        };
        self
    }

    /// Attach the host authenticator for bearer credentials.
    /// Host output must carry `AuthProvenance::HostBearer`; owner binding is
    /// validated separately against the resolved role set.
    #[must_use]
    pub fn with_host(mut self, authenticator: Arc<dyn Authenticator>) -> Self {
        self.host = Some(authenticator);
        self
    }

    /// Attach host policy for ordinary on-demand Group roles and verified
    /// forwarding claims. A configured forwarder must carry a verified
    /// claim even when its eager role map already contains the selection.
    #[must_use]
    pub fn with_owner_access(mut self, owner_access: Arc<dyn OwnerAccessPort>) -> Self {
        self.owner_access = Some(owner_access);
        self
    }

    /// Authenticate a bearer and bind it to its selected owner.
    ///
    /// # Errors
    ///
    /// Returns the host authentication error or the selected owner's binding error.
    pub async fn resolve(
        &self,
        raw_bearer: &str,
        owner: OwnerId,
    ) -> Result<AuthContext, AuthError> {
        let resolved = self.resolve_unbound(raw_bearer.to_owned()).await?;
        self.bind_to_owner(resolved, owner).await
    }

    /// Bind an authenticated request to its selected default owner. Verified
    /// forwarding claims use only their configured policy role; neither an
    /// eager role nor an ordinary membership can bypass that binding.
    /// Ordinary subjects retain eager and on-demand Group resolution.
    pub(crate) async fn bind_to_owner(
        &self,
        resolved: ResolvedAuth,
        owner: OwnerId,
    ) -> Result<AuthContext, AuthError> {
        if resolved.verified_forwarded_owner().is_some() {
            let port = self
                .owner_access
                .as_deref()
                .ok_or(AuthError::InvalidCredentials)?;
            let authz = resolved.authz.admit_forwarded_owner(port, owner).await?;
            return Ok(AuthContext::bound(authz, owner));
        }
        self.bind_ordinary(resolved, owner).await
    }

    /// The owner erase route's binding: as [`Self::bind_to_owner`], but it
    /// registers nobody and keeps a verified forwarded credential for an owner
    /// the store does not hold.
    pub(crate) async fn bind_erase_caller(
        &self,
        resolved: ResolvedAuth,
        owner: OwnerId,
    ) -> Result<EraseCaller, AuthError> {
        if resolved.verified_forwarded_owner().is_some() {
            let port = self
                .owner_access
                .as_deref()
                .ok_or(AuthError::InvalidCredentials)?;
            return match resolved.authz.bind_forwarded_owner(port, owner).await? {
                ForwardedBinding::Registered(authz) => {
                    Ok(EraseCaller::Bound(AuthContext::bound(authz, owner)))
                }
                ForwardedBinding::Unregistered(authz) => {
                    Ok(EraseCaller::Unregistered(UnregisteredOwner {
                        owner,
                        authz,
                    }))
                }
            };
        }
        self.bind_ordinary(resolved, owner)
            .await
            .map(EraseCaller::Bound)
    }

    /// Bind a request without a forwarding claim to the owner it selects.
    async fn bind_ordinary(
        &self,
        resolved: ResolvedAuth,
        owner: OwnerId,
    ) -> Result<AuthContext, AuthError> {
        let port = self.owner_access.as_deref();
        let mut authz = resolved.authz;
        if let Some(port) = port
            && port.is_forwarder(authz.subject()).inspect_err(|error| {
                tracing::warn!(%error, "mcp edge: forwarding policy resolution failed");
            })?
        {
            return Err(AuthError::InvalidCredentials);
        }
        if authz.role_for_owner(&owner).is_none() {
            let port = port.ok_or(AuthError::InvalidCredentials)?;
            authz = authz
                .with_authenticated_group_role(port, owner.as_group())
                .await?;
        }
        Ok(AuthContext::bound(authz, owner))
    }

    /// Authenticate `raw_bearer` on an accepted path without narrowing to
    /// an owner. The edge middleware retains this result across owner/session
    /// selection so host authentication happens exactly once per request.
    pub(crate) async fn resolve_unbound(
        &self,
        raw_bearer: String,
    ) -> Result<ResolvedAuth, AuthError> {
        let authenticator = self.host.as_ref().ok_or(AuthError::InvalidCredentials)?;
        let mut authz =
            authenticate(authenticator.as_ref(), &Credentials::Bearer(raw_bearer)).await?;
        if authz.auth_path() != AuthProvenance::HostBearer {
            return Err(AuthError::InvalidCredentials);
        }
        authz = authz.with_served_surface(self.served_surface.clone());
        Ok(ResolvedAuth { authz })
    }

    /// [`Self::resolve_unbound`] for a forwarded-only vouched route: verifies
    /// the bearer without resolving ordinary subject roles so ordinary callers
    /// are refused before any role or owner-registry lookup.
    pub(crate) async fn resolve_unbound_forwarded_only(
        &self,
        raw_bearer: String,
    ) -> Result<ResolvedAuth, AuthError> {
        let authenticator = self.host.as_ref().ok_or(AuthError::InvalidCredentials)?;
        let mut authz = AuthzContext::authenticate_forwarded_only(
            authenticator.as_ref(),
            &Credentials::Bearer(raw_bearer),
        )
        .await?;
        if authz.auth_path() != AuthProvenance::HostBearer {
            return Err(AuthError::InvalidCredentials);
        }
        authz = authz.with_served_surface(self.served_surface.clone());
        Ok(ResolvedAuth { authz })
    }

    /// Bind an already-vouched forwarded caller without consulting role or
    /// owner-registry storage: only the in-memory forwarder policy and token
    /// expiry are checked, and the caller carries no owner role.
    pub(crate) fn bind_vouched_forwarded(
        &self,
        resolved: ResolvedAuth,
        owner: OwnerId,
    ) -> Result<EraseCaller, AuthError> {
        let scope = resolved
            .authz
            .owner_scope()
            .ok_or(AuthError::InvalidCredentials)?;
        if resolved.authz.verified_forwarded_owner() != Some(owner) || scope.is_expired() {
            return Err(AuthError::InvalidCredentials);
        }
        let port = self
            .owner_access
            .as_deref()
            .ok_or(AuthError::InvalidCredentials)?;
        if !port
            .is_forwarder(resolved.authz.subject())
            .inspect_err(|error| {
                tracing::warn!(%error, "vouched forwarded route: forwarding policy resolution failed");
            })?
        {
            return Err(AuthError::InvalidCredentials);
        }
        Ok(EraseCaller::Unregistered(UnregisteredOwner {
            owner,
            authz: resolved.authz,
        }))
    }
}

#[cfg(test)]
#[path = "auth_tests.rs"]
mod tests;
