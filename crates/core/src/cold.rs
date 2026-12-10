//! The object store a purge deletes from.

use std::time::Duration;

use crate::StorageError;

/// How long one object-store operation may run before its caller abandons
/// it. Every fence that has to outlast a provider call, an import's lease or
/// a drain's claim on a deletion, is a multiple of it, so an abandoned call
/// cannot land after its fence ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectCallDeadline(Duration);

impl ObjectCallDeadline {
    /// Ten minutes: a large object's write fits, and a stalled call is
    /// abandoned long before any fence ends.
    pub const DEFAULT: Self = Self(Duration::from_mins(10));
    /// The shortest deadline a store takes: a fence is stored in whole
    /// database time, and a shorter one could round to nothing there.
    pub const MIN: Duration = Duration::from_secs(1);
    /// The longest deadline a store takes. A fence sized to this outlasts
    /// every call.
    pub const MAX: Duration = Duration::from_hours(1);

    /// # Errors
    ///
    /// [`ObjectCallDeadlineError`] for less than [`Self::MIN`] or more than
    /// [`Self::MAX`].
    pub fn new(deadline: Duration) -> Result<Self, ObjectCallDeadlineError> {
        if !(Self::MIN..=Self::MAX).contains(&deadline) {
            return Err(ObjectCallDeadlineError {
                given: deadline,
                min: Self::MIN,
                max: Self::MAX,
            });
        }
        Ok(Self(deadline))
    }

    #[must_use]
    pub const fn get(self) -> Duration {
        self.0
    }
}

/// An object-store deadline out of range.
#[derive(Debug, Clone, thiserror::Error)]
#[error("an object-store call deadline is from {min:?} to {max:?}, not {given:?}")]
pub struct ObjectCallDeadlineError {
    given: Duration,
    min: Duration,
    max: Duration,
}

/// What one exact-key delete found.
///
/// A purge debt can name a key that never existed (an erase owes every key an
/// upload implies, whatever was actually written), so "nothing was there" is
/// a normal answer that discharges the debt, and is counted apart from a
/// removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PurgeDeleted {
    /// The key had object versions (or delete markers), now all gone.
    Removed { versions: u64 },
    /// The key held nothing.
    Absent,
}

impl PurgeDeleted {
    /// `Removed` for a positive count, `Absent` for zero.
    #[must_use]
    pub const fn from_versions(versions: u64) -> Self {
        if versions == 0 {
            Self::Absent
        } else {
            Self::Removed { versions }
        }
    }
}

/// Deletes objects the durable purge queue names.
///
/// The queue drain is written against this port and a target id
/// ([`Self::store_id`]) only, so another purge target can share the queue.
#[async_trait::async_trait]
pub trait ColdObjectStore: Send + Sync {
    /// Delete every version of exactly `key`.
    ///
    /// # Errors
    /// Any error leaves the debt queued; the drain records the attempt and
    /// backs off. Return [`PurgeDeleted::Absent`], not an error, for a key
    /// that holds nothing.
    async fn delete(&self, key: &str) -> Result<PurgeDeleted, StorageError>;

    /// How long one [`Self::delete`] may run: the drain abandons it then,
    /// and claims its key for several times as long.
    fn deadline(&self) -> ObjectCallDeadline {
        ObjectCallDeadline::DEFAULT
    }

    /// The identity of the object store this adapter deletes from.
    ///
    /// The durable purge queue records the store each debt was incurred
    /// against, and the drain touches only rows naming this one: matching
    /// store to queue by boot convention alone means a deployment that was
    /// rewired deletes against the wrong store (deleting nothing, then
    /// clearing the debt), or silently stops reclaiming. Every store names
    /// itself; there is no wildcard. The built-in in-memory dev/test store
    /// is [`ObjectStoreId::memory`], so it cannot acknowledge an external
    /// store's debts when a host boots without that store's configuration.
    fn store_id(&self) -> &ObjectStoreId;
}

