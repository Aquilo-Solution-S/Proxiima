//! The engine's System witness. Its fields are private to this module, so
//! only [`SystemAuthority::issue`] writes one: neither the
//! [`SystemContextSealer`] nor the rest of `authz` can.

use super::{SystemAuthorityBinding, SystemContextSealer};

/// Runtime-held witness that seals [`AuthProvenance::System`](super::AuthProvenance::System) contexts.
///
/// [`AuthzContext::for_system`](super::AuthzContext::for_system) and
/// [`AuthzContext::for_system_with_writer`](super::AuthzContext::for_system_with_writer)
/// take this witness, and the [`SystemContextSealer`] it issues seals
/// System contexts too: outside core these are the only ways to a System
/// context. The write gate accepts a System context only with this engine's
/// seal. The read gates, owner administration and the owner-inverse lanes
/// accept one only with the seal of this witness itself
/// (`Proxiima.Authentication.systemHoldGrants`).
///
/// Only the engine's constructor issues it, to the host that builds the
/// engine ([`crate::Engine::new_with_system_authority`]). No engine value
/// yields it afterwards, shared or owned
/// (`Proxiima.Authentication.only_construction_issues_the_witness`).
///
/// It is not cloned:
///
/// ```compile_fail,E0277
/// fn cloned<T: Clone>(_: &T) {}
/// fn clone_the_witness(authority: &proxiima_core::SystemAuthority) {
///     cloned(authority);
/// }
/// ```
#[derive(Debug)]
pub struct SystemAuthority {
    binding: SystemAuthorityBinding,
}

impl SystemAuthority {
    /// A witness and the binding it stands for, minted together, so no code
    /// writes a witness for a binding that already exists. The engine's
    /// constructor is its one caller outside tests.
    #[must_use]
    pub(crate) fn issue() -> (Self, SystemAuthorityBinding) {
        let binding = SystemAuthorityBinding(uuid::Uuid::now_v7());
        (
            Self {
                binding: binding.clone(),
            },
            binding,
        )
    }

    /// An owned [`SystemContextSealer`] under this witness, for a host
    /// writer that outlives a borrow of it.
    #[must_use]
    pub fn context_sealer(&self) -> SystemContextSealer {
        SystemContextSealer {
            binding: self.binding.clone(),
        }
    }

    /// Opaque boot-instance binding for backend services assembled with this
    /// engine. The identifier is not authority on its own; only the
    /// uncloneable `SystemAuthority` can validate it.
    #[doc(hidden)]
    #[must_use]
    pub fn binding(&self) -> SystemAuthorityBinding {
        self.binding.clone()
    }

    #[doc(hidden)]
    #[must_use]
    pub fn authorizes(&self, binding: &SystemAuthorityBinding) -> bool {
        self.binding == *binding
    }
}
