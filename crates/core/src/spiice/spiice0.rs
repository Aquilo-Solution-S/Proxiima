//! Spiice #0 — core, as a declaration.
//!
//! Core registers its schemas, MCP tools and `proxiima://` resources
//! across five sites, and this module is the `SpiiceDescriptor` that makes
//! them visible to the registry that is meant to be the single source of
//! truth.
//!
//! Two things make spiice #0 asymmetric, and both are named rather than
//! inferred:
//!
//! - **It is non-removable.** `proxiima://schemas` and `proxiima://tools`
//!   project the registry itself — a kernel axiom's read surface — and they
//!   live here because a second resource list would be a second place to
//!   forget one.
//! - **Its ordinal identifies the non-removable substrate.** Search selects
//!   declared comparable projections from every spiice, independently of ordinal.

use crate::SearchProjectionColumnKind as ColumnKind;
use crate::catalog::core_tools::forgotten::ForgottenOutput;
use crate::catalog::core_tools::get_conversation::ConversationOutput;
use crate::catalog::core_tools::get_graph::GetGraphOutput;
use crate::catalog::core_tools::get_memories::GetMemoriesOutput;
use crate::catalog::core_tools::get_memory::GetMemoryOutput;
use crate::catalog::core_tools::goal_reads::{GoalRead, GoalVersionsOutput, ListGoalsOutput};
use crate::catalog::core_tools::goal_surroundings::GoalSurroundingsOutput;
use crate::catalog::core_tools::list_schemas::{GetSchemaOutput, ListSchemasOutput};
use crate::catalog::core_tools::list_substrate_tools::ListSubstrateToolsOutput;
use crate::catalog::core_tools::memory_counts::MemoryCountsOutput;
use crate::catalog::core_tools::memory_impact::MemoryImpactOutput;
use crate::catalog::core_tools::memory_why::MemoryWhyOutput;
use crate::catalog::core_tools::retracted_grounds::RetractedGroundsOutput;
use crate::catalog::core_tools::walk_memory_lineage::WalkMemoryLineageOutput;
use crate::protocol::resource as scope;
use crate::protocol::tool;
use crate::spiice::contract::{
    BAND_NAME_EXACT, BAND_NAME_RESCUE, BAND_NAME_SUBSTRING, Band, BandComparability, CORE_ORDINAL,
    CounterRule, DbConstraint, DbTrigger, EmbedUnit, EmbeddingRecipe, Enforcement, EraseRule,
    ExportRule, ForgetRule, ImportRule, KeyShape, LanguagePolicy, ProjectionDecl, ProjectionSpec,
    Provenance, RankSource, Rebuild, RecallSearch, ResourceAnswer, ResourceContract, SLOT_DEFAULT,
    SchemaContract, SchemaRef, SearchProjectionDecl, SpiiceContract, SubstringArm, Surface,
    TS_RANK_NORMALIZATION_LOG_LENGTH_SCALE, TS_RANK_NORMALIZATION_NONE,
    TS_RANK_NORMALIZATION_SCALE, ToolContract, TransferRule, WEIGHT_UNIFORM, WeightedField,
};
use crate::verbs::schema::PayloadKind;

/// The spiice id every core schema and tool is already prefixed with.
pub const SPIICE_ID: &str = "core";

/// Exact `tsquery` match: `0.50 + LEAST(ts_rank_cd(.., 32), 1.0) * 0.50`.
///
/// Spiice #0's, not the contract module's. A spiice that writes
/// `proxiima_core::spiice0::BAND_EXACT` into its own declaration is saying
/// "my exact band is core's", which is exactly the claim
/// [`BandComparability::CoreBands`] makes at spiice level. As
/// `spiice::contract` vocabulary these three masqueraded as universal while
/// three renderers spelled three different score functions inside them.
pub const BAND_EXACT: Band = Band {
    name: BAND_NAME_EXACT,
    floor: percent_score(crate::ledger!(Proxiima.Search.exactFloorPercent)),
    ceiling: percent_score(crate::ledger!(Proxiima.Search.exactCeilingPercent)),
    normalization: TS_RANK_NORMALIZATION_SCALE,
};
/// Rescue `any_tsq` arm: `0.25 + share * 0.20` in relevance order, where
/// `share` is what the row's words weigh of all the query's, a rarer word
/// weighing more; `0.25 + LEAST(ts_rank(.., 1|32) * 100, 1.0) * 0.20` in
/// recency order, which ranks nothing.
pub const BAND_RESCUE: Band = Band {
    name: BAND_NAME_RESCUE,
    floor: percent_score(crate::ledger!(Proxiima.Search.rescueFloorPercent)),
    ceiling: percent_score(crate::ledger!(Proxiima.Search.rescueCeilingPercent)),
    normalization: TS_RANK_NORMALIZATION_LOG_LENGTH_SCALE,
};
/// Substring arm: the flat `0.25::real`. It admits, it does not rank —
/// hence zero width and no `ts_rank` call to normalize.
pub const BAND_SUBSTRING: Band = Band {
    name: BAND_NAME_SUBSTRING,
    floor: percent_score(crate::ledger!(Proxiima.Search.substringPercent)),
    ceiling: percent_score(crate::ledger!(Proxiima.Search.substringPercent)),
    normalization: TS_RANK_NORMALIZATION_NONE,
};

const fn percent_score(value: u8) -> f32 {
    value as f32 / 100.0
}

const BANDS: &[Band] = &[BAND_EXACT, BAND_RESCUE, BAND_SUBSTRING];

/// Core's lexical projection: four sidecars, one table, one composite GIN.
///
/// It lives in `proxiima_core` because a spiice's projection lives in the
/// spiice's own schema, and it is deliberately absent from
/// `proxiima_core.spiice_surface` — a projection row is derived from a
/// sidecar row, never stamped by a memory.
const CORE_PROJECTION: ProjectionSpec = ProjectionSpec {
    table: "proxiima_core.projection",
    index: "core_projection_owner_tsv_gin",
    // The candidate budget for ONE statement over this table.
    overfetch_k: crate::ledger!(Proxiima.Search.coreProjectionCap),
    band_comparability: BandComparability::CoreBands,
    // Core IS the projection-ranking shape: `core_search_memories` ranks
    // `proxiima_core.projection` alone and joins a sidecar only to hydrate
    // the snippet of a row that already made the page.
    rank_source: RankSource::Projection,
};

/// Where the words of every Goal are, whichever spiice declares its schema: one
/// row for each version, in the shape of a projection table. Its trigger on
/// `goal` writes it, so no Goal write can leave it out.
pub const GOAL_PROJECTION: ProjectionSpec = ProjectionSpec {
    table: "proxiima_core.goal_projection",
    index: "goal_projection_owner_tsv_gin",
    ..CORE_PROJECTION
};

/// A Goal never transfers. The refusal is held in three places, with the
/// DDL leg in the trigger that freezes `goal_head.owner_id`.
const GOAL_NOT_TRANSFERABLE: TransferRule = TransferRule::NotTransferable {
    why: "a goal series cannot change owner: goal intent remains with its owner, \
          hard-context memory set and tool grants are the receiving owner's \
          authority, not the goal's",
    enforced_by: &[
        Enforcement::EngineRefusal {
            at: "core/src/engine/access_admin.rs::Engine::transfer_to_owner",
        },
        Enforcement::StorageBackstop {
            at: "storage-pg/src/access/transfer.rs::transfer_to_owner",
        },
        Enforcement::Trigger(DbTrigger {
            relation: "proxiima_core.goal_head",
            name: "goal_head_t_only",
        }),
    ],
};

/// A memory sidecar keyed on `memory.t`: nothing to re-home, because the
/// Memory carries the owner. A `None` `owner_column` is the claim.
pub(crate) const fn memory_sidecar(
    table: &'static str,
    lexical_language_column: Option<&'static str>,
    completeness: Option<DbConstraint>,
) -> Surface {
    Surface {
        table,
        key: KeyShape::MemoryT { column: "t" },
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByKey,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::DumpThenDelete,
        lexical_language_column,
        counter: CounterRule::Counted("sidecar_rows"),
        completeness,
    }
}

const fn t_fkey(relation: &'static str, name: &'static str) -> DbConstraint {
    DbConstraint { relation, name }
}

// ── Schemas ─────────────────────────────────────────────────────────────

