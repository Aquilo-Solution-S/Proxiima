//! Freeze checks that read the registry's own declarations — schemas,
//! scopes, capability tags, spiice descriptors — rather than any contract's
//! account of them.
//!
//! These are the checks with no cross-check partner: what they compare is
//! two halves of one registration, so a disagreement is internal drift in
//! the composed binary rather than a spiice contradicting its own contract.

use super::{
    BTreeSet, CapabilityTag, PayloadKind, SchemaCapabilityTags, SchemaId, SchemaVersion,
    SpiiceRegistry, SpiiceRegistryError,
};

impl SpiiceRegistry {
    /// Reads JSON schema metadata from typed ingress registration.
    pub(super) fn validate_listenable_schemas_publish_a_json_schema(
        &self,
    ) -> Result<(), SpiiceRegistryError> {
        for schema in &self.schemas {
            if !schema.listenable {
                continue;
            }
            let has_json_schema = self.protocol_ingress.iter().any(|entry| {
                entry.schema_id == schema.schema_id
                    && entry.schema_version == schema.schema_version
                    && entry.kind == schema.kind
                    && entry.json_schema.is_some()
            });
            // `Proxiima.Publication.schemaFreezeAdmitted`.
            if !has_json_schema {
                return Err(SpiiceRegistryError::ListenableWithoutSchema {
                    schema_id: schema.schema_id.clone(),
                });
            }
        }
        Ok(())
    }

    /// Require exactly one registry declaration for each scope kind used by a payload.
    pub(super) fn validate_scope_declarations(&self) -> Result<(), SpiiceRegistryError> {
        let mut declared: std::collections::HashMap<crate::ScopeKind, &'static str> =
            std::collections::HashMap::new();
        for contract in &self.contracts {
            for decl in contract.scopes {
                if let Some(message) = decl.shape_error() {
                    return Err(SpiiceRegistryError::InvalidScopeDeclaration {
                        spiice_id: contract.spiice_id,
                        kind: decl.kind,
                        message,
                    });
                }
                if let Some(first_spiice_id) = declared.insert(decl.kind, contract.spiice_id) {
                    return Err(SpiiceRegistryError::DuplicateScopeDeclaration {
                        kind: decl.kind,
                        first_spiice_id,
                        conflicting_spiice_id: contract.spiice_id,
                    });
                }
            }
        }
        for (schema_id, kind) in &self.scoped_schemas {
            if !declared.contains_key(kind) {
                return Err(SpiiceRegistryError::ScopeNotDeclared {
                    schema_id: schema_id.clone(),
                    kind: *kind,
                });
            }
        }
        Ok(())
    }

    /// Every recipe against the answer the embedding lane will act on.
    ///
    /// `EmbeddingRecipe` is the declaration. The two functions called here
    /// are the behaviour: `contract_embed_units` is the sole producer of
    /// what the drain reads, and `non_embeddable_schema_ids` is the exact
    /// list the enqueue queries bind and `schema_is_embeddable` answers
    /// from. Comparing the declaration to the behaviour is what makes the
    /// recipe govern rather than describe — a second declaration to compare
    /// against would only have to be kept equal in its turn.
    ///
    /// Both sides are judged per SCHEMA ID, not per registration, because
    /// the exclusion list is: the column it is bound against carries no
    /// kind. So a `Never` arm on an id any registration resolves a unit for
    /// is refused — the reason could never be applied — while a `Units` arm
    /// that resolves to nothing is refused only when no registration of that
    /// id resolves one either. A no-table `Units` arm shadowed by a sibling
    /// registration that does resolve a unit is ACCEPTED, and correctly: the
    /// drain matches units by id, so it finds the sibling's and has text.
    /// A Goal schema is neither judged nor such a sibling: its recipe is not
    /// read.
    pub(super) fn validate_embedding_recipes_match_behavior(
        &self,
    ) -> Result<(), SpiiceRegistryError> {
        let units = crate::verbs::schema::contract_embed_units(&self.contracts)?;
        let non_embeddable =
            crate::verbs::schema::non_embeddable_schema_ids(&self.contracts, &units);
        for contract in &self.contracts {
            for schema in contract
                .schemas
                .iter()
                .filter(|schema| schema.kind != PayloadKind::Goal)
            {
                let schema_id = schema.schema_id();
                let machinery_embeds = !non_embeddable
                    .iter()
                    .any(|excluded| excluded == schema_id.as_str());
                if schema.embedding.is_never() == machinery_embeds {
                    return Err(SpiiceRegistryError::EmbeddabilityDisagreement {
                        spiice_id: contract.spiice_id,
                        schema_id,
                        recipe_is_never: schema.embedding.is_never(),
                        machinery_embeds,
                    });
                }
            }
        }
        Ok(())
    }

    /// Every registration of one projected schema id makes the same recall
    /// choice: recall's question search excludes by id
    /// (`crate::verbs::schema::recall_left_out_schema_ids`), so an id one
    /// registration leaves out is left out for all of them.
    pub(super) fn validate_recall_choices_agree(&self) -> Result<(), SpiiceRegistryError> {
        let mut reads = std::collections::HashMap::new();
        for contract in &self.contracts {
            for schema in contract.schemas.iter().filter(|s| s.search.is_projected()) {
                let schema_id = schema.schema_id();
                let read = schema.search.recall_question_reads();
                if *reads.entry(schema_id.clone()).or_insert(read) != read {
                    return Err(SpiiceRegistryError::RecallSearchDisagreement {
                        spiice_id: contract.spiice_id,
                        schema_id,
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn validate_schema_capability_tags_resolve(
        &self,
    ) -> Result<(), SpiiceRegistryError> {
        for binding in &self.schema_capability_tags {
            if !self.schemas.iter().any(|schema| {
                schema.schema_id == binding.schema_id
                    && schema.schema_version == binding.schema_version
                    && schema.kind == binding.kind
            }) {
                return Err(SpiiceRegistryError::UnregisteredSchemaCapabilityTags {
                    schema_id: binding.schema_id.clone(),
                    schema_version: binding.schema_version,
                    kind: binding.kind,
                });
            }
        }
        Ok(())
    }

    /// Cross-check: every `SpiiceDescriptor::spiice_id` is unique.
    pub(super) fn validate_spiice_descriptors(&self) -> Result<(), SpiiceRegistryError> {
        let mut seen_ids = std::collections::HashSet::new();
        for spiice in &self.spiices {
            if !seen_ids.insert(spiice.spiice_id.as_str()) {
                return Err(SpiiceRegistryError::DuplicateSpiice {
                    spiice_id: spiice.spiice_id.clone(),
                });
            }
        }
        Ok(())
    }
}

pub(crate) fn schema_capability_map(
    bindings: &[SchemaCapabilityTags],
) -> std::collections::HashMap<(SchemaId, SchemaVersion, PayloadKind), BTreeSet<CapabilityTag>> {
    let mut out: std::collections::HashMap<_, BTreeSet<CapabilityTag>> =
        std::collections::HashMap::new();
    for binding in bindings {
        out.entry((
            binding.schema_id.clone(),
            binding.schema_version,
            binding.kind,
        ))
        .or_default()
        .extend(binding.tags.iter().cloned());
    }
    out
}
