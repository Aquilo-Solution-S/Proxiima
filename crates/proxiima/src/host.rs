//! Host-facing facade exports.

/// How a [`ToolError`] answers on the wire ([`ToolError::kind`]).
pub use proxiima_core::ToolErrorKind;
pub use proxiima_core::catalog::parse_wire_uuid;
pub use proxiima_core::{memory_store_number, new_memory_uuid};

pub use crate::app::{AppContext, AppInfo, Authz, SpiiceApp};
pub use crate::connected_storage::{ConnectedStorage, StorageUploadSweeper};
pub use crate::core_mcp::{CoreMcpError, CoreMcpErrorKind, CoreMcpTools, CoreToolInfo};
pub use crate::features::FeatureControl;
pub use crate::features::{BootReport, Feature, FeatureDecision, FeatureState};
pub use crate::mcp_edge::{McpEdge, layered_router_mcp_only};
pub use crate::migrations::{
    LedgerConflict, MigrationError, MigrationRunReport, MigrationStorage, MissingMigrationPolicy,
    PendingMigration, VectorStorage, pending_migrations, pending_migrations_with_lock_timeout,
    pending_migrations_with_policy, preflight_without_migrations,
    preflight_without_migrations_with_policy,
};
/// The migration runner itself, for tests that drive it with their own
/// lineups. A host migrates through [`StorageProxiima::migrate`], the one step that
/// also initializes the store number and applies runtime grants.
#[cfg(feature = "testkit")]
pub use crate::migrations::{
    run_core_and_spiice_migrations, run_core_and_spiice_migrations_with_policy,
};
pub use crate::owner_access::{ForwarderPolicy, OwnerRegistry};
pub use crate::proxiima_host::{HostMemoryForget, HostOwnerTransactions, ProxiimaHost};
/// Retention rows ([`crate::RunningProxiima::retention`]) and the stock
/// host's forwarded routes for retention erase, removed-person erase, and
/// own-space content read and erase.
pub use crate::retention_http::{
    OWNER_CONTENT_ERASE_PATH, OWNER_CONTENT_PATH, OWNER_ERASE_PATH, RETENTION_ERASE_PATH,
};
pub use crate::runtime::{
    BootedEngine, BuiltProxiima, Proxiima, RunningProxiima, StorageProxiima, layered_router,
    layered_router_with_revalidation, run, serve,
};
/// The type of the public field [`RuntimeConfig::auth`].
pub use crate::runtime_config::RuntimeAuthState;
pub use crate::runtime_config::{
    Cause, McpSettings, PlatformAuthContext, PlatformAuthenticatorFactory, ProxiimaError,
    RuntimeBuilder, RuntimeConfig, RuntimeParts, StorageConfig, StorageParts, cause_with,
    embedding_runtime_policy_from_lookup, missing_migration_policy_from_lookup, parse_store_number,
};
/// The S3-backed cited-blob lane.
///
/// [`crate::BuiltProxiima::blobs`] and [`crate::RunningProxiima::blobs`]
/// expose the configured store to host maintenance and delivery adapters;
/// [`crate::RuntimeBuilder::s3`] takes `S3RuntimeConfig`. Hosts can name these
/// types in their adapters and configure S3 programmatically.
///
/// `BlobError` comes with them because `from_env` returns it.
pub use proxiima_blob_s3::{BlobError, CitedBlobStore, S3KeyPair, S3RuntimeConfig};
/// What a [`RemoteHit`] says of a conversation turn.
pub use proxiima_core::NextTurn;
/// The owned handle [`BuiltProxiima::system_context_sealer`] and
/// [`RunningProxiima::system_context_sealer`] return.
pub use proxiima_core::authz::SystemContextSealer;
pub use proxiima_core::catalog::core_tools::recall::RecallOutput;
pub use proxiima_core::catalog::core_tools::turn::{SaidBy, Turn, TurnCopy};
/// The node states a [`RemoteLineageNode`] carries, as a lineage walk reports them.
pub use proxiima_core::catalog::core_tools::{NodeStatus, UnavailableReason};
/// The Postgres schemas a frozen registry stores into, sorted. Boot derives
/// its runtime-grant plan, owner-RLS census and platform scope from this
/// function, so a host that freezes a registry without booting runs the same
/// checks or grants on the same set.
pub use proxiima_core::composed_schema_names;
pub use proxiima_core::cursor::Cursor;
pub use proxiima_core::embedding;
/// The read verb a spiice searches its own corpus with.
///
/// [`proxiima_core::Engine::search`] was already public, but every type in
/// its signature was off the facade — so a spiice could write a corpus and
/// had no sanctioned way to query it. Its own MCP tools would have had to
/// re-implement search against raw SQL, which is exactly the coupling the
/// tiered facade exists to prevent.
///
/// Declared comparable projections participate without tags. A `schema_id`
/// selects one schema, while [`MemorySearchRequest::tags`] narrows rows through
/// its declared tag column; for example, a book tag selects one book's corpus.
pub use proxiima_core::engine::{
    FactWrite, GoalWorkCommand, GoalWorkOutcome, GoalWorkUnitOfWork, HostStateCommand,
    HostStateMaintenanceAuthority, HostStateOutcome, HostStateUnitOfWork, RetiredFactErase,
    SearchReadRequest, SearchReadResponse, UnitOfWork,
};
/// The owner-authorized batch Memory read already exposed by
/// [`proxiima_core::Engine::get_memories`].
///
/// Keeping the request, response, and snapshot on the host facade makes the
/// existing Engine signature nameable without reaching through the facade to
/// `proxiima-core`. Authorization and the absent/invisible collapse remain in
/// the Engine verb; this export adds no storage access.
pub use proxiima_core::engine::{
    GetMemoriesReadRequest, GetMemoriesReadResponse, GetMemoryReadRequest, GetMemoryReadResponse,
    GoalCreatePayloadWriteRequest, GoalDecomposeRequest, GoalMarkAchievedRequest,
    GoalModifyRequest, GoalTransitionRequest, PreparedGroupMove,
};
pub use proxiima_core::error::{ErrorCode, ProtocolError};
/// Typed derived-memory writes; handles identify series and outcomes identify rows.
pub use proxiima_core::goal_collaboration::{
    ForkMemoryOutcome, ForkMemoryRequest, GoalAudienceGrantInput, GoalCollaborationPort,
    GoalCommandPermit, GoalEditPermit, GoalHandle, GoalPublicationInput, GoalWorkBindingInput,
    MemoryDestination, PublicationUse,
};
/// Explicitly select the deployment's lexical configuration for a memory write.
pub use proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT;
/// [`EmbedCaps`] is the second parameter of
/// [`OpenAiCompatEmbeddingClient::new`], so without it on the facade that
/// constructor is unspellable for a host depending on `proxiima` alone. That
/// rules out OpenAI-compatible endpoints needing `matryoshka` to return a
/// supported [`embedding::EmbeddingDim`] rather than their native width.
pub use proxiima_core::models::EmbedCaps;
/// Owner erase surface. Note that [`OwnerEraseTarget`]'s
/// variants take id newtypes rather than bare UUIDs and strings:
/// `GroupOwner` takes a [`GroupId`], the two source-scope variants add a
/// [`SourceId`], and the personal variants take a [`UserId`]. All of
/// those are re-exported below, so every variant of this enum is
/// constructible by a host depending on `proxiima` alone — an exported
/// enum whose variants cannot be built is not actually exported.
///
/// The export half comes with it. `Engine::export_owner` is `pub`, takes
/// an [`OwnerExportTarget`] and streams [`OwnerExportRecord`] lines — an
/// [`OwnerExportHeader`], rows, [`OwnerExportPin`]s of an
/// [`OwnerExportPinKind`], and an [`OwnerExportTrailer`] — into the host's
/// sink. A host depending on `proxiima` alone can build the argument and
/// read every line back; without these on the facade the portability half
/// of an owner's rights would be reachable only by a crate depending on
/// `proxiima-core` directly, which is the coupling the tiered facade exists
/// to prevent.
///
/// The import half reads that stream back: `Engine::import_owner` takes the
/// bytes and answers an [`OwnerImportReceipt`], or an [`OwnerImportError`]
/// whose refusals ([`OwnerImportRefusal`]) a host can match by name.
///
/// A content erase takes a [`VouchedContentErase`], built from a context's
/// verified claims and the [`OwnerMoves`] count `Engine::owner_moves` read
/// when the host decided, or refused with a [`VouchedContentEraseError`], and
/// `Engine::erase_person_content` answers a [`RemovalError`] when it cannot.
pub use proxiima_core::owner_inverse::{
    ImportFile, NotCarriedReason, NotCarriedReasonError, OwnerEraseCounts, OwnerEraseOutcome,
    OwnerEraseRefusal, OwnerEraseRequest, OwnerEraseTarget, OwnerExportHeader, OwnerExportPin,
    OwnerExportPinKind, OwnerExportRecord, OwnerExportRequest, OwnerExportTarget,
    OwnerExportTrailer, OwnerImportError, OwnerImportReceipt, OwnerImportRefusal, OwnerMoves,
    PersonContentCounts, PersonContentOutcome, RemovalError, RowRefusal, VouchedContentErase,
    VouchedContentEraseError,
};
pub use proxiima_core::read_models::MemorySnapshot;
/// The disposition inside `EraseRule::HostState { whole_owner, source,
/// exact_fact }`. [`EraseRule`] is a Spiice SDK type
/// and that variant cannot be built without this one, so it is exported to both
/// tiers; it is a `Copy` contract enum and carries no authority.
pub use proxiima_core::spiice::HostStateEraseDisposition;
/// Core's renderer bands for projections declaring [`BandComparability::CoreBands`].
pub use proxiima_core::spiice0::{BAND_EXACT, BAND_RESCUE, BAND_SUBSTRING};
/// The owners a [`HostStateCommand`] payload names. [`PgCommandDispatcher`]
/// compares them with the engine-stamped permit before any handler runs.
/// Host API only; Spiice SDK does not export it.
pub use proxiima_core::storage_ports::HostStatePayloadOwners;
/// Other-store ports for [`RuntimeBuilder::other_stores`], with every
/// request, answer and bounded-service result nameable by hosts implementing or wiring the port.
pub use proxiima_core::storage_ports::other_stores::{
    OtherStores, OtherStoresError, OtherStoresService, ReadAt, ReadOrigin, RemoteAncestors,
    RemoteAncestorsPage, RemoteBody, RemoteEdge, RemoteEdgeTarget, RemoteGraphRead, RemoteHit,
    RemoteLineageEdge, RemoteLineageNode, RemoteMemory, RemoteOriginRead, RemoteRead, RemoteRecall,
    RemoteSearch, RemoteSearchResult, StoreCaller, StoreInfo, StoreInventory,
};
/// Cited-blob delivery admission, verified reads and reconciliation.
///
/// Global [`CitedBlobStore::reconcile_all`] requires the booted runtime's
/// [`crate::SystemAuthority`] and the caller's [`UnnamedObjects`] choice, and
/// returns the operator DTO, including raw locator samples needed for
/// restore work. Spiice tools use the separately
/// authorized owner port/service; its DTO carries cited-object ids and counts
/// but never bucket names or object keys. Verified reads are a separate
/// owner-authorized service with a required byte ceiling and locator-free DTO.
/// Host delivery admission resolves private storage metadata without fetching bytes.
pub use proxiima_core::storage_ports::{
    AdmittedBlobRead, AdmittedCitedBlobDelivery, CitedBlobDeliveryBindingError,
    CitedBlobDeliveryPermit, CitedBlobDeliveryRequest, CitedBlobDeliveryService,
    CitedBlobDeliveryTarget, CitedBlobIntegrityMismatch, CitedBlobMissingObject,
    CitedBlobOwnerMissingObject, CitedBlobOwnerReconcileOutcome, CitedBlobOwnerReconcilePort,
    CitedBlobOwnerReconcileService, CitedBlobReadError, CitedBlobReadPort, CitedBlobReadService,
    CitedBlobReconcileOutcome, HostStateEraseReceipt, HostStateEraseRequest, HostStateEraseScope,
    HostStateEraseTableCount, HostStateExportReceipt, HostStateExportRequest,
    HostStateParticipantDescriptor, HostStateParticipantId, HostStateReply, HostStateReplyKind,
    HostStateRequest, HostStateWriteOrigin, HostStateWritePermit, MAX_RECONCILE_SAMPLE,
    StateSurfaceName, UnnamedObjects, VerifiedBlobRead, VerifiedBlobStream, VerifiedCitedBlob,
    VerifiedCitedBlobRead,
};
pub use proxiima_core::storage_ports::{
    CandidateBound, VectorCandidate, VectorCandidateFilter, VectorCandidateKind,
    VectorCandidateMatcher, VectorCandidatePage, VectorEntry, VectorEntryPage, VectorIndex,
    VectorIndexSweepOutcome, VectorKey, VectorMetadataTarget, VectorPut, VectorPutBatchError,
};
/// What a host's [`PgGoalHeadPort`] reads from a [`GoalHeadStep`]: each
/// [`GoalHeadMove`] of a Goal series' current head the step moved.
pub use proxiima_core::storage_ports::{
    GoalHeadCause, GoalHeadChange, GoalHeadMove, GoalHeadMoveShapeError, GoalHeadVersion,
};
pub use proxiima_core::verbs::fact_ingest::{
    CitationSpec, FactIngestOutcome, FactReceiptDraft, FactWriteCommand, IngestReceipt,
    OCCURRED_AT_FUTURE_BOUND,
};
pub use proxiima_core::verbs::goal_write::{
    ChildGoalDraft, DecomposeGoalOutcome, GoalAuthorship, GoalCreateRequest, GoalDependencyRef,
    GoalEvidenceRef, GoalMotivationRef, GoalPayloadWrite, GoalState, GoalTopologyWrite,
    GoalTransitionKind, GoalWriteBuildError, GoalWriteOutcome, IdempotencyKey, MAX_GOAL_TEXT_CHARS,
    MAX_GOAL_TITLE_CHARS, SystemOrigin,
};
/// Erases for the host's retention schedule and a person's deletions: open a
/// unit with `Engine::system_unit_of_work` and call
/// [`UnitOfWork::erase_own_series`] for a spiice's series or
/// [`UnitOfWork::erase_conversation_turns`] for conversation turns.
pub use proxiima_core::verbs::own_erase::{
    ConversationErasure, EraseCause, EraseMode, GIVEN_WORDS_PAGE, GivenWords, GivenWordsPage,
    GivenWordsTaken, MAX_ERASE_SERIES_PER_CALL, MAX_ERASE_VERSIONS_PER_CALL, SeriesEraseError,
    SeriesEraseReceipt, SeriesEraseRefusal, SeriesEraseRefusalKind, SeriesSelection,
    SharedDecision,
};
pub use proxiima_core::{
    DerivationIdentity, DerivedMemory, DerivedMemoryOutcome, MemoryTarget, RevisedVersion,
    SeriesHandle,
};
pub use proxiima_core::{FeatureControlError, FeatureStatus};
pub use proxiima_core::{
    InvalidPauseReason, MAX_GOAL_PAUSE_REASON_CHARS, PauseReason, PendingWork,
    UNRECORDED_PAUSE_REASON,
};
pub use proxiima_core::{KeepDays, KeepDaysOutOfRange, Retention};
/// The `plaintext_hosts` field of [`S3RuntimeConfig`] holds one.
pub use proxiima_core::{PlaintextHosts, PlaintextHostsError};
/// Frozen-registry catalog element. [`SpiiceRegistryFrozen::list_mcp_tools`]
/// already returns `&[ToolDescriptor]`; without these names a host
/// depending only on `proxiima` cannot write a typed signature or match
/// [`ToolOrigin`]. `CoreToolInfo` stays the projected list DTO.
pub use proxiima_core::{ToolDescriptor, ToolOrigin};
/// The migration sources [`SpiiceBundle::migrators`] returns and the
/// migration functions take.
pub use proxiima_spiice::{NamedMigrator, is_spiice_ledger_id, spiice_ledger_table};
/// The publication of newer embedding route revisions, by a host whose
/// routes live in the store's database, in the transaction that writes them:
/// a model-move call at an older revision writes nothing once it commits
/// (`Proxiima.Embeddings.nothing_written_after_a_publication`).
pub use proxiima_storage_pg::publish_embedding_route_revisions;
/// Typed dispatch for the host's one [`PgHostStateParticipant`]:
/// [`PgCommandDispatcher`] routes each command type to its
/// [`HostStateHandler`], which only receives an [`AgreedCommand`] (owners
/// agreed with the permit); a bad `register` is a [`CommandRegistrationError`]
/// at boot. Host API only; Spiice SDK does not export them.
pub use proxiima_storage_pg::{
    AgreedCommand, CommandRegistrationError, HostStateHandler, PgCommandDispatcher,
};
/// The optional port on [`PgHostStateParticipant`] asked where Goal heads
/// move: it reads a [`GoalHeadStep`] and answers a [`GoalHeadRecording`] of
/// rows for its declared tables or a [`GoalHeadRefusal`]. A migration
/// registry takes a store's [`PgGoalHeadRegistration`].
pub use proxiima_storage_pg::{
    GoalHeadRecording, GoalHeadRefusal, GoalHeadStep, PgGoalHeadPort, PgGoalHeadRegistration,
};
/// The Postgres pool and query-tuning blocks.
///
/// Both are nameable from the host facade and have programmatic builder
/// methods; hosts do not need process environment to configure either block.
pub use proxiima_storage_pg::{HnswIterativeScan, PgPoolConfig, PgSessionAdmission, PgTuning};
/// Startup-registered participant that runs host-owned state SQL on the
/// [`crate::UnitOfWork`] transaction. Host API only; Spiice SDK does not export it.
/// Its [`PgHostStateSession`] provides the live transaction and authenticated
/// subject membership reads, returned as read-only [`SubjectMemberships`].
/// Its [`PgHostStateLifecyclePort`] streams owner exports through a
/// [`HostStateExportSink`], one [`HostStateTableWriter`] per table.
pub use proxiima_storage_pg::{
    HostStateExportSink, HostStateTableWriter, PgHostStateLifecyclePort, PgHostStateParticipant,
    PgHostStateSession, SubjectMemberships,
};
// `GoalWriteBuildError`'s variants carry this, so a host that matches on
// them cannot bind the payload without being able to name its type. An
// unnameable type in a public signature is the usual shape of an
// out-of-tree blocker, so it is re-exported beside the error itself.
#[cfg(feature = "openai-compat-embed")]
pub use crate::embedding_router_http::{EmbeddingRouterClient, EmbeddingRouterConfig};
/// The configured consumers, as [`RuntimeConfig::outbox_consumers`] holds them.
pub use crate::runtime_config::OutboxConsumers;
/// `proxiima::host::testkit` kept as a path to [`crate::testkit`].
#[cfg(feature = "testkit")]
pub use crate::testkit;
/// The citation schema id [`CitationSpec`] is written with:
/// `UPLOADED_BLOB_SCHEMA_ID` names the cited object a Fact cites.
///
/// `CitationSpec::v1` takes `impl Into<String>`, so leaving the constant
/// off the facade would not block anything — it would silently push
/// spiices onto bare string literals that no compiler could check against
/// a rename of the constant they duplicate.
pub use proxiima_core::UPLOADED_BLOB_SCHEMA_ID;
/// The intake contract: what a host implements to receive captured Facts.
///
/// [`RuntimeBuilder::outbox_consumer`] hands the runtime a [`DurableIntake`]
/// per named consumer ([`RuntimeBuilder::outbox_intake`] is the consumer
/// `default`), and the runtime calls each once per captured event, in this
/// process (docs/host-integration.md). No cargo feature and no broker client is involved.
/// [`SubjectPosition`] is [`ReceivedEvent::position`], the per-series order a
/// consumer applies events in.
pub use proxiima_core::publication::intake::{
    CloudEventEnvelope, DurableIntake, EventIdentity, Intake, IntakeError, ReceivedEvent,
};
/// The publication half of the engine configuration (docs/host-integration.md).
///
/// A host that registers a listenable schema must bind a
/// [`PublicationSource`]; the engine refuses the boot otherwise, naming the
/// schemas. [`PublicationLimits`] are the bounds ACTUALLY enforced at
/// capture — they travel with the draft, so there is no second copy to
/// configure and no way for the two to disagree.
pub use proxiima_core::publication::{
    PublicationConfig, PublicationError, PublicationLimits, PublicationSource,
    PublicationSourceError,
};
pub use proxiima_core::publication::{SubjectPosition, SubjectPositionError};
/// The host-only outbox drain contract.
///
/// The claim, mark and release surface the runtime's own drain uses, exported
/// so a host that needs a different loop (a forwarder that holds claims
/// across its own broker round trip, say) can write one. It is deliberately
/// absent from
/// `StoragePorts`, `Engine` and `ToolCtx`: a spiice that could claim an
/// outbox record could delay or suppress an export.
pub use proxiima_core::storage_ports::publication::{
    AckOutcome, ClaimToken, ClaimedPublication, ConsumerName, ConsumerNameError,
    PublicationOutboxPort, PublisherId, PublisherIdError, ReleaseOutcome,
};
/// This installation's identity and the host-only provenance check.
///
/// [`OriginScope`] is what [`ProxiimaHost::origin_scope_for_host`] returns.
/// [`ProxiimaHost::publication_origin_eligibility_for_host`] returns a
/// [`PublicationOriginEligibilityPort`], whose methods answer with a
/// [`PublicationOriginEligibility`]. Without these names a host can call both
/// accessors and cannot store, pass on or write the result.
pub use proxiima_core::storage_ports::publication::{
    OriginScope, PublicationOriginEligibility, PublicationOriginEligibilityPort,
};
/// Registering and retiring outbox consumers.
///
/// [`BuiltProxiima::outbox_consumers`] returns the port. Host-only and held
/// beside the boot authorities, not on [`ProxiimaHost`]: retiring a consumer
/// cancels every delivery it was still owed.
pub use proxiima_core::storage_ports::publication::{PublicationConsumerPort, RetireOutcome};
pub use proxiima_core::text_bounds::TrimmedLenViolation;
pub use proxiima_core::verbs::query::{
    DEFAULT_HYBRID_SEMANTIC_WEIGHT, EdgeExistsRequest, EdgeExistsResponse, EdgeFilter,
    EdgeReadCursor, EdgeReadRequest, EdgeReadResponse, EntityKind, FactCitationReadback,
    GoalMotivationFilter, MAX_SEARCH_PAGE_LIMIT, MemoryLineageDirection, MemoryLineageEdge,
    MemoryLineageNode, MemoryLineageRequest, MemoryLineageResponse, MemoryRow, MemorySearchPage,
    MemorySearchRequest, MemorySearchResult, MemorySearchScope, QueryRequest, QueryResponse,
    SearchCursor, SearchMode, SearchOrder, SearchTimeBasis, SidecarAtom, SupersessionStatus,
    TagMatch,
};
pub use proxiima_core::verbs::schema::{PayloadKind, SchemaRequest, SchemaResponse};
pub use proxiima_core::{
    AccessCeiling, AccessError, ActionName, AuthPath, AuthProvenance, Authenticator, AuthzContext,
    CapabilitySet, ClaimedOwner, DelegatedAuthorityError, DelegatedAuthorityService,
    DelegatedCommand, DelegatedPhase, DelegationId, DelegationIssued, DelegationRevocation,
    EmbeddingAnnObservability, EmbeddingJobBacklog, EmbeddingOrphanCounts,
    EmbeddingOrphanSweepOutcome, EmbeddingRecallCanary, EmbeddingRuntimePolicy, Engine,
    EngineAuthority, ForwardedReach, ForwarderRole, GoalAccess, GroupId, MemoryId, MemoryKind,
    OwnerAccessPort, OwnerId, OwnerIdParseError, OwnerRoles, Relation, RerankClient, RerankError,
    RerankScores, ResourceKey, Role, SchemaId, ScopeKey, ScopeKeyError, ServedSurface, Setting,
    SettingKind, SourceId, SpiiceRegistryFrozen, SpiiceServiceError, SpiiceServices, StorageError,
    StorageRule, ToolName, ToolScope, UserId, provider_safe_tool_name,
};
#[cfg(feature = "openai-compat-embed")]
pub use proxiima_llm_openai_compat::{
    OpenAiCompatConfig, OpenAiCompatEmbeddingClient, RerankHttpClient,
};
pub use proxiima_server::selfdoc::{build_instructions, how_to_markdown};
pub use proxiima_server::{
    AuthContext, AuthorizationServers, HostAllowlist, MAX_REQUEST_BODY_BYTES, McpTransportConfig,
    PublicClientFacade, PublicClientFacadeError, RequestHeaderAllowlist, ResourceServerMetadata,
    SessionIdleTimeout, SessionIdleTimeoutError,
};
/// Stable exported Postgres `OwnerAccessPort` adapter for embedding hosts
/// (see [`proxiima_storage_pg::PgOwnerAccessResolver`]).
pub use proxiima_storage_pg::PgOwnerAccessResolver;
/// Fenced authority facts on a host's existing platform-scoped transaction.
///
/// [`PgPlatformScope::authority_on`] takes the complete [`AuthorityTargets`]
/// before returning a [`PgAuthoritySession`]. Group and person views read fresh
/// direct relations, effective roles, registered owner kinds and group topology;
/// these facts grant no authorization. The host retains SQL, commit and
/// whole-transaction retries.
pub use proxiima_storage_pg::{
    AuthorityTargets, DirectGroupMembership, DirectUserMembership, GroupContainment,
    PgAuthorityGroup, PgAuthorityPerson, PgAuthoritySession, RegisteredOwner,
};
/// A host's per-person caps on the live memories a person holds and on the
/// bytes they cite, and its per-space cap on the live memories a space holds,
/// set and read through its [`PgPlatformScope`], the holdings they bound, and
/// the account a group's memories count against, named on the host's own
/// transaction (`Proxiima.HolderCaps`). A refused write answers
/// [`ErrorCode::HolderCapMemories`], [`ErrorCode::HolderCapCitedBytes`] or
/// [`ErrorCode::SpaceCapMemories`].
pub use proxiima_storage_pg::{
    HolderCap, HolderHoldings, commit_with_holder_caps, empty_group, holder_holdings, holder_of,
    move_group, set_group_account, set_holder_cap, set_space_cap,
};
/// Owner-registry and membership writes on a host's own transaction.
///
/// No authorization runs, the authorization hooks included: the host vouches
/// for each write as it would for a row it inserts itself. The caller's transaction must be platform-scoped
/// (for example [`PgPlatformScope::begin`]); pass `&mut *tx`. These functions
/// never begin, commit, roll back, retry or set a scope. The caller retries
/// its whole transaction on [`StorageError::Retryable`]. All effects follow
/// from the committed rows; no post-commit action is required.
pub use proxiima_storage_pg::{
    MembershipAddOutcome, add_group_member, bootstrap_group_admin, register_group,
    remove_group_member, remove_group_member_relation, replace_group_member_relation,
};
/// Membership and role probes on a host's own transaction (see
/// [`proxiima_storage_pg::roles_for_subject`]): the answers
/// [`PgOwnerAccessResolver`] gives, with no transaction of their own.
/// [`direct_group_relations`] is the relations written on the person's own
/// membership rows, neither inherited nor folded into one role.
/// [`group_parent`] reads a group's direct parent edge without a tree fence.
/// [`direct_group_relations_of`] and [`group_parents`] read those facts for many subjects or
/// groups in one statement each.
pub use proxiima_storage_pg::{
    direct_group_relations, direct_group_relations_of, group_parent, group_parents, group_role,
    roles_for_subject,
};
/// The `rmcp` crate Proxiima's MCP handler is built on, at the version and
/// feature set the workspace pins (`server`, `transport-streamable-http-server`).
/// A host that implements [`rmcp::ServerHandler`] around [`DynamicHandler`]
/// uses this one rather than declaring its own: two copies would be two
/// unrelated traits. The pin is part of the facade's public API, and so is
/// the exported handler helpers' use of `rmcp`'s request-context and error
/// types. A later `rmcp` major is a breaking change of the facade. Other
/// third-party crates (`sqlx`, `axum`, `tokio`) stay the host's own
/// dependencies.
pub use rmcp;
/// Cancellation token type of [`crate::spiice::SpiiceWorkerContext::cancel`].
pub use tokio_util::sync::CancellationToken;