const WRITE_ACT_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "write-act", 1),
    kind: PayloadKind::Fact,
    sidecar_table: Some("proxiima_core.write_act_v1"),
    search: SearchProjectionDecl::None {
        why: "an episode token is two columns — t and episode_id — and neither is text",
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never {
        why: "an episode token has no content; its render is a template",
    },
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[memory_sidecar(
        "proxiima_core.write_act_v1",
        None,
        Some(t_fkey("proxiima_core.write_act_v1", "write_act_v1_t_fkey")),
    )],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

/// A protocol lifecycle Fact keyed on `memory.t`, without search, embedding, or transfer.
const GOAL_CHANGE_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "goal-change", 1),
    kind: PayloadKind::Fact,
    sidecar_table: Some("proxiima_core.goal_change_v1"),
    search: SearchProjectionDecl::None {
        why: "a goal change is ids and two closed enums, none of it text; \
              the goal's own title is what search finds",
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never {
        why: "a goal change has no content; its render is a template",
    },
    transfer: TransferRule::NotTransferable {
        why: "a goal change cannot change owner: it names its Goal's versions, \
              which stay with their owner, and it is read where that Goal is \
              (`Proxiima.Goals.changeFactRead`)",
        enforced_by: &[
            Enforcement::EngineRefusal {
                at: "core/src/engine/access_admin.rs::Engine::transfer_to_owner",
            },
            Enforcement::StorageBackstop {
                at: "storage-pg/src/access/transfer.rs::transfer_to_owner",
            },
        ],
    },
    provenance: Provenance::None,
    surfaces: &[memory_sidecar(
        "proxiima_core.goal_change_v1",
        None,
        Some(t_fkey(
            "proxiima_core.goal_change_v1",
            "goal_change_v1_t_fkey",
        )),
    )],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

const AGENT_NOTE_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "agent-note", 1),
    kind: PayloadKind::Fact,
    sidecar_table: Some("proxiima_core.agent_note_v1"),
    search: SearchProjectionDecl::Projected {
        fields: &[
            WeightedField {
                column: "title",
                kind: ColumnKind::Text,
                weight: WEIGHT_UNIFORM,
            },
            WeightedField {
                column: "body",
                kind: ColumnKind::Text,
                weight: WEIGHT_UNIFORM,
            },
            WeightedField {
                column: "tags",
                kind: ColumnKind::TextArray,
                weight: WEIGHT_UNIFORM,
            },
        ],
        tag_column: Some("tags"),
        language: LanguagePolicy::PerRow {
            column: "lexical_language",
        },
        bands: BANDS,
        substring: SubstringArm::MemoryFirstNestedLoop,
        recall: RecallSearch::Searched,
    },
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("embed_text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[memory_sidecar(
        "proxiima_core.agent_note_v1",
        None,
        Some(t_fkey(
            "proxiima_core.agent_note_v1",
            "agent_note_v1_t_fkey",
        )),
    )],
    natural_key_columns: crate::NaturalKeyDeclaration::of::<crate::AgentNoteV1>(),
};

/// A decision is found by its statement and by the sentences its space may
/// read: `given_text` holds the words of the filled rows and nothing else
/// (`Proxiima.Decisions.foundByWords`). Its vector is made of the statement
/// alone.
const DECISION_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "decision", 1),
    kind: PayloadKind::Fact,
    sidecar_table: Some("proxiima_core.decision_v1"),
    search: SearchProjectionDecl::Projected {
        fields: &[
            WeightedField {
                column: "statement",
                kind: ColumnKind::Text,
                weight: WEIGHT_UNIFORM,
            },
            WeightedField {
                column: "given_text",
                kind: ColumnKind::SearchOnlyText,
                weight: WEIGHT_UNIFORM,
            },
        ],
        tag_column: None,
        language: LanguagePolicy::PerRow {
            column: "lexical_language",
        },
        bands: BANDS,
        substring: SubstringArm::MemoryFirstNestedLoop,
        recall: RecallSearch::Searched,
    },
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("embed_text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[
        memory_sidecar(
            "proxiima_core.decision_v1",
            None,
            Some(t_fkey("proxiima_core.decision_v1", "decision_v1_t_fkey")),
        ),
        // What every reader of the memory gets, the audience of a Goal
        // included. No memory is stamped with this table, so the erase of a
        // version finds the row by its key
        // (`Proxiima.ErasureExport.versionEraseDeletesKept`).
        Surface {
            forget: ForgetRule::Keep {
                why: "a forgotten decision can be restored with what it says",
            },
            ..memory_sidecar(
                "proxiima_core.decision_statement",
                None,
                Some(t_fkey(
                    "proxiima_core.decision_statement",
                    "decision_statement_t_fkey",
                )),
            )
        },
        // The sentence as the decision's space has it. A move out of a
        // personal space blanks the row in the transaction that moves it
        // (`Proxiima.Decisions.afterMove`).
        Surface {
            table: "proxiima_core.decision_sentence",
            key: KeyShape::MemoryT { column: "t" },
            owner_column: Some("owner_id"),
            transfer: TransferRule::Follow,
            erase: EraseRule::ByKey,
            export: ExportRule::Rows,
            import: ImportRule::Taken,
            forget: ForgetRule::Keep {
                why: "a later version still rests on a sentence a forgotten version introduced",
            },
            lexical_language_column: None,
            counter: CounterRule::Counted("decision_sentences"),
            completeness: Some(t_fkey(
                "proxiima_core.decision_sentence",
                "decision_sentence_t_fkey",
            )),
        },
        Surface {
            table: "proxiima_core.decision_sentence_original",
            key: KeyShape::Custom(&["t", "slot"]),
            owner_column: Some("owner_id"),
            transfer: TransferRule::RetainAtSource {
                why: "the original belongs to the person who said the sentence, wherever \
                      the decision goes",
            },
            erase: EraseRule::ByOwner,
            export: ExportRule::Rows,
            import: ImportRule::TakenWithVersion {
                column: "t",
                why: "a person's export carries their originals of a decision a group \
                      holds, without the decision",
            },
            forget: ForgetRule::Keep {
                why: "the original stays with its sentence, which a later version may rest on",
            },
            lexical_language_column: None,
            counter: CounterRule::Counted("decision_sentence_originals"),
            completeness: Some(t_fkey(
                "proxiima_core.decision_sentence_original",
                "decision_sentence_original_sentence_fkey",
            )),
        },
    ],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

/// Utterances are a search surface with core's band set. Recall's question
/// search leaves them out of its sketches: a recall and a search with a query
/// answer the turns they match apart, in `conversations`, and a search naming
/// their `schema_id` pages them.
const UTTERANCE_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "utterance", 1),
    kind: PayloadKind::Fact,
    sidecar_table: Some("proxiima_core.utterance_v1"),
    search: SearchProjectionDecl::Projected {
        fields: &[WeightedField {
            column: "text",
            kind: ColumnKind::Text,
            weight: WEIGHT_UNIFORM,
        }],
        tag_column: None,
        language: LanguagePolicy::PerRow {
            column: "lexical_language",
        },
        bands: BANDS,
        substring: SubstringArm::MemoryFirstNestedLoop,
        recall: RecallSearch::LeftOut {
            why: "raw conversation turns are written in bulk and would fill recall's few \
                  places before the notes and conclusions; core_recall and \
                  core_search_memories answer them apart, in conversations",
        },
    },
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("embed_text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[memory_sidecar(
        "proxiima_core.utterance_v1",
        None,
        Some(t_fkey("proxiima_core.utterance_v1", "utterance_v1_t_fkey")),
    )],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

/// An upload is found by its file name, which the upload write indexes under
/// [`crate::UploadV1::LEXICAL_LANGUAGE`] so it matches as typed.
const UPLOAD_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "upload", 1),
    kind: PayloadKind::Fact,
    sidecar_table: Some("proxiima_core.upload_v1"),
    search: SearchProjectionDecl::Projected {
        fields: &[WeightedField {
            column: "filename",
            kind: ColumnKind::Text,
            weight: WEIGHT_UNIFORM,
        }],
        tag_column: None,
        language: LanguagePolicy::PerRow {
            column: "lexical_language",
        },
        bands: BANDS,
        substring: SubstringArm::MemoryFirstNestedLoop,
        recall: RecallSearch::Searched,
    },
    embedding: EmbeddingRecipe::Never {
        why: "the Fact is a receipt; the bytes are the blob. Tens of thousands of \
              renders off one template are mutual near-neighbours, which is a \
              retrieval problem before it is a bill",
    },
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[memory_sidecar(
        "proxiima_core.upload_v1",
        None,
        Some(t_fkey("proxiima_core.upload_v1", "upload_v1_t_fkey")),
    )],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

const AGENT_DERIVATION_SEARCH: SearchProjectionDecl = SearchProjectionDecl::Projected {
    fields: &[
        WeightedField {
            column: "title",
            kind: ColumnKind::Text,
            weight: WEIGHT_UNIFORM,
        },
        WeightedField {
            column: "body",
            kind: ColumnKind::Text,
            weight: WEIGHT_UNIFORM,
        },
        WeightedField {
            column: "tags",
            kind: ColumnKind::TextArray,
            weight: WEIGHT_UNIFORM,
        },
    ],
    tag_column: Some("tags"),
    language: LanguagePolicy::PerRow {
        column: "lexical_language",
    },
    bands: BANDS,
    substring: SubstringArm::MemoryFirstNestedLoop,
    recall: RecallSearch::Searched,
};

const AGENT_DERIVATION_SURFACE: Surface = memory_sidecar(
    "proxiima_core.agent_derivation_v1",
    None,
    Some(t_fkey(
        "proxiima_core.agent_derivation_v1",
        "agent_derivation_v1_t_fkey",
    )),
);

