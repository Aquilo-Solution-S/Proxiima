//! Owner and system access to retention policies.

use super::Engine;
use crate::authz::{AuthzContext, SystemAuthority};
use crate::error::ProtocolError;
use crate::{FactPayload as _, KeepDays, OwnerId, Retention, SchemaId, UtteranceV1};

/// Whether `schema` may hold a retention row. Of core's schemas only the
/// conversation turns: no erase reaches its other memory by age. Every other
/// schema may, known here or not, since it may be another store's.
// `Proxiima.ErasureExport.admitSeriesSchema`.
fn ages(schema: &SchemaId) -> bool {
    let core = schema
        .as_str()
        .split_once('/')
        .is_some_and(|(spiice, _)| spiice == crate::spiice::SPIICE_0.spiice_id);
    !core || schema.as_str() == UtteranceV1::SCHEMA_ID
}

fn aging_rows(mut rows: Vec<Retention>) -> Vec<Retention> {
    rows.retain(|row| ages(&row.schema));
    rows
}

impl Engine {
    /// Set `owner`'s retention for `schema` to `keep_days`; `None` removes
    /// the row, so the schema keeps for good.
    ///
    /// The owner-admin gate `erase_own_series` takes: a person for their own
    /// rows, a group's admin for the group's. An editor, viewer or ingest
    /// member is refused.
    ///
    /// # Errors
    /// `InvalidArgument` for days on a core schema other than the
    /// conversation turns, which no erase reaches by age; `Forbidden` without
    /// owner admin on `owner`; `Internal` for storage faults.
    pub async fn set_retention(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        schema: &SchemaId,
        keep_days: Option<KeepDays>,
    ) -> Result<(), ProtocolError> {
        if keep_days.is_some() && !ages(schema) {
            return Err(ProtocolError::invalid_argument(
                "schema_id",
                format!(
                    "`{}` memory is never erased by age and keeps for good; of core's schemas \
                     only `{}` (conversation turns) takes days",
                    schema.as_str(),
                    UtteranceV1::SCHEMA_ID
                ),
            ));
        }
        // `Proxiima.ErasureExport.retentionAuthority`.
        let permit = self.authorize_owner_admin(authz, owner).await?;
        self.storage
            .retention
            .retention
            .set_retention(permit.owner_write_permit(), schema, keep_days)
            .await
            .map_err(|e| ProtocolError::internal(format!("set_retention: {e}")))
    }

    /// The rows of every owner the caller may read: its own, and each group
    /// it belongs to, subject to the host's read vetoes. A row an earlier
    /// version stored for core memory that never ages is left out.
    ///
    /// # Errors
    /// `Forbidden` when the context authorizes no reads; `Internal` for
    /// storage faults.
    pub async fn read_retention(
        &self,
        authz: &AuthzContext,
    ) -> Result<Vec<Retention>, ProtocolError> {
        // `Proxiima.ErasureExport.retentionAuthority`.
        let owners = self.authorize_read(authz).await?;
        if owners.is_empty() {
            return Ok(Vec::new());
        }
        self.storage
            .retention
            .retention
            .owner_retention(authz.owner_scope(), &owners)
            .await
            .map(aging_rows)
            .map_err(|e| ProtocolError::internal(format!("read_retention: {e}")))
    }

    /// Every row of every owner, for the host's retention clock, without those
    /// an earlier version stored for core memory that never ages.
    ///
    /// # Errors
    /// `Forbidden` when `authority` belongs to another engine boot;
    /// `Internal` for storage faults.
    pub async fn all_retention(
        &self,
        authority: &SystemAuthority,
    ) -> Result<Vec<Retention>, ProtocolError> {
        // `Proxiima.ErasureExport.retentionAuthority`.
        if !authority.authorizes(&self.system_authority_binding) {
            return Err(ProtocolError::forbidden(
                "system authority belongs to a different engine boot",
            ));
        }
        self.storage
            .retention
            .retention
            .all_retention()
            .await
            .map(aging_rows)
            .map_err(|e| ProtocolError::internal(format!("all_retention: {e}")))
    }
}