/// Derive a deployment served surface from the frozen registry, excluding every id
/// in `exclude`. Action-scoped tools expand to `tool:action` granularity
/// (Proxiima's scope gate authorizes them at that granularity), so excluding a
/// tool's name also excludes every one of its actions in one step — nothing
/// is emitted for an excluded `tool.name` at all, so an action added later to
/// an excluded tool never enters the palette.
///
/// The configured palette also carries every core resource scope key.
///
/// Every declared read remains served, including Owner-audience reads and
/// resources. Excluding a read removes its configured key, while
/// [`ServedSurface::admits`] still serves it. Callers must independently hold
/// the exact key in their [`ToolScope`], and owner authorization still applies.
#[must_use]
pub fn served_surface_excluding(
    registry: &SpiiceRegistryFrozen,
    exclude: &[&str],
) -> ServedSurface {
    ServedSurface::Palette(proxiima_core::canonical_scope_keys_excluding(
        registry, exclude,
    ))
}

/// The S3 lane's upload and abort DTOs, its cold store and the
/// expiry sweep's outcome, which [`CitedBlobStore`]'s `prepare_upload`,
/// `stage_upload`, `abort_upload`, `cold_store` and
/// `sweep_expired_uploads` take or return.
pub use proxiima_blob_s3::{
    CitedBlobUploadAbortOutcomeTs, CitedBlobUploadAbortTs, CitedBlobUploadCompleteTs,
    CitedBlobUploadPrepareOutcomeTs, CitedBlobUploadPrepareTs, PresignedHeaderTs, S3ColdStore,
    UploadExpirySweepOutcome,
};
/// The per-call marker behaviors see for host-served MCP tools
/// ([`RuntimeBuilder::host_tools`]).
pub use proxiima_core::HostToolCall;
/// Stream revalidation cadence: the type of [`McpEdge::revalidation`] and of
/// [`RuntimeConfig::stream_revalidation`], and the parameter of
/// [`layered_router_with_revalidation`], [`layered_router_mcp_only`] and
/// [`auth_layer_with_metadata`].
pub use proxiima_core::authz::RevalidationConfig;
/// Field types of [`ToolDescriptor`] and consts of [`Tool`]; a host
/// partitioning tool surfaces by audience reads them. [`ToolEffect`] is also
/// what an [`HostTool`] declares, and [`ToolAnnotations`] the MCP hints
/// it projects to. [`ToolAnswer`] marks a key whose answer is a credential,
/// and [`READ_URL_TOOL`], [`READ_URL_EFFECT`] and [`READ_URL_ANSWER`] declare
/// the read link a host that answers it itself serves.
pub use proxiima_core::catalog::{
    ArgvActionSpec, KeyDeclaration, OwnerNeed, READ_URL_ANSWER, READ_URL_EFFECT, READ_URL_TOOL,
    Replay, ToolAnnotations, ToolAnswer, ToolAudience, ToolEffect,
};
/// Tool names and core-tool metadata for a host that gates or presents its
/// own surface. [`tool_name_matches`] compares a requested name with the
/// canonical or the [`provider_safe_tool_name`] form. [`all_core_resources`]
/// enumerates the core resources' scope keys and [`core_action_meta`] returns
/// the [`CoreActionMeta`] of one core tool action.
pub use proxiima_core::catalog::{
    CoreActionMeta, all_core_resources, core_action_meta, tool_name_matches,
};
/// The request-behavior onion. A behavior wraps [`ToolCtx`] /
/// [`ToolError`]; spiices register one through `proxiima::spiice`.
pub use proxiima_core::catalog::{Next, RequestBehavior, ToolCall};
/// What a tool call answers ([`ToolReply`] of [`ToolContent`] blocks and
/// [`ResourceLink`] follow-ups, which [`HostTools::call`] returns and every
/// behavior passes on) and the borrowed view of one tool a behavior's
/// [`RequestBehavior::visible`] reads.
pub use proxiima_core::catalog::{
    ResourceLink, ToolContent, ToolDescriptorView, ToolReply, ToolSource,
};
/// The host-built behavior chain: [`Next::new`] and
/// [`ToolHost::dispatch_through_behaviors`] take a [`TerminalDispatch`],
/// and [`ScopeGateBehavior`] is the tool-scope gate a host that assembles its
/// own chain names. Host API only; spiices register behaviors, they do not
/// build the chain.
pub use proxiima_core::catalog::{ScopeGateBehavior, TerminalDispatch};
/// An owner archive's files, which [`proxiima_core::Engine::import_owner_archive`] places
/// in the engine's object store ([`CitedBlobStore`] is one) before the import
/// that names them commits.
pub use proxiima_core::owner_inverse::{
    ArchiveEntry, ArchiveFileDigest, ArchiveFileError, ArchiveFiles, ArchiveImportError,
    ImportLease, ImportObjectStore, PlacedObjects,
};
/// Host-bound `CloudEvents` extension attributes
/// ([`AuthzContext::with_publication_extensions`]); the error and value
/// types are what binding returns and `get` reads.
pub use proxiima_core::publication::{
    ExtensionValue, PublicationExtensions, PublicationExtensionsError,
};
/// Ids and payload types public signatures name ([`Engine::ingest_fact`],
/// [`Engine::create_goal`], [`DerivedMemory`], [`DerivationIdentity`],
/// [`SystemOrigin`], [`FactIngestOutcome`], [`MemorySnapshot`],
/// [`Engine::transfer_to_owner`], [`Engine::authorize_fact_ingest`]). The
/// Spiice SDK names some of them under `proxiima::spiice` too; these are the
/// host tier's names for them.
pub use proxiima_core::{
    AbstractionPayload, CitedObjectPayload, EntityId, FactPayload, FactReceiptId, FactTombstone,
    GoalId, GoalPayload, InputContractId, ModelId, OperatorId, PayloadReference,
    PerspectivePayload, ReferenceBinding, SchemaVersion, ScopeRef, SearchProjectionColumnKind,
    SidecarPayload,
};
/// Request, row and outcome types the storage-port methods take and return
/// ([`FactIngestPort`], [`MemoryAuthoringPort`], [`GoalWritePort`],
/// [`EmbeddingJobPort`] and the other `*Port` traits), so a host or backend that
/// implements a port can write its signatures.
pub use proxiima_core::{
    ActiveGoalSummary, AuthorDerivedOutcome, AuthorDerivedRequest, EmbeddableEntityRef,
    EmbeddingJobClaim, EmbeddingJobStatusCounts, EmbeddingWriteOutcome, MembershipRow,
    MemoryGraphIdentity, MemorySchemaSpec, OperatorPhase, goal_write::AchieveGoalAtomicRequest,
    goal_write::CreateGoalAtomicRequest, goal_write::DecomposeGoalAtomicRequest,
    goal_write::GoalAtomicContext, goal_write::GoalDraft, goal_write::GoalReplayOutcome,
    goal_write::GoalReplayRequest, goal_write::ModifyGoalAtomicRequest,
    goal_write::TransitionGoalAtomicRequest, own_erase::SeriesEraseOutcome,
    own_erase::SeriesEraseReport, own_erase::SeriesEraseRequest, own_erase::SeriesEraseSelection,
};
/// Request, response and outcome types of the [`Engine`] verbs a host calls:
/// `get_graph`, `read_fact_citation`, `facts_citing_object`,
/// `list_members`, `move_group_to_personal`, `drain_embedding_jobs`, `reconcile_embeddings`,
/// `embedding_coverage`, `purge_embedding_spaces`, `complete_upload_as_fact`,
/// `inbound_pin_nodes`, `load_sketches`, `memory_counts`,
/// `list_retracted_grounds`, `retracted_grounds_for`, `forgotten`,
/// `try_compose`. Without them a host can call each verb and cannot
/// write its argument or result in a signature.
pub use proxiima_core::{
    AtRevision, DerivedMemoryKind, EmbeddingDrainOutcome, EmbeddingJobDiagnostic,
    EmbeddingJobState, EmbeddingPurgeBatch, EmbeddingPurgeOutcome, EmbeddingReconcileOptions,
    EmbeddingReconcileOutcome, EmbeddingReconcileScope, EmbeddingSpaceCounts,
    EmbeddingSpaceCoverage, EmbeddingSpaceRole, FactCitationReadRequest,
    FactsCitingObjectReadRequest, ForgottenEntry, ForgottenPage, ForgottenPosition,
    GetGraphReadRequest, GetGraphReadResponse, GroundingProvenance, GroundingSchemaSpec,
    GroupMemberPage, GroupMoveCounts, InboundPinFilter, InboundPinQuery,
    MAX_EMBEDDING_DIAGNOSTIC_UNITS, MemoryCounts, MemoryGraphPayloadRow, MemorySketch, PageLimit,
    PinNode, Restorable, RetractedGroundsCounts, RetractedGroundsEntry, RetractedGroundsPage,
    RetractedGroundsRequest, RetractedGroundsSummary, StoragePorts, UploadCompleted,
    UploadCompletionExpectation, query::FactCitationPage, storage_ports::StoragePortsBuilder,
};
/// Host authentication: the argument and error types of
/// [`Authenticator::authenticate`], and [`authenticate`], the one mint of the
/// [`OwnerScope`] witness [`AuthzContext::owner_scope`] returns.
pub use proxiima_core::{AuthError, Credentials, OwnerScope, WriterAttribution, authenticate};
/// Authorization witnesses, permits and the audit contexts the Engine derives
/// for them, so a signature that takes or returns one can be written down.
/// Naming a witness does not let anyone mint it: only the Engine's authorization
/// gates construct these, their constructors are crate-private (the opt-in
/// `testkit` feature adds `*_for_tests` constructors), and these exports confer
/// no authority.
pub use proxiima_core::{
    AuthorizedCitation, AuthorizedFactWrite, OperatorMaintenanceProof, WritePermit,
    fact_ingest::AuthorizedInlineCitedObject, fact_ingest::AuthorizedNodeLinks,
    fact_ingest::UploadSettlement, owner_inverse::EraseAuthorization,
    owner_inverse::ExportAuthorization, owner_inverse::OwnerEraseContext,
    owner_inverse::OwnerExportContext, storage_ports::EmbeddingWriteProof,
    storage_ports::GroupMovePermit, storage_ports::MembershipEndpointAuthority,
    storage_ports::MembershipMemberAuthority, storage_ports::MembershipWritePermit,
    storage_ports::OperatorWriteProof, storage_ports::OwnerWritePermit,
    storage_ports::WriteAuthority,
};
/// The memories a session read before it writes
/// ([`AuthzContext::with_read_set`], #677): the set, one named memory, and
/// the refusal building one gives.
pub use proxiima_core::{BoundReadSet, ReadPin, ReadSet, ReadSetError, ReadSetPolicy};
/// The tool-descriptor and handle vocabulary of [`ToolDescriptor`],
/// [`ToolError`],
/// [`RequestHeaderAllowlist::extract`]: a
/// host that registers or presents its own tools names them.
pub use proxiima_core::{
    CallFn, RequestHeaders, ToolError, UnknownFieldPolicy, catalog::ActionArgSpec,
    catalog::ActionSchema, catalog::DispatcherSchema,
};
/// The storage ports and their handles. [`StoragePortsBuilder`]'s setters take the
/// `*Handle` aliases (`Arc<dyn ...Port>`), [`StoragePortsBuilder::try_build`]
/// returns the `StoragePortsBuildError`, and a host that supplies its own backend
/// ([`Engine::new`]) implements the `*Port` traits those handles
/// wrap.
pub use proxiima_core::{
    CitationPort, EmbeddingJobPort, EmbeddingMaintenancePort, EmbeddingTextPort,
    EmbeddingWritePort, FactIngestPort, GoalReadPort, GoalWritePort, MemoryAuthoringPort,
    MemoryInspectPort, MemoryReadPort, OwnerAccessReadPort, OwnerDropProofPort,
    OwnerEraseAuthorityPort, OwnerInversePort, OwnerMembershipAdminPort, OwnerTransferPort,
    SourceCursorPort, storage_ports::CitationHandle, storage_ports::EmbeddingJobHandle,
    storage_ports::EmbeddingMaintenanceHandle, storage_ports::EmbeddingTextHandle,
    storage_ports::EmbeddingWriteHandle, storage_ports::FactIngestHandle,
    storage_ports::GoalReadHandle, storage_ports::GoalWriteHandle,
    storage_ports::MemoryAuthoringHandle, storage_ports::MemoryInspectHandle,
    storage_ports::MemoryReadHandle, storage_ports::MemoryTransferVeto,
    storage_ports::OwnerAccessReadHandle, storage_ports::OwnerDropProofHandle,
    storage_ports::OwnerEraseAuthorityHandle, storage_ports::OwnerInverseHandle,
    storage_ports::OwnerMembershipAdminHandle, storage_ports::OwnerTransferHandle,
    storage_ports::SourceCursorHandle, storage_ports::StoragePortsBuildError,
    storage_ports::WriteSession, storage_ports::WriteSessionFactory,
    storage_ports::WriteSessionFactoryHandle,
};
/// What a completed upload records about its bytes, and where a store holds
/// them.
pub use proxiima_core::{CompletedBlobDigests, FileLocator};
/// Rows, cursors and edges the read responses carry ([`QueryRequest`],
/// [`QueryResponse`], [`MemoryLineageRequest`],
/// [`FactCitationReadback`], [`EdgeFilter`], [`FactWriteCommand`]): a host that
/// pages a query, reads the change history or follows an edge names them.
pub use proxiima_core::{
    Edge, EdgeEndpoint, EdgeKind, EdgeScope, EdgeTargetProjection, EntityRef, NeighborEdges,
    query::FactCitationCursor, query::GoalRow, query::MemoryLineageCursor, query::QueryCursor,
    query::QueryPage,
};
/// What [`goal_readiness`] answers: a Goal series' held head, its lifecycle
/// state and its prerequisite readiness.
pub use proxiima_core::{GoalHeadReadiness, GoalReadiness};
/// What [`AuthzContext`] reports about its caller: the invoking tool
/// [`AuthzContext::invoking_tool`] returns, and the refusal
/// [`AuthzContext::with_trusted_model_id`] gives.
pub use proxiima_core::{InvokingTool, TrustedModelIdError};
/// What [`MemoryReadPort`]'s pin, Goal-link, sidecar-head and unread-target
/// reads take and return, with the field types those reach.
pub use proxiima_core::{
    PinTargetKind, query::EarlierGoalWords, query::GoalLinkRows, query::PinStar,
    query::ResolvedSidecarHeads, query::SidecarHead, query::SidecarHeadsPage,
    query::SurroundingPin, query::UnreadTargets,
};
/// The publication extension set and plan the Fact write path carries
/// ([`PublicationExtensions::iter`], [`AuthorizedFactWrite`]'s `publication`):
/// a host that binds extensions through
/// [`AuthzContext::with_publication_extensions`] reads them with these.
pub use proxiima_core::{
    PublicationDraft, PublicationPlan, publication::ExtensionEntries, publication::ExtensionEntry,
};
/// What [`ToolCtx`] carries into a [`Tool`] call: the
/// caller provenance ([`ToolCaller`], from [`ToolCtx::caller`]) beside the
/// service bag ([`SpiiceServices`]) a host fills when it runs a tool directly.
pub use proxiima_core::{ToolCaller, ToolCtx};
/// The cited-blob service port's types: [`CitedBlobService`]'s `new`,
/// `prepare_upload` and `abort_upload`, the staged and held blobs
/// [`CitedBlobStore`] returns, and what [`Engine::complete_upload_as_fact`]
/// reports.
pub use proxiima_core::{
    UploadedBlobPayload, storage_ports::CitedBlobHeld, storage_ports::CitedBlobPort,
    storage_ports::CitedBlobService, storage_ports::CitedBlobStaged,
    storage_ports::CitedBlobUploadAborted, storage_ports::CitedBlobUploadCompleted,
    storage_ports::CitedBlobUploadHeader, storage_ports::CitedBlobUploadPrepared,
    storage_ports::ReuseProposal, storage_ports::VerifiedPayload,
};
/// The Fact-with-citation write path: [`FactWriteCommand`],
/// [`Engine::authorize_fact_with_citation`],
/// [`Engine::authorize_fact_with_citation_by_ref`],
/// [`UnitOfWork::read_own_sidecar`] and [`Engine::decompose_goal`] take
/// these drafts and requests and return these outcomes.
pub use proxiima_core::{
    fact_ingest::Citation, fact_ingest::CitedObjectHint, fact_ingest::InlineCitedObjectDraft,
    goal_write::DecomposedGoalOutcome, storage_ports::SidecarSessionRead,
};
/// The native MCP handler: what [`CoreMcpTools::into_dynamic_handler`]
/// returns and what [`McpStreamableService`] serves. A host implements
/// [`rmcp::ServerHandler`] around it, with the `rmcp` re-exported below.
pub use proxiima_server::DynamicHandler;
/// Which protected-resource document [`ResourceServerMetadata`] renders.
pub use proxiima_server::ProtectedResource;
/// What parsing the allowlists ([`OriginAllowlist::parse`],
/// [`RequestHeaderAllowlist::parse`]) return on failure.
pub use proxiima_server::ServerError;
/// What [`ToolHost`]'s dispatch methods return on failure.
pub use proxiima_server::ToolInvocationError;
/// The state [`AuthLayer`] authenticates against.
pub use proxiima_server::security::AuthLayerState;
/// The layers [`McpEdge::router`] and [`layered_router_mcp_only`] apply, for
/// a host that builds its own router: the body cap
/// ([`enforce_body_limit`] at the default, [`body_limit_layer`] at a given
/// size), the listener-wide Host guard, and bearer authentication with
/// protected-resource metadata. [`BodyLimitLayer`], [`HostGuardLayer`],
/// [`AuthLayer`] (over its [`AuthLayerState`]) and [`CorsLayer`] are the
/// types they and [`cors_layer`] return.
pub use proxiima_server::{
    AuthLayer, BodyLimitLayer, CorsLayer, HostGuardLayer, auth_layer_with_metadata,
    body_limit_layer, enforce_body_limit, host_guard_layer, streamable_http_service,
};
/// MCP edge wiring [`layered_router`] takes, and the listener CORS layer.
pub use proxiima_server::{EdgeAuth, OriginAllowlist, cors_layer};
pub use proxiima_server::{
    HostResource, HostResourceContent, HostResourceTemplate, HostResources, HostTool, HostTools,
    MAX_HOST_INSTRUCTIONS_CHARS, McpStreamableService, ToolHost, ToolListNotifier, auth_context,
    mcp_tool_error_to_error_data,
};
/// One scope in [`ResourceServerMetadata::additional_scopes`], and why
/// [`ScopeToken::parse`] refused one.
pub use proxiima_server::{ScopeToken, ScopeTokenError};
/// A host's transaction for a complete group move: it begins with the move's
/// first locks ([`PgPlatformScope::begin_group_move`]).
pub use proxiima_storage_pg::PgGroupMoveTransaction;
/// What [`ProxiimaHost::host_state_erase_context_for_host`] returns. Opaque and
/// authority-free: it grants no erase by itself.
pub use proxiima_storage_pg::PgHostStateEraseContext;
/// Trusted host owner registration on its platform transaction. This performs
/// no authorization or transaction control; the host vouches for the write.
pub use proxiima_storage_pg::access::owner_registry::ensure_owner_row;
/// Compare the stored core definitions with this binary, optionally under the
/// host's [`MissingMigrationPolicy`]. These inspect the caller's connection.
pub use proxiima_storage_pg::definitions::{
    current_matches as core_definitions_match,
    current_matches_with_policy as core_definitions_match_with_policy,
};
/// Read one Fact receipt on a transaction the caller already holds.
///
/// Host name for [`crate::spiice::ingest_receipt`]. The Spiice SDK exports
/// the same function: a spiice that holds a shared lock in its transaction
/// calls it there, under that transaction's owner scope.
pub use proxiima_storage_pg::ingest_receipt;
/// Generate a projection migration and its inverses from the spiice contract.
/// Also available through the Spiice SDK for migration authors.
pub use proxiima_storage_pg::projection::{Artifact, ProjectionArtifacts, projection_artifacts};
/// Typed reads on the caller's transaction.
///
/// Host names for the reads in [`crate::spiice`], run under the owner scope
/// of the transaction the caller holds.
pub use proxiima_storage_pg::{
    MemoryEmbedding, MemoryVersion, cited_objects_present, goal_readiness, lexical_languages,
    lock_memory_shared, memories_citing, memory_embeddings, memory_versions, series_versions,
};
/// What [`HostOwnerTransactions::begin`] returns and what those transactions
/// run. A spiice begins its transaction through [`crate::spiice::owner_transaction`].
pub use proxiima_storage_pg::{OwnerStatement, OwnerTransaction};
/// Owner-RLS boot: the runtime-role guard, the platform scope
/// [`ProxiimaHost::platform_scope_for_host`] returns, and the sqlx →
/// [`StorageError`] classifier for host-state SQL.
pub use proxiima_storage_pg::{
    PgPlatformScope, assert_runtime_rls, is_transient_conflict, map_err,
};
/// The registry, contract and hook vocabulary a host composes and reads back:
/// [`Engine::try_compose`], [`ProxiimaError`], [`SpiiceApp`],
/// [`SpiiceRegistryFrozen`]'s accessors, [`ProxiimaHost::pg_sidecars_for_host`],
/// the authorization hooks ([`AuthorizationHook`], [`OwnerResolver`]) and the
/// sidecar registry's integrity report. The Spiice SDK names some of these under
/// `proxiima::spiice` too.
pub use {
    proxiima_core::{
        AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, AuthzVeto, Band,
        BandComparability, CapabilityTag, CapabilityTagError, CounterRule, DbConstraint, DbTrigger,
        EmbedUnit, EmbeddingRecipe, EmbeddingSlot, Enforcement, EraseLeg, EraseRule, ExportRule,
        ForgetLeg, ForgetRule, ImportRule, KeyShape, LanguagePolicy, MembershipChange,
        OwnerResolver, ProjectionDecl, ProjectionSpec, Provenance, RankSource, Rebuild,
        RecallSearch, ResolvedEmbedUnit, ResourceContract, SchemaContract, SchemaRef, ScopeDecl,
        ScopeKind, SearchProjectionDecl, ShownContext, SpiiceContract, SpiiceDescriptor,
        SpiiceProvenance, SpiiceRegistry, SpiiceRegistryError, SubstringArm, Surface, Tool,
        ToolContract, TransferLeg, TransferRule, WeightedField, schema::MemoryEmbedUnit,
        schema::MemorySearchProjection, schema::MemorySearchProjectionField,
        schema::ProtocolPayload, schema::RenderBands, schema::SchemaInfo, schema::SchemaTombstone,
    },
    proxiima_spiice::{SpiiceBundle, SpiiceWorker, SpiiceWorkerContext},
    proxiima_storage_pg::{
        PgSidecarKey, PgSidecarRegistry, PgSidecarRegistryFrozen, integrity::IntegrityFinding,
        integrity::IntegrityReport, integrity::IntegrityViolation, integrity::ProjectedSchema,
        sidecars::PgGoalSidecar, sidecars::PgMemoryPayload, sidecars::PgMemoryPayloadBatchFuture,
        sidecars::PgMemoryPayloadFuture, sidecars::PgMemorySidecar, sidecars::PgSidecarFuture,
        sidecars::PgSidecarReadCtx, sidecars::SidecarInsertPermit, sidecars::SidecarOwnerMode,
    },
};
/// Maintenance leases and cold-purge retry options and outcomes for
/// [`ConnectedStorage`]. Backend adapters also use the cold store, owner and
/// scope surfaces, change-log pruning and the host-state erase selection
/// [`HostStateEraseReceipt`] carries.
pub use {
    proxiima_core::{
        ColdObjectStore, ObjectStoreId, PurgeDeleted, owner_inverse::CascadedDetail,
        owner_inverse::HostStateLifecycleSurface, owner_inverse::OwnerSurfaces,
        owner_inverse::OwnerSurfacesError, storage_ports::HostStateEraseSelection,
        storage_ports::HostStateFactCopyLocator,
    },
    proxiima_storage_pg::{
        ColdPurgeRetryOptions, ColdPurgeRetryOutcome, EmbeddingMaintenanceLock,
        ObjectPurgePassOutcome, StorageMaintenanceLock, StuckPurgeDebt,
        access::scope_surfaces::ScopeSurfaces,
    },
};