/// Longest stored object-store identity, in bytes.
pub const MAX_OBJECT_STORE_ID_BYTES: usize =
    crate::ledger!(Proxiima.ObjectMaintenance.storeIdMaxBytes);

/// Longest operator-chosen identity (`PROXIIMA_S3_STORE_ID`), in bytes.
pub const MAX_OPERATOR_STORE_ID_BYTES: usize =
    crate::ledger!(Proxiima.ObjectMaintenance.operatorIdMaxBytes);

/// Which object store holds a purge debt's bytes, or a staged upload's.
///
/// A parsed value, never free text, in one of three shapes:
///
/// - `s3:<origin>/<bucket>`, derived from an S3 endpoint URL and bucket by
///   [`Self::derive_s3`]: lower-case scheme and host, the default port
///   dropped, the path kept without a trailing `/`.
/// - `s3:aws/<bucket>` for the AWS endpoint resolution (no endpoint URL).
/// - `s3:id/<id>` when the operator names the store ([`Self::operator`]),
///   for processes that reach one store through different endpoint URLs, or
///   several stores behind one endpoint and bucket.
///
/// [`Self::memory`] is the in-process store; it can never equal an `s3:`
/// identity. The scheme prefix leaves room for other purge targets.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectStoreId(String);

/// Why a value is not an [`ObjectStoreId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ObjectStoreIdError {
    #[error("object store id must be 1 to {MAX_OPERATOR_STORE_ID_BYTES} of [A-Za-z0-9._-]")]
    InvalidOperatorId,
    #[error("object store endpoint URL is not an absolute URL: {0}")]
    InvalidEndpoint(String),
    #[error("object store bucket must be non-empty and contain no '/'")]
    InvalidBucket,
    #[error("stored object store id is malformed")]
    Malformed,
}

impl ObjectStoreId {
    /// The in-process store dev and test hosts wire without an object store.
    #[must_use]
    pub fn memory() -> Self {
        Self(crate::ledger!(Proxiima.ObjectMaintenance.memoryStoreId).into())
    }