/// Registered twice — once as Abstraction, once as Perspective — because one
/// payload type serves both layers. The registry keys on
/// `(schema_id, version, kind)`, so the contract does too.
const AGENT_DERIVATION_V1_A: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "agent-derivation", 1),
    kind: PayloadKind::Abstraction,
    sidecar_table: Some("proxiima_core.agent_derivation_v1"),
    search: AGENT_DERIVATION_SEARCH,
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("embed_text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::OriginEdges,
    surfaces: &[AGENT_DERIVATION_SURFACE],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

const AGENT_DERIVATION_V1_P: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "agent-derivation", 1),
    kind: PayloadKind::Perspective,
    sidecar_table: Some("proxiima_core.agent_derivation_v1"),
    search: AGENT_DERIVATION_SEARCH,
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("embed_text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::OriginEdges,
    // The Abstraction registration owns the surface: one table, declared
    // once, so erase and forget cannot delete it twice.
    surfaces: &[],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

/// An interpretation grounds through payload columns and writes no `origin`
/// rows, so the lineage walk does not reach its subjects through `origins[]`.
/// Its other-store subjects are `reference` rows of `memory_external_origin`.
/// A declaration says so, rather than a call-site choice.
const INTERPRETATION_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "interpretation", 1),
    kind: PayloadKind::Perspective,
    sidecar_table: Some("proxiima_core.interpretation_v1"),
    search: SearchProjectionDecl::Projected {
        fields: &[WeightedField {
            column: "claim",
            kind: ColumnKind::Text,
            weight: WEIGHT_UNIFORM,
        }],
        tag_column: None,
        language: LanguagePolicy::PerRow {
            column: "lexical_language",
        },
        bands: BANDS,
        substring: SubstringArm::MemoryFirstNestedLoop,
        recall: RecallSearch::Searched,
    },
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("embed_text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    // Only the ID column is traversed; the other column holds kinds.
    provenance: Provenance::PayloadOnly {
        subject_columns: &["subject_memory_ids"],
    },
    surfaces: &[memory_sidecar(
        "proxiima_core.interpretation_v1",
        None,
        Some(t_fkey(
            "proxiima_core.interpretation_v1",
            "interpretation_v1_t_fkey",
        )),
    )],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

const GOAL_SEARCHED_BY_CORE: &str = "core searches the title and text of every Goal in \
     proxiima_core.goal_projection; the payload adds no words";

const SIMPLE_TEXT_GOAL_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "simple-text", 1),
    kind: PayloadKind::Goal,
    sidecar_table: None,
    search: SearchProjectionDecl::None {
        why: GOAL_SEARCHED_BY_CORE,
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never {
        why: "nothing beside the title and text every Goal is embedded from",
    },
    transfer: GOAL_NOT_TRANSFERABLE,
    provenance: Provenance::None,
    surfaces: &[],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

const TASK_GOAL_V1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE_ID, "task", 1),
    kind: PayloadKind::Goal,
    sidecar_table: Some("proxiima_core.task_goal_v1"),
    search: SearchProjectionDecl::None {
        why: GOAL_SEARCHED_BY_CORE,
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never {
        why: "nothing beside the title and text every Goal is embedded from",
    },
    transfer: GOAL_NOT_TRANSFERABLE,
    provenance: Provenance::None,
    surfaces: &[Surface {
        table: "proxiima_core.task_goal_v1",
        key: KeyShape::GoalT { column: "t" },
        owner_column: None,
        transfer: GOAL_NOT_TRANSFERABLE,
        erase: EraseRule::ByKey,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "a forgotten Goal keeps its rows: the row policy of `goal` hides them \
                  with it. Only owner erase ever removes a goal",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("sidecar_rows"),
        completeness: Some(t_fkey("proxiima_core.task_goal_v1", "task_goal_v1_t_fkey")),
    }],
    natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
};

/// Cited objects carry no sidecar of their own in core: the citation is
/// `memory.blob_id`, and the artefact's typed description lives on the
/// blob row.
const fn citation_schema(name: &'static str, why: &'static str) -> SchemaContract {
    SchemaContract {
        id: SchemaRef::new(SPIICE_ID, name, 1),
        kind: PayloadKind::CitedObject,
        sidecar_table: None,
        search: SearchProjectionDecl::None {
            why,
            tag_column: None,
        },
        embedding: EmbeddingRecipe::Never { why },
        transfer: TransferRule::StaysOnKey,
        provenance: Provenance::None,
        surfaces: &[],
        natural_key_columns: crate::NaturalKeyDeclaration::EMPTY,
    }
}

const UPLOADED_BLOB_V1: SchemaContract = citation_schema(
    "uploaded-blob",
    "a cited object is not a memory; it carries no embed or search surface",
);

// ── Spiice-#0 state surfaces (not memory sidecars) ──────────────────────

/// The cited blobs, and the upload receipts that hold their bytes.
pub(crate) const BLOBS_TABLE: &str = "proxiima_core.blob";
pub(crate) const UPLOADS_TABLE: &str = "proxiima_core.blob_uploads";

/// The mint floor an owner import carries outside the two version spines.
pub(crate) const CONVERSATION_ERASE_BOUND: (&str, &str) =
    ("proxiima_core.erased_conversation", "until_t");