#[cfg(test)]
mod tests {
    use super::{
        ActionName, CapabilitySet, ScopeKey, ServedSurface, SpiiceRegistryFrozen, ToolName,
        ToolScope, served_surface_excluding,
    };
    use proxiima_core::SpiiceRegistry;
    use proxiima_core::Tool;
    use proxiima_core::catalog::core_tools::{CoreGoalTool, SearchMemoriesTool};
    use proxiima_core::protocol::resource as protocol_resource;

    // `SpiiceRegistry::default()` already registers every substrate tool
    // (see `core_tools::register_all`), including the action-scoped
    // `CoreGoalTool` and the flat `SearchMemoriesTool` used below — no
    // spiice needs to be linked in for this palette-derivation test.
    fn registry() -> SpiiceRegistryFrozen {
        SpiiceRegistry::new().freeze_or_panic_for_tests()
    }

    fn tool(name: &str) -> ToolName {
        ToolName::parse(name).expect("a tool name")
    }

    fn key(text: &str) -> ScopeKey {
        ScopeKey::parse(text).expect("a scope key")
    }

    fn configured(surface: &ServedSurface, key: &ScopeKey) -> bool {
        match surface {
            ServedSurface::All => true,
            ServedSurface::Palette(keys) => keys.contains(key),
        }
    }

