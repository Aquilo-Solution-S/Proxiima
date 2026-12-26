//! Owner-scoped Content upsert.

use std::collections::BTreeMap;

use proxiima_core::count_u64;
use proxiima_core::{SidecarPayload, StorageError};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::map_err;

const CONTENT_HASH_BYTES: usize = proxiima_core::ledger!(Proxiima.Payloads.contentHashBytes);
const DURABLE_HASH_DOMAIN: &str = proxiima_core::ledger!(Proxiima.Payloads.durableHashDomain);

/// BLAKE3 digest of the durable payload projections in `schema_id` order.
pub fn hash_sidecar_payloads(
    payloads: &[SidecarPayload],
) -> Result<[u8; CONTENT_HASH_BYTES], StorageError> {
    if payloads.is_empty() {
        return Err(StorageError::ConstraintViolation(
            "content hash requires at least one sidecar payload".into(),
        ));
    }
    let mut parts = Vec::with_capacity(payloads.len());
    for payload in payloads {
        let durable = payload
            .durable()
            .map_err(StorageError::ConstraintViolation)?;
        parts.push((
            payload.schema_id.as_str().to_owned(),
            durable.canonical_bytes(),
        ));
    }
    parts.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = blake3::Hasher::new();
    // `Proxiima.Payloads.durableHashOrder`.
    hasher.update(DURABLE_HASH_DOMAIN.as_bytes());
    hasher.update(b"\0");
    for (schema, bytes) in &parts {
        hasher.update(schema.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(count_u64(bytes.len())).to_le_bytes());
        hasher.update(bytes);
        hasher.update(b"\0");
    }
    Ok(*hasher.finalize().as_bytes())
}

/// A derived admission's Content hash: the payload hash keyed by the
/// admission's kind.
///
/// Separate hashes let each admission kind reuse Content visible to that kind.
#[must_use]
pub fn kind_scoped_hash(kind: &str, hash: &[u8; CONTENT_HASH_BYTES]) -> [u8; CONTENT_HASH_BYTES] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"proxiima-content-kind-v1\0");
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(hash);
    *hasher.finalize().as_bytes()
}

/// Insert or reuse a Content row for this owner, schema and hash.
pub async fn ensure_content(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    schema_id: &str,
    content_hash: &[u8; CONTENT_HASH_BYTES],
) -> Result<Uuid, StorageError> {
    let ids = ensure_contents(tx, owner_id, schema_id, &[*content_hash]).await?;
    ids.into_iter()
        .next()
        .ok_or_else(|| StorageError::Internal("a content hash has no row".into()))
}

/// Insert or reuse the Content rows of `hashes` for this owner and schema:
/// one id per hash in their order, the same one for equal hashes.
pub(crate) async fn ensure_contents(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    schema_id: &str,
    hashes: &[[u8; CONTENT_HASH_BYTES]],
) -> Result<Vec<Uuid>, StorageError> {
    // In hash order, so two sets that share hashes wait for each other's rows
    // in one order.
    let mut rows: BTreeMap<[u8; CONTENT_HASH_BYTES], Uuid> =
        hashes.iter().map(|hash| (*hash, Uuid::now_v7())).collect();
    let (keys, ids): (Vec<&[u8]>, Vec<Uuid>) =
        rows.iter().map(|(hash, id)| (hash.as_slice(), *id)).unzip();
    // `Proxiima.Identity.OwnerScopedContent`. Admissions may share immutable Content
    // while keeping distinct admission IDs. Omit `RETURNING` and a conflict target to avoid reading the new row.
    let inserted = sqlx::query(
        "INSERT INTO proxiima_core.content (content_id, owner_id, schema_id, content_hash)
         SELECT new.content_id, $2, $3, new.content_hash
           FROM unnest($1::uuid[], $4::bytea[]) AS new(content_id, content_hash)
         ON CONFLICT DO NOTHING",
    )
    .bind(&ids)
    .bind(owner_id)
    .bind(schema_id)
    .bind(&keys)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    let taken = count_u64(ids.len()) - inserted.rows_affected();
    if taken > 0 {
        // A row just inserted has no Memory yet, so a writer who reads Facts
        // alone cannot see it: only the rows other writes stored are read.
        let stored: Vec<(Vec<u8>, Uuid)> = sqlx::query_as(
            "SELECT content_hash, content_id FROM proxiima_core.content
              WHERE owner_id = $1 AND schema_id = $2 AND content_hash = ANY($3::bytea[])
                AND content_id <> ALL($4::uuid[])",
        )
        .bind(owner_id)
        .bind(schema_id)
        .bind(&keys)
        .bind(&ids)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)?;
        if count_u64(stored.len()) != taken {
            return Err(StorageError::Internal(
                "a content row that refused an insert cannot be read".into(),
            ));
        }
        for (hash, id) in stored {
            rows.insert(crate::sidecars::bytes32(&hash, "content_hash")?, id);
        }
    }
    Ok(hashes.iter().map(|hash| rows[hash]).collect())
}