const STATE_SURFACES: &[Surface] = &[
    Surface {
        table: "proxiima_core.goal",
        key: KeyShape::GoalT { column: "t" },
        owner_column: Some("owner_id"),
        transfer: GOAL_NOT_TRANSFERABLE,
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "a forget marks every version of the series and keeps the rows, \
                  so a restore finds them",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("goals"),
        // No CHECK to name: the DDL backstop is the goal_head_t_only
        // trigger, which TransferRule::NotTransferable names directly.
        completeness: None,
    },
    Surface {
        table: "proxiima_core.goal_replay_declaration",
        key: KeyShape::GoalT { column: "goal_t" },
        owner_column: None,
        transfer: GOAL_NOT_TRANSFERABLE,
        erase: EraseRule::ByKey,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.goal",
            why: "request replay metadata is protocol bookkeeping over the goal series the \
                  bundle carries, not portable owner content",
        },
        import: ImportRule::NotWritten {
            why: "an import carries memory, not authority: a request is replayed only at the store \
                  that admitted it, and the imported goal keeps its key, so the same request sent \
                  here answers a conflict",
        },
        forget: ForgetRule::Keep {
            why: "a repeated request answers what it wrote, also when a Memory it \
                  names or the Goal itself is forgotten",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "one replay row accounts for no entity beyond its Goal",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.goal_head",
        key: KeyShape::Custom(&["handle"]),
        owner_column: Some("owner_id"),
        transfer: GOAL_NOT_TRANSFERABLE,
        erase: EraseRule::ByOwner,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.goal",
            why: "the head is derivable from the goal series",
        },
        import: ImportRule::Rebuilt(Rebuild::SeriesHead),
        forget: ForgetRule::Keep {
            why: "the head carries the mark of the series and is hidden with it",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the head is a POINTER into `goal`, not a row of its own: \
                  counting it would report every goal twice on one receipt",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.goal_access_grant",
        key: KeyShape::GoalHandle {
            column: "goal_handle",
            trailing: &["subject_id"],
        },
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Cascade {
            via: DbConstraint {
                relation: "proxiima_core.goal_access_grant",
                name: "goal_access_grant_goal_handle_fkey",
            },
        },
        export: ExportRule::Rows,
        import: ImportRule::Left {
            why: "who may act on or read the owner's goals and memories is the receiving store's decision, so an import never grants it",
        },
        forget: ForgetRule::Keep {
            why: "a grant opens nothing while its Goal is forgotten, and a restore \
                  brings it back as it then stands",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "audience authority is not a memory or Goal admission",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.goal_memory_publication",
        key: KeyShape::Custom(&["goal_handle", "memory_t"]),
        owner_column: Some("source_owner"),
        transfer: TransferRule::RetainAtSource {
            why: "publication consent remains attributed to the source owner when the memory moves",
        },
        erase: EraseRule::ByOwner,
        export: ExportRule::Allowlist(&[
            "goal_handle",
            "memory_t",
            "source_owner",
            "source_generation",
            "controller_generation",
            "permitted_use",
            "published_by",
            "cited_upload_id",
        ]),
        import: ImportRule::Left {
            why: "who may act on or read the owner's goals and memories is the receiving store's decision, so an import never grants it",
        },
        forget: ForgetRule::Keep {
            why: "publication consent is not memory payload and remains until its inverse erase",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("goal_memory_publications"),
        completeness: Some(DbConstraint {
            relation: "proxiima_core.goal_memory_publication",
            name: "goal_memory_publication_source_owner_fkey",
        }),
    },
    Surface {
        table: "proxiima_core.goal_work_binding",
        key: KeyShape::Custom(&["goal_handle", "memory_handle"]),
        owner_column: Some("source_owner"),
        transfer: TransferRule::RetainAtSource {
            why: "a same-owner work binding remains with the source owner when authority changes",
        },
        erase: EraseRule::ByOwner,
        export: ExportRule::Allowlist(&[
            "goal_handle",
            "memory_handle",
            "source_owner",
            "source_generation",
            "controller_generation",
            "bound_by",
        ]),
        import: ImportRule::Left {
            why: "who may act on or read the owner's goals and memories is the receiving store's decision, so an import never grants it",
        },
        forget: ForgetRule::Keep {
            why: "work authority is not memory payload and remains until its inverse erase",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("goal_work_bindings"),
        completeness: Some(DbConstraint {
            relation: "proxiima_core.goal_work_binding",
            name: "goal_work_binding_source_owner_fkey",
        }),
    },
];

// ── Kernel surfaces ─────────────────────────────────────────────────────
//
// The kernel is explicitly not a spiice, but its relations still need a
// declared transfer/erase/export/forget rule somewhere a registry walk can
// reach. Spiice #0 speaks for them because it is the non-removable spiice;
// no other spiice may declare a `proxiima_core.*` surface.

const KERNEL_SURFACES: &[Surface] = &[
    Surface {
        table: "proxiima_core.goal_motivation_index",
        key: KeyShape::Custom(&["goal_t", "perspective_t"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Cascade {
            via: DbConstraint {
                relation: "proxiima_core.goal_motivation_index",
                name: "goal_motivation_index_goal_t_fkey",
            },
        },
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.goal",
            why: "reverse lookup derived from Goal.motivated_by",
        },
        import: ImportRule::NotWritten {
            why: "the goal insert trigger indexes every motivation the goal carries",
        },
        forget: ForgetRule::Keep {
            why: "the lookup names ids alone and stays with the hidden Goal version",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the lookup is maintained by a Goal trigger and removed by cascade",
        },
        completeness: None,
    },
    Surface {
        table: GOAL_PROJECTION.table,
        key: KeyShape::GoalT {
            column: "memory_id",
        },
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Cascade {
            via: DbConstraint {
                relation: GOAL_PROJECTION.table,
                name: "goal_projection_memory_id_fkey",
            },
        },
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.goal",
            why: "the lexical index of the Goal's title and text",
        },
        import: ImportRule::NotWritten {
            why: "the goal insert trigger writes the search row of every version",
        },
        forget: ForgetRule::Keep {
            why: "the Goal's own trigger removes the search row when its version is \
                  forgotten and writes it again when it is restored",
        },
        lexical_language_column: Some("lexical_language"),
        counter: CounterRule::Uncounted {
            why: "a derived index, maintained by a Goal trigger and removed by cascade",
        },
        completeness: Some(DbConstraint {
            relation: GOAL_PROJECTION.table,
            name: "goal_projection_memory_id_fkey",
        }),
    },
    Surface {
        table: "proxiima_core.memory",
        key: KeyShape::MemoryT { column: "t" },
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        erase: EraseRule::ByKey,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::DumpThenDelete,
        // The Memory row itself carries no text and no `lexical_language`:
        // ranking happens in the sidecars and in `sketch`.
        lexical_language_column: None,
        counter: CounterRule::Counted("memories"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.memory_head",
        key: KeyShape::Custom(&["handle"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        // NOT a cascade: the constraint `memory.handle ->
        // memory_head.handle` points the OTHER way and is `NO ACTION`, so it
        // forces the series rows to be deleted first and never removes the
        // head. The head is rewound to the surviving newest `t` and deleted
        // when the series is empty — an explicit statement, named by
        // `owner_erase`'s leg table.
        erase: EraseRule::ByOwner,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "the head is derivable from the memory series",
        },
        import: ImportRule::Rebuilt(Rebuild::SeriesHead),
        forget: ForgetRule::Keep {
            why: "the head is rewound to the surviving newest t and deleted only when \
                  the series empties, which no generated leg can express; the erase \
                  reaches this table through its bespoke leg",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the head is a POINTER into `memory`, and the erase deletes it \
                  through the same statement that takes the series it names",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.publication_counter",
        key: KeyShape::Custom(&["handle"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        // Keyed on the series handle with no FK to the head: the position
        // must survive anything that rewrites or drops the head. Owner erase deletes it with the series it counts,
        // through its bespoke leg.
        erase: EraseRule::ByOwner,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "a delivery position, not owner data; the exported events carry it",
        },
        import: ImportRule::NotWritten {
            why: "an import replays no publication: the receiving store publishes what is written to it from then on",
        },
        forget: ForgetRule::Keep {
            why: "the position must outlive a forget so a restored series never reuses \
                  one; only owner erase removes it",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "a delivery position kept beside the series, not a memory",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.erased_pin_target",
        key: KeyShape::EntityT { column: "t" },
        // This is an owner-free historical witness. It is not a Memory
        // sidecar and must not enter the spiice_surface stamp registry.
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "a hard-erase witness is permanent technical metadata",
        },
        export: ExportRule::Excluded {
            why: "export must not disclose historical erasure metadata",
        },
        import: ImportRule::NotWritten {
            why: "an erase witness records an erase this store ran",
        },
        forget: ForgetRule::Keep {
            why: "forget only marks the memory, restore clears the mark, and neither \
                  creates a witness",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the witness is not an owned entity or a counted sidecar row",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.sketch",
        // A memory t OR a goal t, in one column, with no discriminator —
        // which is exactly what `EntityT` names, and what `Custom` (the arm
        // for a key this crate cannot reason about at all) does not.
        key: KeyShape::EntityT { column: "t" },
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        erase: EraseRule::ByKey,
        export: ExportRule::Allowlist(&["t", "owner_id", "kind", "text"]),
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "the sketch is the only copy of a memory's rendered text, which a \
                  restore needs back; every sketch read joins a live memory or Goal \
                  with the same t, so a forgotten one's is not returned. A Goal \
                  keeps its title itself, so its forget deletes the sketch",
        },
        // The sketch has no reader: the search verb scans exactly the four
        // declared sidecars, and export strips the column.
        lexical_language_column: None,
        // Counted under `sketches` by the named sketch leg in owner erase,
        // which records how many rows it deleted.
        counter: CounterRule::Counted("sketches"),
        // No FK: `t` is a Memory t OR a Goal t, and there is no constraint
        // that can span two home tables.
        completeness: None,
    },
    Surface {
        table: "proxiima_core.embeddings",
        key: KeyShape::EntityT {
            column: "entity_id",
        },
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        erase: EraseRule::ByKey,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "a vector is a derived index over text the bundle already carries",
        },
        import: ImportRule::NotWritten {
            why: "vectors are rebuilt under the receiving store's own models by the embedding reconcile pass",
        },
        forget: ForgetRule::DeleteWithMemory,
        lexical_language_column: None,
        counter: CounterRule::Counted("embeddings"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.embedding_heads",
        key: KeyShape::EntityT {
            column: "entity_id",
        },
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        erase: EraseRule::ByKey,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "derived index bookkeeping over the memory and Goal text the bundle carries",
        },
        import: ImportRule::NotWritten {
            why: "vectors are rebuilt under the receiving store's own models by the embedding reconcile pass",
        },
        forget: ForgetRule::DeleteWithMemory,
        lexical_language_column: None,
        counter: CounterRule::Counted("embeddings"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.embedding_jobs",
        key: KeyShape::EntityT {
            column: "entity_id",
        },
        owner_column: Some("owner_id"),
        transfer: TransferRule::Follow,
        erase: EraseRule::ByKey,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "queue state for vectors the memory and Goal text rebuilds, not owner data",
        },
        import: ImportRule::NotWritten {
            why: "vectors are rebuilt under the receiving store's own models by the embedding reconcile pass",
        },
        forget: ForgetRule::DeleteWithMemory,
        lexical_language_column: None,
        counter: CounterRule::Counted("embedding_jobs"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.embedding_route_revisions",
        key: KeyShape::OwnerId,
        owner_column: Some("owner_id"),
        // The floor is the Owner's route, not a memory's: a moved series
        // queues under its destination's own floor.
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "monotonic routing-epoch fence bookkeeping, not owner content: the floor \
                  never drops across an erase (matching proxiima_core.owners, which outlives \
                  erase) so a lagging route cannot regress an owner's minimum revision or \
                  recreate a row an erase claimed to delete",
        },
        export: ExportRule::Excluded {
            why: "routing-epoch fence bookkeeping, not owner content",
        },
        import: ImportRule::NotWritten {
            why: "the receiving store sets its own caps, accounts and configuration",
        },
        forget: ForgetRule::Keep {
            why: "the floor belongs to the Owner's route, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "one routing row per Owner, not an owned entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.embedding_catch_ups",
        key: KeyShape::OwnerId,
        owner_column: Some("owner_id"),
        // A catch-up is the Owner's route debt: a moved series queues under
        // its destination's own route.
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "embedding catch-up bookkeeping for vectors the memory and Goal text rebuilds, not owner data",
        },
        import: ImportRule::NotWritten {
            why: "vectors are rebuilt under the receiving store's own models by the embedding reconcile pass",
        },
        forget: ForgetRule::Keep {
            why: "a catch-up belongs to the Owner's route, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "embedding catch-up bookkeeping, not an owned entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.holder_cap",
        key: KeyShape::Custom(&["holder_id"]),
        owner_column: Some("holder_id"),
        // The cap is the host's limit on a person, not on a series: a moved
        // series counts against whoever holds it at its destination.
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "the host's limit on a person, not owner content: it outlives an erase \
                  (matching proxiima_core.owners) so an erased person who writes again \
                  meets the same cap",
        },
        export: ExportRule::Excluded {
            why: "the host's own configuration of the person, not owner content",
        },
        import: ImportRule::NotWritten {
            why: "the receiving store sets its own caps, accounts and configuration",
        },
        forget: ForgetRule::Keep {
            why: "the cap belongs to the person, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "one limit row per person, not an owned entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.space_cap",
        key: KeyShape::Custom(&["space_id"]),
        owner_column: Some("space_id"),
        // The cap is the host's limit on a space: a moved series counts
        // against the space it lands in.
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "the host's limit on a space, not owner content: it outlives an erase \
                  (matching proxiima_core.owners) so a space written again meets the same cap",
        },
        export: ExportRule::Excluded {
            why: "the host's own configuration of the space, not owner content",
        },
        import: ImportRule::NotWritten {
            why: "the receiving store sets its own caps, accounts and configuration",
        },
        forget: ForgetRule::Keep {
            why: "the cap belongs to the space, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "one limit row per space, not an owned entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.group_account",
        key: KeyShape::Custom(&["group_id"]),
        owner_column: Some("group_id"),
        // The account is the host's choice for the group, not for a series.
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "the host's choice of whom the group's memories count against, not owner \
                  content: it outlives an erase like the group's memberships",
        },
        export: ExportRule::Excluded {
            why: "the host's own configuration of the group, not owner content",
        },
        import: ImportRule::NotWritten {
            why: "the receiving store sets its own caps, accounts and configuration",
        },
        forget: ForgetRule::Keep {
            why: "the account belongs to the group, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "one row per group, not an owned entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.ingest_keys",
        key: KeyShape::MemoryT { column: "t" },
        owner_column: Some("owner_id"),
        transfer: TransferRule::Drop {
            why: "a receipt proves admission by THIS owner. It does not travel, so a \
                  received series has structurally zero receipts and 'receipts' is not \
                  a complete audit trail for transferred content",
        },
        erase: EraseRule::ByKey,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "forgetting a version does not un-admit it: the receipt proves this \
                  owner accepted this (source, ingest_key) and stays until the version \
                  is erased, which is what lets a re-ingest of the same key answer \
                  that it is forgotten instead of writing it again",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("receipts"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.memory_external_origin",
        // Other-store edges of a memory: (t, remote memory UUID, edge_kind),
        // `origin` for a derivation's sources, `reference` for an
        // interpretation's subjects (#480), `read` for the host read set
        // (#677).
        // No owner column; the owner policy finds the owner through the
        // memory, live OR forgotten, so every verb reaches the rows of a
        // forgotten memory too (#478, #488).
        key: KeyShape::MemoryT { column: "t" },
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByKey,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "an other-store origin stays with the forgotten memory it describes, \
                  hidden with it; a restore shows it again",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("external_origins"),
        // The remote target has no local FK. See `Proxiima.ForgetRestore.retainedOnForget`.
        completeness: None,
    },
    Surface {
        table: "proxiima_core.publication_outbox",
        key: KeyShape::MemoryT { column: "t" },
        owner_column: Some("owner_id"),
        // The captured event names the owner it was captured for, and that
        // is the owner it stays attributed to: a series that changes hands
        // does not retroactively make an already-captured event the
        // destination's to deliver, and re-homing it would put one owner's
        // payload on another owner's stream.
        transfer: TransferRule::RetainAtSource {
            why: "a captured event is a delivery obligation of the owner it was captured \
                  for; the Fact moves, the event that already described it does not",
        },
        // Forget retains the admission and cancels undelivered lanes.
        // Erasure follows the owner captured on the publication, which can differ
        // from the admission's current owner after transfer.
        erase: EraseRule::ByOwner,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "a derived delivery copy of a typed Fact the export already carries; \
                  exporting it would hand the subject the same content twice, once in a \
                  transport envelope naming this installation",
        },
        import: ImportRule::NotWritten {
            why: "an import replays no publication: the receiving store publishes what is written to it from then on",
        },
        forget: ForgetRule::Keep {
            why: "the generic forget leg leaves the record alone: forget's own outbox \
                  step cancels a forgotten Fact's undelivered lanes, and the record when \
                  no lane is left, while what consumers already received stays \
                  delivered; restore does not re-enqueue",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("publications"),
        // Deliberately NO FK to memory: the row must outlive an erase of
        // the memory row until its own leg runs. Completeness rests on owner_id -> owners,
        // exactly as the other owner-pinned surfaces do for the same reason.
        completeness: Some(DbConstraint {
            relation: "proxiima_core.publication_outbox",
            name: "publication_outbox_owner_id_fkey",
        }),
    },
    Surface {
        table: "proxiima_core.publication_delivery",
        // Delivery bookkeeping of one outbox record, one lane per consumer:
        // no owner column and no content of its own.
        key: KeyShape::Custom(&["t", "consumer"]),
        owner_column: None,
        transfer: TransferRule::RetainAtSource {
            why: "a delivery lane follows its outbox record, which stays with the owner \
                  the event was captured for",
        },
        erase: EraseRule::Cascade {
            via: DbConstraint {
                relation: "proxiima_core.publication_delivery",
                name: "publication_delivery_t_fkey",
            },
        },
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.publication_outbox",
            why: "delivery state of a publication_outbox record, which the bundle derives \
                  from; it carries no content of its own",
        },
        import: ImportRule::NotWritten {
            why: "an import replays no publication: the receiving store publishes what is written to it from then on",
        },
        forget: ForgetRule::Keep {
            why: "the generic forget leg leaves the lanes alone: forget's own outbox \
                  step deletes a forgotten Fact's undelivered lanes and keeps the \
                  delivered ones",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "removed by its outbox record's cascade; the record is counted under \
                  publications",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.schema_evolution_publication",
        key: KeyShape::MemoryT { column: "memory_t" },
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Cascade {
            via: DbConstraint {
                relation: "proxiima_core.schema_evolution_publication",
                name: "schema_evolution_publication_memory_t_fkey",
            },
        },
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "payload-free capture identity mapping of the replacement memories",
        },
        import: ImportRule::NotWritten {
            why: "an import replays no publication: the receiving store publishes what is written to it from then on",
        },
        forget: ForgetRule::Keep {
            why: "the publication's existing lifecycle determines capture retention",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the mapped capture is counted by the publication erase leg",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.publication_origin",
        key: KeyShape::Custom(&["original_owner_id"]),
        owner_column: Some("original_owner_id"),
        // Original publication identity remains with its author across Fact
        // transfer. Exact-Fact and owner/source erases remove it explicitly.
        transfer: TransferRule::RetainAtSource {
            why: "publication origin records the immutable original owner",
        },
        erase: EraseRule::ByOwner,
        export: ExportRule::DerivedFrom {
            source: "proxiima_core.memory",
            why: "internal payload-free delivery identity of a Fact the bundle carries; not \
                  owner export content",
        },
        import: ImportRule::NotWritten {
            why: "an import replays no publication: the receiving store publishes what is written to it from then on",
        },
        forget: ForgetRule::Keep {
            why: "forgetting or pruning does not change original publication identity",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("publication_origins"),
        completeness: Some(DbConstraint {
            relation: "proxiima_core.publication_origin",
            name: "publication_origin_original_owner_id_fkey",
        }),
    },
    Surface {
        table: BLOBS_TABLE,
        key: KeyShape::BlobId { column: "blob_id" },
        owner_column: Some("owner_id"),
        // The dedupe arm: a blob shared across owners gives the destination
        // its own row over the same object.
        //
        // `blob_uploads.blob_id` is deliberately NOT in `remaps`, because it
        // is never repointed at another blob row: the in-place case moves
        // the upload row's OWNER and leaves its `blob_id` alone, and the
        // dedupe case INSERTs a fresh mounted row already naming the
        // destination's new blob. `remaps` is the list of referring columns
        // a generated UPDATE repoints, and there are two.
        transfer: TransferRule::FollowOrDedupe {
            dedupe_key: &["owner_id", "schema_id", "content_hash"],
            remaps: &["memory.blob_id"],
        },
        erase: EraseRule::ByOwner,
        export: ExportRule::Allowlist(&["blob_id", "schema_id", "content_hash"]),
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "the citation outlives a forget of the Fact that names it",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("blobs"),
        completeness: None,
    },
    Surface {
        table: UPLOADS_TABLE,
        key: KeyShape::Custom(&["upload_id"]),
        owner_column: Some("owner_id"),
        // Moves with the blob row it describes: the read path requires both
        // to name the same owner.
        transfer: TransferRule::Follow,
        erase: EraseRule::ByOwner,
        export: ExportRule::Allowlist(&[
            "upload_id",
            "blob_id",
            "filename",
            "mime",
            "expected_byte_len",
            "status",
            "sha256",
            "content_hash",
            "expires_at",
            "completed_at",
            "aborted_at",
            "mounted_from_upload_id",
        ]),
        // The export leaves out where the source store held the bytes. An
        // import writes a completed receipt at the place its own object
        // store gives the archive's file, and leaves the rest out
        // (`crate::owner_inverse::ImportFile`).
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "upload coordination outlives the Fact",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("blob_uploads"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.content",
        key: KeyShape::Custom(&["content_id"]),
        owner_column: Some("owner_id"),
        // Ensure a destination-owned row, remap the referring columns, GC
        // the orphan. `content` has an orphan and nothing else, while `blob`
        // also has an object in S3 that two owners may now name.
        transfer: TransferRule::FollowOrDedupe {
            dedupe_key: &["owner_id", "schema_id", "content_hash"],
            remaps: &["memory.content_id"],
        },
        // NOT a cascade: `gc_unreferenced_content` is a Rust function, not a
        // constraint, so a `Cascade` claim naming it would be unfalsifiable
        // by the catalog. The row is reached through the selection set for
        // its key and deleted only when no surviving admission still names
        // it — the refcount guard `owner_erase`'s leg table records.
        erase: EraseRule::ByKey,
        export: ExportRule::Allowlist(&["content_id", "schema_id", "content_hash"]),
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "many admissions may share one ContentId",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "content is refcounted and shared: the rows an owner erase \
                  destroys here are the ones NO surviving owner still cites, \
                  which is a number about the deployment's deduplication and \
                  not about this owner",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.source_cursors",
        key: KeyShape::Custom(&["owner_id", "source"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "external ingest cursors are owner policy, not memory content",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("source_cursors"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.retention",
        key: KeyShape::Custom(&["owner_id", "schema_id"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "retention is owner policy, not memory content",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("retention"),
        completeness: None,
    },
    Surface {
        table: CONVERSATION_ERASE_BOUND.0,
        key: KeyShape::Custom(&["owner_id", "conversation_id"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "an erase bound belongs to the space's conversation, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "erasure write guard removed with the whole space, not an owned memory entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.erased_utterance_key",
        key: KeyShape::Custom(&["owner_id", "source_id", "key_digest"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "erased key digests outlive erased turns until the whole space is erased",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "erasure write guard removed with the whole space, not an owned memory entity a receipt reports",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.delegated_authority_grants",
        key: KeyShape::Custom(&["delegation_id"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::Allowlist(&[
            "subject_user_id",
            "owner_id",
            "by",
            "via",
            "tool_name",
            "action_name",
            "read_ceiling",
            "write_ceiling",
            "goal_access",
            "administers",
            "expires_at",
            "issued_at",
            "revoked_at",
            "revoked_by_user_id",
        ]),
        import: ImportRule::Left {
            why: "who may act on or read the owner's goals and memories is the receiving store's decision, so an import never grants it",
        },
        forget: ForgetRule::Keep {
            why: "owner-level authority, never memory content",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("delegated_authority_grants"),
        completeness: None,
    },
    Surface {
        table: "proxiima_core.cold_purge_pending",
        // One debt per object in one store: the same key in two stores is
        // two obligations.
        key: KeyShape::Custom(&["object_store", "object_key"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        // The debt outlives the transaction that recorded it BY
        // CONSTRUCTION: the row is what survives a crash between commit and
        // destruction, so a generated statement here would destroy the queue
        // the erase itself enqueues into.
        erase: EraseRule::Never {
            why: "the purge queue is the erase's own outbox; the drain deletes the row \
                  once the object is destroyed, and an erase that deleted it would lose \
                  the bytes it promised to reclaim",
        },
        export: ExportRule::Excluded {
            why: "erase bookkeeping",
        },
        import: ImportRule::NotWritten {
            why: "a purge debt is owed by the store that held the object",
        },
        forget: ForgetRule::Keep {
            why: "the purge queue outlives the transaction that enqueued it",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "a work queue, not owned rows. Its entries are enqueued BY the \
                  erase and drained after it commits, so a count taken \
                  inside the transaction would report intent rather than \
                  destruction — `cold_object_purge_pending` on the outcome \
                  is where that number belongs",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.vector_index_debt",
        // One debt per vector key: an entity's chunks in one space.
        key: KeyShape::Custom(&["entity_id", "model_id", "dim"]),
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        // As the object purge queue: the debt outlives the transaction that
        // recorded it, and an erase settles its own before it commits.
        erase: EraseRule::Never {
            why: "the index debt is the head changes' own outbox; its drain deletes the row \
                  once the host index applied it, and an erase that deleted it would leave \
                  vectors in the index it promised to remove",
        },
        export: ExportRule::Excluded {
            why: "index bookkeeping",
        },
        import: ImportRule::NotWritten {
            why: "vectors are rebuilt under the receiving store's own models by the embedding reconcile pass",
        },
        forget: ForgetRule::Keep {
            why: "the debt a forget leaves outlives the transaction that recorded it",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "a work queue, not owned rows: a head change enqueues it and maintenance \
                  drains it after the change commits",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.removed_owners",
        key: KeyShape::OwnerId,
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "the erase writes it: the mark that the person is removed outlives the erase \
                  so a later write for them is refused",
        },
        export: ExportRule::Excluded {
            why: "the store's record that the person is removed, not owner content",
        },
        import: ImportRule::NotWritten {
            why: "a removal is this store's record; an import of a removed owner is refused",
        },
        forget: ForgetRule::Keep {
            why: "the mark belongs to the person, not to any one memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "one mark per removed person, which the erase writes and never deletes",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.owners",
        key: KeyShape::OwnerId,
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "erase never deletes the owners row: 20 core FKs point at it and the \
                  destination owner's row is minted inside the transfer transaction",
        },
        export: ExportRule::Excluded {
            why: "the owner is the bundle's subject, not one of its rows",
        },
        import: ImportRule::NotWritten {
            why: "the import registers its owner the way a first write does",
        },
        forget: ForgetRule::Keep {
            why: "the star centre",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the erase never deletes the owners row, so there is nothing to \
                  count; `EraseRule::Never` already says why",
        },
        completeness: None,
    },
    // A membership names TWO owners and belongs to neither exclusively, so
    // `owner_column` is `None` and means it: there is no column here whose
    // value makes the row somebody's to erase. This is the shape the
    // one-owner-one-column rule leaves for a many-to-many relation — its own
    // table, no owner of its own — not a surface with two owner columns.
    Surface {
        table: "proxiima_core.group_memberships",
        key: KeyShape::Custom(&["group_id", "member_user_id", "relation"]),
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "a membership is access topology, not owner content. Specialized \
                  person erase removes that person's written relations and the \
                  trigger-maintained projection; group abandonment reads this \
                  table and subgroup edges before erasure",
        },
        export: ExportRule::Excluded {
            why: "a membership is the group's row as much as the member's; \
                  exporting a personal owner's bundle would hand out the \
                  membership list of every group they belong to",
        },
        import: ImportRule::NotWritten {
            why: "membership and roles are the receiving store's; an import moves no one into a team",
        },
        forget: ForgetRule::Keep {
            why: "an access relation, not a memory: no forget reaches it",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "membership rows are access topology, not cognitive content; \
                  specialized owner erase accounts for its relation deletes",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.group_edges",
        key: KeyShape::Custom(&["child_group_id"]),
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "group topology is removed through membership commands, not generic owner erase",
        },
        export: ExportRule::Excluded {
            why: "edge rows are access topology, not owner content",
        },
        import: ImportRule::NotWritten {
            why: "membership and roles are the receiving store's; an import moves no one into a team",
        },
        forget: ForgetRule::Keep {
            why: "group topology is independent of forgetting memories",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "edge rows are not cognitive content",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.group_role_projection",
        key: KeyShape::Custom(&["member_user_id", "group_id"]),
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "trigger-maintained projection rows follow membership erasure",
        },
        export: ExportRule::Excluded {
            why: "derived access projection is not owner content",
        },
        import: ImportRule::NotWritten {
            why: "membership and roles are the receiving store's; an import moves no one into a team",
        },
        forget: ForgetRule::Keep {
            why: "projection rows are not memories",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "membership triggers maintain projection rows",
        },
        completeness: None,
    },
    Surface {
        table: "proxiima_core.group_lock_request",
        key: KeyShape::Custom(&["request_id"]),
        owner_column: None,
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::Never {
            why: "the lock gateway consumes each request in its transaction",
        },
        export: ExportRule::Excluded {
            why: "lock requests are control-plane input, not owner data",
        },
        import: ImportRule::NotWritten {
            why: "membership and roles are the receiving store's; an import moves no one into a team",
        },
        forget: ForgetRule::Keep {
            why: "lock requests are not memories",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the gateway consumes requests before they become durable rows",
        },
        completeness: None,
    },
];

// ── MCP surface ─────────────────────────────────────────────────────────

const TOOLS: &[ToolContract] = &[
    ToolContract {
        wire_name: tool::CORE_SEARCH_MEMORIES,
    },
    ToolContract {
        wire_name: tool::CORE_RECALL,
    },
    ToolContract {
        wire_name: tool::CORE_THINK,
    },
    ToolContract {
        wire_name: tool::CORE_MEMORY_SPACES,
    },
    ToolContract {
        wire_name: tool::CORE_REMEMBER,
    },
    ToolContract {
        wire_name: tool::CORE_DECIDE,
    },
    ToolContract {
        wire_name: tool::CORE_EPISODE_COMMIT,
    },
    ToolContract {
        wire_name: tool::CORE_FORGET,
    },
    ToolContract {
        wire_name: tool::CORE_RESTORE,
    },
    ToolContract {
        wire_name: tool::CORE_RECORD_UTTERANCE,
    },
    ToolContract {
        wire_name: tool::CORE_RECORD_UTTERANCE_BATCH,
    },
    ToolContract {
        wire_name: tool::CORE_DERIVE,
    },
    ToolContract {
        wire_name: tool::CORE_INTERPRET,
    },
    ToolContract {
        wire_name: tool::CORE_FORK,
    },
    ToolContract {
        wire_name: tool::CORE_GOAL,
    },
    ToolContract {
        wire_name: tool::CORE_FACT,
    },
    ToolContract {
        wire_name: tool::CORE_MEMBERSHIP,
    },
    ToolContract {
        wire_name: tool::CORE_LIST_MEMBERS,
    },
    ToolContract {
        wire_name: tool::CORE_TRANSFER,
    },
    ToolContract {
        wire_name: tool::CORE_PREVIEW_SHARE,
    },
    ToolContract {
        wire_name: tool::CORE_SHARE,
    },
    ToolContract {
        wire_name: tool::CORE_UPLOAD,
    },
    ToolContract {
        wire_name: tool::CORE_RETENTION,
    },
    ToolContract {
        wire_name: tool::CORE_SET_RETENTION,
    },
];

/// The `proxiima://` resources. A palette built from tools alone denies
/// every one of these reads, which is why they are contract entries rather
/// than a separate const.
const RESOURCES: &[ResourceContract] = &[
    ResourceContract {
        uri_template: "proxiima://schemas{?kind}",
        path: "schemas",
        name: "proxiima-schemas",
        title: "Proxiima Schemas",
        description: "Registered core and spiice schema catalog, optionally filtered by payload kind.",
        scope_key: scope::SCHEMAS,
        is_template: false,
        read_only: true,
        reads: &[],
        answer: ResourceAnswer::of::<ListSchemasOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://schema/{schema_id}/{schema_version}",
        path: "schema",
        name: "proxiima-schema",
        title: "Proxiima Schema",
        description: "JSON Schema of one registered payload type. This is the local target of a published event's CloudEvents dataschema attribute.",
        scope_key: scope::SCHEMA,
        is_template: true,
        read_only: true,
        reads: &[],
        answer: ResourceAnswer::of::<GetSchemaOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://tools",
        path: "tools",
        name: "proxiima-tools",
        title: "Proxiima Tools",
        description: "Registered substrate and spiice MCP tool catalog visible to the caller.",
        scope_key: scope::TOOLS,
        is_template: false,
        read_only: true,
        reads: &[],
        answer: ResourceAnswer::of::<ListSubstrateToolsOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://graph",
        path: "graph",
        name: "proxiima-graph",
        title: "Proxiima Graph",
        description: "Owner-scoped memory graph plus schema and tool catalogs.",
        scope_key: scope::GRAPH,
        is_template: false,
        read_only: true,
        reads: &["proxiima_core.embedding_jobs"],
        answer: ResourceAnswer::of::<GetGraphOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memory/{id}{?neighbor_edges,version,space}",
        path: "memory",
        name: "proxiima-memory",
        title: "Proxiima Memory",
        description: "Owner-scoped memory by bare UUID.",
        scope_key: scope::MEMORY,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.goal",
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<GetMemoryOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memories{?ids,version}",
        path: "memories",
        name: "proxiima-memories",
        title: "Proxiima Memories",
        description: "Batch memory read by comma-separated bare UUIDs, \
                      at most 100 per call. Read exact versions by default or use version=head \
                      for the latest readable versions. Unknown or invisible ids are missing. \
                      Readable Goals appear separately with their resource addresses.",
        scope_key: scope::MEMORIES,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.goal",
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<GetMemoriesOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://conversation{?id,space,from,limit,cursor}",
        path: "conversation",
        name: "proxiima-conversation",
        title: "Proxiima Conversation",
        description: "One conversation's turns in the order they were said, a page at a time. \
                      `from=<memory>` starts at that turn; `id=<conversation_id>`, with an \
                      optional `space`, starts at the beginning. Percent-encode `&` and `%` \
                      in an id. 20 turns a page unless `limit` says otherwise, at most 50; \
                      follow `next_cursor`.",
        scope_key: scope::CONVERSATION,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.utterance_v1",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<ConversationOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memory/{id}/impact{?depth,limit,cursor}",
        path: "memory",
        name: "proxiima-memory-impact",
        title: "Proxiima Memory Impact",
        description: "Preview the local memories and current Goals that rely on an exact memory version. Follow origins, declared subjects, evidence and motivations across readable versions. Shows the readable head after forgetting. Depth 1 through 8, default 3. Follow next_cursor on an unchanged graph. On the final page depth_limited flags deeper links.",
        scope_key: scope::MEMORY_IMPACT,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<MemoryImpactOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memory/{id}/why",
        path: "memory",
        name: "proxiima-memory-why",
        title: "Proxiima Memory Why",
        description: "Read why an exact memory version holds: the sentences a decision rests on, the version it replaced, and the memories and current Goals that came of it. Answers for every local memory; one that is no decision has no sentences.",
        scope_key: scope::MEMORY_WHY,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.decision_v1",
            "proxiima_core.decision_statement",
            "proxiima_core.decision_sentence",
            "proxiima_core.decision_sentence_original",
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<MemoryWhyOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memory/{id}/lineage{?direction,depth,limit,cursor,edges}",
        path: "memory",
        name: "proxiima-memory-lineage",
        title: "Proxiima Memory Lineage",
        description: "Owner-scoped origin lineage from a bare memory UUID, \
                      with keyset cursor pagination.",
        scope_key: scope::MEMORY_LINEAGE,
        is_template: true,
        read_only: true,
        reads: &["proxiima_core.memory"],
        answer: ResourceAnswer::of::<WalkMemoryLineageOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://goals{?state,space,limit,cursor,include_text}",
        path: "goals",
        name: "proxiima-goals",
        title: "Proxiima Goals",
        description: "Owner-scoped goal listing with an optional comma-separated state union (omit for all states), optional `space` filter (a space where the caller holds a role; omit for all readable goals, including guest-shared ones), stable series handles and keyset cursor. Use include_text=true for full rows with prompt text, space, evidence, readiness and the head version UUID.",
        scope_key: scope::GOALS,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<ListGoalsOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://goal/{id}",
        path: "goal",
        name: "proxiima-goal",
        title: "Proxiima Goal",
        description: "Single-goal read by series handle or any version UUID; returns the series' current head and its `space`, the series decomposed from it (children) and the work series bound to it, each with its readable head.",
        scope_key: scope::GOAL,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.goal_work_binding",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<GoalRead>(),
    },
    ResourceContract {
        uri_template: "proxiima://goal/{id}/versions{?limit,cursor}",
        path: "goal",
        name: "proxiima-goal-versions",
        title: "Proxiima Goal Versions",
        description: "A Goal series' readable versions by series handle or any version UUID, newest first with keyset cursor. Each is the Goal as at that version: its `evidence` is the series' declarations replayed up to it, and `evidence_declared` names the version that put each handle in force.",
        scope_key: scope::GOAL_VERSIONS,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<GoalVersionsOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://goal/{id}/surroundings{?depth,limit,cursor,version}",
        path: "goal",
        name: "proxiima-goal-surroundings",
        title: "Proxiima Goal Surroundings",
        description: "Declared Goal and memory links around the current head (optional version=head), one hop by default (depth=1–8), in both directions page by page, and the Goal's children and bound work series, each with its readable head. Other stores' memories are caller-authorized leaves; unreadable leaves are counted without identities.",
        scope_key: scope::GOAL_SURROUNDINGS,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.goal_work_binding",
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.memory_external_origin",
        ],
        answer: ResourceAnswer::of::<GoalSurroundingsOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memories/counts{?space}",
        path: "memories",
        name: "proxiima-memory-counts",
        title: "Proxiima Memory Counts",
        description: "How many current memories the caller can read, by kind: one per series head, one per goal. `space` counts one space alone.",
        scope_key: scope::MEMORY_COUNTS,
        is_template: true,
        read_only: true,
        reads: &["proxiima_core.memory_head", "proxiima_core.goal_head"],
        answer: ResourceAnswer::of::<MemoryCountsOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memories/retracted-grounds{?space,kind,limit,cursor}",
        path: "memories",
        name: "proxiima-memory-retracted-grounds",
        title: "Proxiima Retracted Grounds",
        description: "Live head Abstractions and Perspectives whose direct grounds include forgotten or hard-erased memories, newest first with keyset pagination.",
        scope_key: scope::MEMORY_RETRACTED_GROUNDS,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.memory",
            "proxiima_core.memory_head",
            "proxiima_core.erased_pin_target",
            "proxiima_core.memory_external_origin",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<RetractedGroundsOutput>(),
    },
    ResourceContract {
        uri_template: "proxiima://memories/forgotten{?space,limit,cursor}",
        path: "memories",
        name: "proxiima-memory-forgotten",
        title: "Proxiima Forgotten Memories",
        description: "What core_forget hid and the caller may restore, last forgotten first: the UUID core_restore takes, title, kind and when. Read it to undo a forget or to say what was forgotten.",
        scope_key: scope::MEMORY_FORGOTTEN,
        is_template: true,
        read_only: true,
        reads: &[
            "proxiima_core.memory",
            "proxiima_core.goal",
            "proxiima_core.goal_head",
            "proxiima_core.goal_change_v1",
            "proxiima_core.write_act_v1",
            "proxiima_core.agent_note_v1",
            "proxiima_core.decision_statement",
            "proxiima_core.utterance_v1",
            "proxiima_core.upload_v1",
            "proxiima_core.agent_derivation_v1",
            "proxiima_core.interpretation_v1",
            "proxiima_core.group_role_projection",
            "proxiima_core.owners",
        ],
        answer: ResourceAnswer::of::<ForgottenOutput>(),
    },
];

/// The kernel surfaces the owner erase reaches with a hand-written
/// statement instead of a generated one.
///
/// A bare table list, and deliberately so. Both freeze checks work on table
/// names alone, and what the list must say is WHICH tables the generator
/// does not reach. Naming the statement that reaches each one would be a
/// string-level claim about another crate's code: who reaches them is a
/// fact about `proxiima-storage-pg`, and the place to read it is
/// `proxiima-storage-pg`.
///
/// Sixteen entries, and every one of them earns the exemption by needing
/// something a generated `DELETE ... USING <selection set>` cannot express:
/// a refcount anti-join before a shared object may go (`blob`,
/// `blob_uploads`, `content`), a head table
/// resynchronised rather than emptied (`memory_head`, `goal_head`), a
/// series position deleted only once its series is gone
/// (`publication_counter`), an
/// ordering the embedding tables have to be taken in, an immutable
/// publication-origin inverse selected by physical Fact ids OR original
/// owner/source, or the spine itself (`memory`, `goal`) which the selection
/// sets were built FROM.
///
/// The list lives in the contract rather than in `proxiima-storage-pg`
/// because freeze reads it: a surface that neither the generator reaches
/// nor this list claims is [`SpiiceRegistryError::UndeletableSurface`], and
/// that refusal has to be available to a spiice the substrate crate has
/// never heard of.
///
/// [`SpiiceRegistryError::UndeletableSurface`]: crate::spiice::SpiiceRegistryError::UndeletableSurface
const BESPOKE_ERASE_LEGS: &[&str] = &[
    "proxiima_core.blob",
    "proxiima_core.blob_uploads",
    "proxiima_core.content",
    "proxiima_core.decision_sentence_original",
    "proxiima_core.delegated_authority_grants",
    "proxiima_core.embedding_heads",
    "proxiima_core.embedding_jobs",
    "proxiima_core.embeddings",
    "proxiima_core.goal",
    "proxiima_core.goal_head",
    "proxiima_core.memory",
    "proxiima_core.memory_head",
    "proxiima_core.publication_counter",
    "proxiima_core.publication_origin",
    "proxiima_core.sketch",
    "proxiima_core.source_cursors",
];

/// The kernel surfaces a transfer moves with a hand-written statement
/// instead of a generated one.
///
/// Five entries, each earning the exemption for a reason a generated
/// `UPDATE <table> SET owner_id = $2 WHERE <key> = ANY($1)` cannot express:
///
/// - `memory_head` is a compare-and-set, not a move. Its statement carries
///   the head `t` the series was read at and its `rows_affected` is what
///   DECIDES whether the transfer happened; the two head-advanced races
///   hang off that answer.
/// - `blob_uploads` moves with the blob row it describes, one blob at a
///   time — the read path requires both to name the same owner — and in
///   the dedupe case it is not moved at all but re-minted as a mount.
/// - `blob` and `content` are the two `FollowOrDedupe` surfaces. Their
///   generated halves come off the declaration (`dedupe_key` finds the
///   destination-owned row, `remaps` repoints the referring columns); what
///   sits between those halves — a refcount probe, an OCI-style object
///   mount, an orphan GC — does not.
/// - `publication_counter` moves with the head, in the same statement
///   sequence that decides the transfer, because it is keyed on `handle`.
///
/// `memory_head` and `blob_uploads` are the two that would otherwise be
/// SILENTLY wrong rather than absent: both are keyed on a single column
/// (`handle`, `upload_id`) that is not an entity `t`, so a generated
/// `WHERE <column> = ANY($1)` would run cleanly and match nothing. That is
/// the class `TransferLeg::Unreachable` exists to refuse, and the list is
/// what tells freeze the statement is elsewhere.
const BESPOKE_TRANSFER_LEGS: &[&str] = &[
    "proxiima_core.blob",
    "proxiima_core.blob_uploads",
    "proxiima_core.content",
    "proxiima_core.memory_head",
    "proxiima_core.publication_counter",
];

/// Core's contract. `core/agent-derivation-v1` registers twice, as
/// Abstraction and as Perspective.
pub const SPIICE_0: SpiiceContract = SpiiceContract {
    retired_facts: &[],
    spiice_id: SPIICE_ID,
    ordinal: CORE_ORDINAL,
    schemas: &[
        WRITE_ACT_V1,
        GOAL_CHANGE_V1,
        AGENT_NOTE_V1,
        DECISION_V1,
        UTTERANCE_V1,
        UPLOAD_V1,
        AGENT_DERIVATION_V1_A,
        AGENT_DERIVATION_V1_P,
        INTERPRETATION_V1,
        SIMPLE_TEXT_GOAL_V1,
        TASK_GOAL_V1,
        UPLOADED_BLOB_V1,
    ],
    state_surfaces: STATE_SURFACES,
    scopes: &[],
    kernel_surfaces: KERNEL_SURFACES,
    tools: TOOLS,
    resources: RESOURCES,
    projection: ProjectionDecl::Table(CORE_PROJECTION),
    bespoke_erase_legs: BESPOKE_ERASE_LEGS,
    bespoke_transfer_legs: BESPOKE_TRANSFER_LEGS,
    evolutions: &[],
};

/// Look up a spiice-#0 resource by its palette scope key.
///
/// `const fn` so the dispatcher's match arms and the served manifest are
/// *derived* from the contract rather than repeating it: a resource's scope
/// key, path and URI template are one declaration and two projections of
/// it, not three parallel lists.
///
/// # Panics
///
/// Panics at compile time when `scope_key` names no declared resource.
#[must_use]
pub const fn resource(scope_key: &str) -> &'static ResourceContract {
    let mut index = 0;
    while index < RESOURCES.len() {
        if const_str_eq(RESOURCES[index].scope_key, scope_key) {
            return &RESOURCES[index];
        }
        index += 1;
    }
    panic!("no spiice #0 resource declares that scope key")
}

const fn const_str_eq(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// Register spiice #0's contract. Called from `SpiiceRegistry::default()`
/// alongside the schema/tool registrations it describes, so the descriptor
/// and the registrations cannot be linked separately.
pub(crate) fn register(
    registry: &mut crate::SpiiceRegistry,
) -> Result<(), crate::SpiiceRegistryError> {
    registry.try_add_spiice(crate::SpiiceDescriptor {
        spiice_id: SPIICE_ID.to_string(),
        display_name: "Proxiima Core".to_string(),
        package_version: env!("CARGO_PKG_VERSION").to_string(),
        author: option_env!("CARGO_PKG_AUTHORS")
            .filter(|authors| !authors.is_empty())
            .map(|authors| {
                authors
                    .split(':')
                    .next()
                    .unwrap_or(authors)
                    .trim()
                    .to_string()
            }),
        provenance: crate::SpiiceProvenance::Builtin,
    })?;
    registry.try_add_contract(&SPIICE_0)
}

#[cfg(test)]
mod tests {
    use super::SPIICE_0;
    use crate::spiice::contract::{EraseLeg, SearchProjectionDecl, TransferRule};

    /// #676: every declared resource derives an object schema from its
    /// answer type; a resource added later is covered without a list here.
    #[test]
    fn every_core_resource_answers_with_a_schema() {
        assert!(!SPIICE_0.resources.is_empty());
        for resource in SPIICE_0.resources {
            let schema = resource.answer.schema();
            assert_eq!(
                schema["type"], "object",
                "{} answers with an object: {schema}",
                resource.uri_template
            );
            assert!(
                schema.get("properties").is_some(),
                "{} lists its fields: {schema}",
                resource.uri_template
            );
        }
    }

    #[test]
    fn publication_origin_is_classified_as_a_bespoke_erase_leg() {
        let surface = SPIICE_0
            .kernel_surfaces
            .iter()
            .find(|surface| surface.table == "proxiima_core.publication_origin")
            .expect("publication origin is declared");
        assert_eq!(SPIICE_0.erase_leg(surface), EraseLeg::Bespoke);
    }

    #[test]
    fn goals_declare_not_transferable_with_real_enforcement() {
        for schema in SPIICE_0
            .schemas
            .iter()
            .filter(|schema| schema.id.name == "task" || schema.id.name == "simple-text")
        {
            let TransferRule::NotTransferable { enforced_by, .. } = schema.transfer else {
                panic!("{} must declare NotTransferable", schema.id.render());
            };
            assert_eq!(
                enforced_by.len(),
                3,
                "goals are enforced three times over: engine refusal, storage backstop, trigger"
            );
        }
    }

    /// Declared absence is a value with a reason attached.
    #[test]
    fn declared_absence_carries_a_reason() {
        let write_act = SPIICE_0
            .schemas
            .iter()
            .find(|schema| schema.id.name == "write-act")
            .expect("write-act is a spiice #0 schema");
        let SearchProjectionDecl::None { why, .. } = write_act.search else {
            panic!("write-act declares itself a non-surface");
        };
        assert!(!why.is_empty(), "a declared non-surface states why");
    }
}

#[cfg(test)]
mod payload_contract_tests {
    use super::INTERPRETATION_V1;
    use crate::memory::payloads::interpretation::InterpretationV1;
    use crate::{MemoryId, MemoryKind, SidecarPayload};

    // `Proxiima.Payloads.payloadSubjects`.
    #[test]
    fn every_declared_subject_column_is_a_reference_field_the_payload_emits() {
        let crate::spiice::Provenance::PayloadOnly { subject_columns } =
            INTERPRETATION_V1.provenance
        else {
            panic!("interpretation must declare its payload subjects");
        };
        let subject = MemoryId::new(uuid::Uuid::from_u128(1));
        let payload = SidecarPayload::perspective(InterpretationV1::fixture(
            "claim",
            50,
            [(subject, MemoryKind::Fact)],
        ));
        let references = payload.references();
        assert_eq!(references.len(), subject_columns.len());
        for column in subject_columns {
            assert!(
                references.iter().any(|reference| {
                    reference.field == *column && reference.target.memory_id() == Some(subject)
                }),
                "no subject reference emitted for {column}"
            );
        }
    }
}