    /// An operator-named S3 store: `s3:id/<id>`.
    ///
    /// # Errors
    /// [`ObjectStoreIdError::InvalidOperatorId`] unless `id` is 1 to 64 of
    /// `[A-Za-z0-9._-]`.
    pub fn operator(id: &str) -> Result<Self, ObjectStoreIdError> {
        if id.is_empty()
            || id.len() > MAX_OPERATOR_STORE_ID_BYTES
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(ObjectStoreIdError::InvalidOperatorId);
        }
        Ok(Self(format!("s3:id/{id}")))
    }

    /// Derive an S3 store's identity from its internal endpoint and bucket.
    ///
    /// # Errors
    /// [`ObjectStoreIdError::InvalidEndpoint`] when `endpoint_url` has no
    /// scheme or host; [`ObjectStoreIdError::InvalidBucket`] for an empty
    /// bucket or one containing `/`.
    pub fn derive_s3(endpoint_url: Option<&str>, bucket: &str) -> Result<Self, ObjectStoreIdError> {
        if bucket.is_empty() || bucket.contains('/') {
            return Err(ObjectStoreIdError::InvalidBucket);
        }
        let origin = match endpoint_url {
            None => "aws".to_owned(),
            Some(raw) => normalized_origin(raw)?,
        };
        let id = format!("s3:{origin}/{bucket}");
        if id.len() > MAX_OBJECT_STORE_ID_BYTES {
            return Err(ObjectStoreIdError::InvalidEndpoint(
                "endpoint URL is too long".into(),
            ));
        }
        Ok(Self(id))
    }

    /// Parse an identity read back from storage.
    ///
    /// # Errors
    /// [`ObjectStoreIdError::Malformed`] if the value exceeds the stored bound,
    /// lacks a lower-case scheme prefix (`[a-z][a-z0-9]*:`), or has a
    /// noncanonical body under the built-in `memory` or `s3` scheme.
    pub fn parse(stored: &str) -> Result<Self, ObjectStoreIdError> {
        // `Proxiima.ObjectMaintenance.persistedStoreAdmitted`.
        let Some((scheme, body)) = stored.split_once(':') else {
            return Err(ObjectStoreIdError::Malformed);
        };
        let mut bytes = scheme.bytes();
        let well_formed = stored.len() <= MAX_OBJECT_STORE_ID_BYTES
            && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
            && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
        if !well_formed {
            return Err(ObjectStoreIdError::Malformed);
        }
        let canonical = match scheme {
            "memory" => Ok(Self::memory()),
            "s3" => match body.rsplit_once('/') {
                Some(("id", name)) => Self::operator(name),
                Some(("aws", bucket)) => Self::derive_s3(None, bucket),
                Some((origin, bucket)) => Self::derive_s3(Some(origin), bucket),
                None => return Err(ObjectStoreIdError::Malformed),
            },
            // Other adapters own the bodies of their scheme-prefixed identities.
            _ => return Ok(Self(stored.to_owned())),
        };
        canonical
            .ok()
            .filter(|id| id.as_str() == stored)
            .ok_or(ObjectStoreIdError::Malformed)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ObjectStoreId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn normalized_origin(raw: &str) -> Result<String, ObjectStoreIdError> {
    let uri = raw
        .trim()
        .parse::<http::Uri>()
        .map_err(|error| ObjectStoreIdError::InvalidEndpoint(error.to_string()))?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| ObjectStoreIdError::InvalidEndpoint("missing scheme".into()))?
        .to_ascii_lowercase();
    let host = uri
        .host()
        .ok_or_else(|| ObjectStoreIdError::InvalidEndpoint("missing host".into()))?
        .to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let port = uri
        .port_u16()
        .filter(|port| Some(*port) != default_port)
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = uri.path().trim_end_matches('/');
    Ok(format!("{scheme}://{host}{port}{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F17.1 (#488): a store that only purges is a whole store. Before S17
    /// this did not compile: the trait also demanded `put` and `get`.
    struct PurgeOnly(ObjectStoreId);

    #[async_trait::async_trait]
    impl ColdObjectStore for PurgeOnly {
        async fn delete(&self, _key: &str) -> Result<PurgeDeleted, StorageError> {
            Ok(PurgeDeleted::Absent)
        }

        fn store_id(&self) -> &ObjectStoreId {
            &self.0
        }
    }

    fn s3(endpoint: Option<&str>, bucket: &str) -> String {
        ObjectStoreId::derive_s3(endpoint, bucket)
            .expect("valid S3 identity")
            .to_string()
    }

    #[test]
    fn a_deadline_under_a_second_or_over_an_hour_is_refused() {
        for refused in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_millis(999),
            ObjectCallDeadline::MAX + Duration::from_nanos(1),
        ] {
            assert!(ObjectCallDeadline::new(refused).is_err(), "{refused:?}");
        }
        for taken in [ObjectCallDeadline::MIN, ObjectCallDeadline::MAX] {
            assert_eq!(
                ObjectCallDeadline::new(taken)
                    .map(ObjectCallDeadline::get)
                    .ok(),
                Some(taken)
            );
        }
    }

    #[test]
    fn a_zero_version_delete_is_absent() {
        assert_eq!(PurgeDeleted::from_versions(0), PurgeDeleted::Absent);
        assert_eq!(
            PurgeDeleted::from_versions(3),
            PurgeDeleted::Removed { versions: 3 }
        );
    }

    #[test]
    fn a_purge_only_store_names_its_store() {
        let store = PurgeOnly(ObjectStoreId::operator("purge-only").expect("valid"));
        assert_eq!(store.store_id().as_str(), "s3:id/purge-only");
        assert_ne!(store.store_id(), &ObjectStoreId::memory());
    }

    #[test]
    fn derivation_normalizes_the_endpoint_origin() {
        assert_eq!(
            s3(Some("http://127.0.0.1:9000"), "b"),
            "s3:http://127.0.0.1:9000/b"
        );
        assert_eq!(
            s3(Some("HTTPS://S3.Example.COM:443/"), "b"),
            "s3:https://s3.example.com/b"
        );
        assert_eq!(
            s3(Some("http://minio.local:80"), "b"),
            "s3:http://minio.local/b"
        );
        assert_eq!(
            s3(Some("https://gw.example.com:8443/store/"), "b"),
            "s3:https://gw.example.com:8443/store/b"
        );
        assert_eq!(s3(None, "b"), "s3:aws/b");
        // Same bucket, another endpoint: another store.
        assert_ne!(
            s3(Some("http://one.local:9000"), "b"),
            s3(Some("http://two.local:9000"), "b")
        );
    }

    #[test]
    fn operator_ids_are_bounded_and_closed() {
        assert_eq!(
            ObjectStoreId::operator("tenant-7.store_a")
                .expect("valid")
                .as_str(),
            "s3:id/tenant-7.store_a"
        );
        for invalid in ["", "has space", "slash/inside", "colon:", &"x".repeat(65)] {
            assert_eq!(
                ObjectStoreId::operator(invalid),
                Err(ObjectStoreIdError::InvalidOperatorId),
                "{invalid:?}"
            );
        }
        assert!(ObjectStoreId::operator(&"x".repeat(64)).is_ok());
    }

    #[test]
    fn invalid_derivation_inputs_are_refused() {
        assert_eq!(
            ObjectStoreId::derive_s3(None, ""),
            Err(ObjectStoreIdError::InvalidBucket)
        );
        assert_eq!(
            ObjectStoreId::derive_s3(None, "a/b"),
            Err(ObjectStoreIdError::InvalidBucket)
        );
        assert!(matches!(
            ObjectStoreId::derive_s3(Some("not a url"), "b"),
            Err(ObjectStoreIdError::InvalidEndpoint(_))
        ));
        assert!(matches!(
            ObjectStoreId::derive_s3(Some("/relative"), "b"),
            Err(ObjectStoreIdError::InvalidEndpoint(_))
        ));
    }

    #[test]
    fn stored_ids_round_trip_and_match_ledger_vectors() {
        let known = [
            ObjectStoreId::memory(),
            ObjectStoreId::operator("a").expect("valid"),
            ObjectStoreId::derive_s3(Some("http://h:1/base"), "b").expect("valid"),
            ObjectStoreId::derive_s3(None, "b").expect("valid"),
        ];
        for id in &known {
            assert_eq!(ObjectStoreId::parse(id.as_str()).as_ref(), Ok(id));
        }
        let canonical = known.each_ref().map(ObjectStoreId::as_str);
        let malformed_envelopes = ["", "bucket-name", "S3:aws/b", "1x:y", ":"];
        let malformed_bodies = [
            "memory:body",
            "s3:",
            "s3:id/",
            "s3:id/bad name",
            "s3:id/a/b",
            "s3:aws/",
            "s3:aws/a/b",
            "s3:host/b",
            "s3:https://HOST:443/b",
            "s3:https://host//b",
            "s3:https://host?query/b",
        ];
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.ObjectMaintenance.persistedStoreAdmitted"]
            .as_array()
            .unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let values: &[&str] = match row["in"][0].as_str().unwrap() {
                "knownCanonical" => &canonical,
                "knownMalformed" => &malformed_bodies,
                "externalScheme" => &["custom:target"],
                "malformedEnvelope" => &malformed_envelopes,
                other => panic!("unknown stored identity form {other}"),
            };
            for value in values {
                let parsed = ObjectStoreId::parse(value);
                assert_eq!(row["out"], parsed.is_ok(), "{value:?}");
                if let Err(error) = parsed {
                    assert_eq!(error, ObjectStoreIdError::Malformed, "{value:?}");
                }
            }
        }
    }
}