    #[test]
    fn excluding_an_action_scoped_tool_removes_every_action_entry() {
        let registry = registry();

        let scope = served_surface_excluding(&registry, &[CoreGoalTool::NAME]);

        let ServedSurface::Palette(entries) = &scope else {
            panic!("expected a palette scope")
        };
        assert!(!entries.contains(&ScopeKey::Tool(tool(CoreGoalTool::NAME))));
        assert!(
            !entries.iter().any(|entry| matches!(
                entry,
                ScopeKey::Action { tool, .. } if tool.as_str() == CoreGoalTool::NAME
            )),
            "excluding the tool name must also exclude every tool:action expansion"
        );
        assert!(entries.contains(&ScopeKey::Tool(tool(SearchMemoriesTool::NAME))));
    }

    #[test]
    fn unexcluded_action_scoped_tool_keeps_every_action() {
        let registry = registry();

        let scope = served_surface_excluding(&registry, &[]);

        assert!(configured(
            &scope,
            &ScopeKey::action(
                tool(CoreGoalTool::NAME),
                ActionName::parse("set").expect("an action name")
            )
            .expect("a leaf")
        ));
        assert!(configured(&scope, &key(SearchMemoriesTool::NAME)));
        assert!(
            !configured(&scope, &key(CoreGoalTool::NAME)),
            "flat entry must not leak for an action-scoped tool"
        );
    }

