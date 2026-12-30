//! Core ID newtypes.
//!
//! See docs/concepts.md §"ID types" for semantics.

use uuid::Uuid;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct UserId(Uuid);

impl UserId {
    #[must_use]
    pub const fn new(inner: Uuid) -> Self {
        Self(inner)
    }

    /// The ID of the login `subject` at `issuer`, the `sub` and `iss` of its
    /// tokens: the `UUIDv5` of the subject in the namespace that the `UUIDv5`
    /// of the issuer in the URL namespace is. It is the same on every start,
    /// server and version, so nothing stores it. Everything a person owns
    /// hangs on it: an issuer that changes its URL or its subjects makes new
    /// people of everyone.
    #[must_use]
    pub fn of_login(issuer: &str, subject: &str) -> Self {
        let issuer = Uuid::new_v5(&Uuid::NAMESPACE_URL, issuer.as_bytes());
        Self(Uuid::new_v5(&issuer, subject.as_bytes()))
    }

    #[must_use]
    pub const fn into_inner(self) -> Uuid {
        self.0
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct GroupId(Uuid);

impl GroupId {
    #[must_use]
    pub const fn new(inner: Uuid) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> Uuid {
        self.0
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct MemoryId(Uuid);

/// Identifies an owner-scoped payload that multiple admissions can share.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ContentId(Uuid);

impl ContentId {
    #[must_use]
    pub const fn new(inner: Uuid) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> Uuid {
        self.0
    }
}

impl MemoryId {
    #[must_use]
    pub const fn new(inner: Uuid) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> Uuid {
        self.0
    }

    /// The admission's write time, read from its `UUIDv8` with millisecond precision.
    #[must_use]
    pub fn created_at(self) -> time::OffsetDateTime {
        crate::memory_uuid::created_at(self.0)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct GoalId(Uuid);

impl GoalId {
    #[must_use]
    pub const fn new(inner: Uuid) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SchemaId(String);

impl SchemaId {
    #[must_use]
    pub const fn new(inner: String) -> Self {
        Self(inner)
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SchemaId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SchemaVersion(u32);

impl SchemaVersion {
    #[must_use]
    pub const fn new(inner: u32) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for SchemaVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The digest used to recognize a repeated Fact receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct FactReceiptId([u8; 32]);

impl FactReceiptId {
    #[must_use]
    pub const fn new(inner: [u8; 32]) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> [u8; 32] {
        self.0
    }
}

/// Stable identifier of an Event Source. docs/concepts.md
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SourceId(String);

impl SourceId {
    pub fn new(inner: impl Into<String>) -> Self {
        Self(inner.into())
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// GoalWrite verb newtypes.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct OperatorId(uuid::Uuid);

impl OperatorId {
    #[must_use]
    pub const fn new(inner: uuid::Uuid) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> uuid::Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct InputContractId(uuid::Uuid);

impl InputContractId {
    #[must_use]
    pub const fn new(inner: uuid::Uuid) -> Self {
        Self(inner)
    }

    #[must_use]
    pub const fn into_inner(self) -> uuid::Uuid {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ModelId(String);

impl ModelId {
    pub fn new(inner: impl Into<String>) -> Self {
        Self(inner.into())
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::UserId;

    /// The IDs already given out: another answer here would part everybody
    /// from their memories. The expected ID is Python's
    /// `uuid5(uuid5(NAMESPACE_URL, issuer), subject)`.
    #[test]
    fn a_login_has_the_id_its_issuer_and_subject_give() {
        let id = |issuer, subject| UserId::of_login(issuer, subject).into_inner();
        let person = id("https://issuer.example", "subject-1");
        assert_eq!(person.to_string(), "312ead22-11f0-557f-95be-000e8ae7d33f");
        for other in [
            id("https://issuer.example", "subject-2"),
            id("https://issuer.example", "Subject-1"),
            id("https://issuer.example/", "subject-1"),
            id("https://issuer.examples", "ubject-1"),
        ] {
            assert_ne!(other, person);
        }
    }
}