/// A/P without a hashed sidecar still get an owner-scoped Content row.
pub async fn ensure_text_content(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    kind: &str,
    schema_id: &str,
    text: &[u8],
) -> Result<Uuid, StorageError> {
    ensure_content(
        tx,
        owner_id,
        schema_id,
        &kind_scoped_hash(kind, &text_hash(schema_id, text)),
    )
    .await
}

/// The Content hash of a derived admission without a hashed sidecar.
pub fn text_hash(schema_id: &str, text: &[u8]) -> [u8; CONTENT_HASH_BYTES] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"proxiima-content-text-v1\0");
    hasher.update(schema_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(text);
    *hasher.finalize().as_bytes()
}

/// Content for an admission's typed payloads; a derived kind's hash is
/// [`kind_scoped_hash`]ed, a Fact's is not.
pub async fn ensure_content_from_payloads(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    kind: crate::pg_enums::PgMemoryKind,
    schema_id: &str,
    payloads: &[SidecarPayload],
) -> Result<Option<Uuid>, StorageError> {
    if payloads.is_empty() {
        return Ok(None);
    }
    let mut hash = hash_sidecar_payloads(payloads)?;
    // Include the Memory kind in derived Content hashes to keep kinds distinct.
    if kind != crate::pg_enums::PgMemoryKind::Fact {
        hash = kind_scoped_hash(kind.label(), &hash);
    }
    Ok(Some(ensure_content(tx, owner_id, schema_id, &hash).await?))
}

/// Delete a content row once no live or forgotten memory names it:
/// `Proxiima.Identity.collectContent`.
pub async fn gc_unreferenced_content(
    tx: &mut Transaction<'_, Postgres>,
    content_id: Uuid,
) -> Result<(), StorageError> {
    sqlx::query(
        "DELETE FROM proxiima_core.content c
          WHERE c.content_id = $1
            AND NOT EXISTS (
                    SELECT 1 FROM proxiima_core.memory_including_forgotten m WHERE m.content_id = c.content_id
                )",
    )
    .bind(content_id)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The same orphan anti-join over a whole set of Content ids, in one
/// statement.
///
/// Owner-scope erase calls this, not [`gc_unreferenced_content`] in a loop:
/// one round trip per distinct `content_id` is an N+1 leg inside a path whose
/// whole argument is that it is set-based. `GC_UNREFERENCED_BLOBS_SQL` is the
/// same anti-join over an array.
pub async fn gc_unreferenced_content_batch(
    tx: &mut Transaction<'_, Postgres>,
    content_ids: &[Uuid],
) -> Result<u64, StorageError> {
    if content_ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "DELETE FROM proxiima_core.content c
          WHERE c.content_id = ANY($1::uuid[])
            AND NOT EXISTS (
                    SELECT 1 FROM proxiima_core.memory_including_forgotten m WHERE m.content_id = c.content_id
                )",
    )
    .bind(content_ids)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::hash_sidecar_payloads;
    use proxiima_core::{
        DurablePayload, DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay,
        PayloadProjection, SidecarPayload,
    };

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct AliasedFact {
        #[serde(rename = "wire_body")]
        body: String,
    }

    impl FactPayload for AliasedFact {
        const SCHEMA_ID: &'static str = "test/content-alias";
        const SCHEMA_VERSION: u32 = 1;

        fn receipt_key(&self) -> Vec<u8> {
            self.body.as_bytes().to_vec()
        }

        fn render(&self) -> String {
            self.body.clone()
        }
    }

    impl PayloadProjection for AliasedFact {
        const KEY_FIELDS: &'static [KeyField<Self>] = &[];

        fn display(&self) -> PayloadDisplay {
            PayloadDisplay {
                body: Some(self.body.clone()),
                ..PayloadDisplay::default()
            }
        }

        fn durable(&self) -> Result<DurablePayload, String> {
            let mut fields = DurablePayloadBuilder::new();
            fields.field("body", &self.body)?;
            Ok(fields.finish())
        }
    }

    #[test]
    fn content_identity_keeps_v1_bytes_when_protocol_fields_are_renamed() {
        let payload = SidecarPayload::fact(AliasedFact { body: "x".into() });
        assert_eq!(payload.to_protocol_json().unwrap()["wire_body"], "x");
        let durable = payload.durable().expect("durable");
        assert_eq!(durable.canonical_bytes(), br#"{"body":"x"}"#);

        let digest = blake3::Hash::from(hash_sidecar_payloads(&[payload]).unwrap());
        assert_eq!(
            digest.to_hex().as_str(),
            "a3bce0da9013f59fa4d7d2f004de28bda3398475db0b98c3ecc193974c4a5952",
        );
    }
}