    /// The canonical configured keys include each core resource, even though
    /// deployment read admission also follows its declaration.
    #[test]
    fn palette_admits_every_core_resource() {
        let registry = registry();

        let scope = served_surface_excluding(&registry, &[]);

        for resource in proxiima_core::all_core_resources() {
            assert!(
                configured(&scope, &key(resource.scope_key)),
                "palette must admit resource scope key {}",
                resource.scope_key
            );
        }
    }

    /// Excluding a resource drops its key from the palette, but a core
    /// resource is a read, and the scope gate admits reads under every
    /// palette: the exclusion no longer narrows it.
    #[test]
    fn excluding_a_resource_drops_its_key_but_not_the_read() {
        let registry = registry();

        let scope = served_surface_excluding(&registry, &[protocol_resource::MEMORY]);

        assert!(!configured(&scope, &key(protocol_resource::MEMORY)));
        let memory = proxiima_core::all_core_resources()
            .find(|resource| resource.scope_key == protocol_resource::MEMORY)
            .expect("the memory resource");
        assert!(
            scope.admits(&key(protocol_resource::MEMORY), memory.declaration()),
            "a read-only resource is admitted whatever the palette holds"
        );
        assert!(
            configured(&scope, &key(protocol_resource::SCHEMAS)),
            "excluding one resource must not remove the others"
        );
    }

    #[test]
    fn excluding_an_owner_read_keeps_it_served_without_granting_the_caller_its_key() {
        let registry = registry();
        let name = "core_list_members";
        let scope = served_surface_excluding(&registry, &[name]);
        let declared = registry
            .mcp_tool("core_list_members")
            .expect("the member list")
            .declaration(None);
        assert!(!configured(&scope, &key(name)));
        assert!(scope.admits(&key(name), declared));
        let capabilities = CapabilitySet {
            tool_scope: ToolScope::Palette(Vec::new()),
            served_surface: scope,
        };
        assert!(!capabilities.admits(&key(name), declared));
    }

    /// A host extends the canonical palette with its own flat tools by their
    /// `ToolName`; the typed key cannot be mistaken for a leaf or a resource.
    #[test]
    fn a_host_adds_its_flat_tools_to_the_canonical_palette_by_name() {
        let ServedSurface::Palette(mut entries) = served_surface_excluding(&registry(), &[]) else {
            panic!("expected a palette scope")
        };
        entries.push(ScopeKey::Tool(tool("host_echo")));
        let scope = ServedSurface::Palette(entries);

        assert!(configured(&scope, &key("host_echo")));
        assert!(configured(&scope, &key(SearchMemoriesTool::NAME)));
        assert!(ToolName::parse("host_echo:set").is_err());
        assert!(ToolName::parse("resource:host_echo").is_err());
    }
}
