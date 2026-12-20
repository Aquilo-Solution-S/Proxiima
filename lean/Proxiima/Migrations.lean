/-! # Migrations -/

namespace Proxiima.Migrations

/-- Which entry points can apply migration DDL. -/
inductive SchemaEntry where
  | explicitMigrate
  | serving
  | maintenance
  | pendingPlan
  deriving DecidableEq

/-- The schema operation performed by each entry point. -/
inductive SchemaWork where
  | apply
  | validate
  | plan
  deriving DecidableEq

/-- Only the explicit migration entry point applies schema changes. -/
def schemaWork : SchemaEntry → SchemaWork
  | .explicitMigrate => .apply
  | .serving | .maintenance => .validate
  | .pendingPlan => .plan

/-- The checks required before a validating preflight succeeds. -/
inductive PreflightCheck where
  | ledgerIntegrity
  | coreBaselineAndDefinitions
  | allNonCoreMigrationsApplied
  | sidecarOwnerRls
  | candidateDefinitions
  | schemaEvolutions
  deriving DecidableEq

/-- Schema readiness checks. -/
def preflightChecks : List PreflightCheck :=
  [.ledgerIntegrity, .coreBaselineAndDefinitions, .allNonCoreMigrationsApplied,
   .sidecarOwnerRls, .candidateDefinitions, .schemaEvolutions]

/-- The possible identities of the core ledger at admission. -/
inductive CoreHistory where
  | blankWithoutSchema
  | baselineWithoutEarlierRows
  | exactPreviousHead
  | unreconciled
  deriving DecidableEq

/-- How core proceeds after classifying its ledger. -/
inductive CoreAdmission where
  | install
  | continueFromBaseline
  | adoptInMigrationTransaction
  | requireReset
  deriving DecidableEq

/-- Only a blank store, the baseline or the exact previous head can enter core migration. -/
def coreAdmission : CoreHistory → CoreAdmission
  | .blankWithoutSchema => .install
  | .baselineWithoutEarlierRows => .continueFromBaseline
  | .exactPreviousHead => .adoptInMigrationTransaction
  | .unreconciled => .requireReset

/-- The largest sequential version attributable to the core lane. -/
def coreVersionCeiling : Nat := 9999

/-- How the host handles a recorded version missing from its composed sources. -/
inductive MissingVersionPolicy where
  | reject
  | allow
  deriving DecidableEq

/-- The declared environment default for missing recorded versions. -/
def missingVersionDefault : String := "reject"

/-- Whether a recorded version is admitted by the source union's missing-version check. -/
def recordedVersionAdmitted : MissingVersionPolicy → (shipped : Bool) → Bool
  | .reject, false => false
  | .reject, true | .allow, false | .allow, true => true

/-- The private lane's relationship to unknown history when work is pending. -/
inductive PrivateLaneHistory where
  | pendingRootBesideUnknown
  | laterPendingBeforeUnknown
  | compatible
  deriving DecidableEq

/-- A private lane conflict that admitting unknown versions cannot waive. -/
inductive LineageConflict where
  | replaced
  | diverged
  deriving DecidableEq

/-- A pending root beside unknown history means replacement and later pending work before unknown history means divergence. -/
def privateLineage : PrivateLaneHistory → Option LineageConflict
  | .pendingRootBesideUnknown => some .replaced
  | .laterPendingBeforeUnknown => some .diverged
  | .compatible => none

/-- The relation of the recorded definitions to the running binary. -/
inductive DefinitionRecord where
  | missingOrChangedChecksum
  | matchingChecksum
  | newerRelease
  | malformedRelease
  deriving DecidableEq

/-- How the definitions pass treats its recorded state. -/
inductive DefinitionWork where
  | reinstall
  | keep
  | refuse
  deriving DecidableEq

/-- Newer definitions stay in place only under Allow, and an absent or changed checksum calls for reinstallation. -/
def definitionWork : DefinitionRecord → MissingVersionPolicy → DefinitionWork
  | .missingOrChangedChecksum, .reject | .missingOrChangedChecksum, .allow => .reinstall
  | .matchingChecksum, .reject | .matchingChecksum, .allow | .newerRelease, .allow => .keep
  | .newerRelease, .reject | .malformedRelease, .reject | .malformedRelease, .allow => .refuse

/-- The two core schema lanes selected by where a store keeps its vectors. -/
inductive VectorLane where
  | local
  | hostIndex
  deriving DecidableEq

/-- Whether the lane applies a core migration given its pgvector requirement. -/
def appliesCoreMigration : VectorLane → (pgvectorOnly : Bool) → Bool
  | .local, true | .local, false | .hostIndex, false => true
  | .hostIndex, true => false

/-- The order and direction of a composed migration run. -/
inductive SourceOrder where
  | coreFirst
  | linkedSourcesInCompositionOrder
  | upMigrationsInMigratorOrder
  deriving DecidableEq

/-- Core precedes linked sources and each source applies only up migrations in migrator order. -/
def sourceOrder : List SourceOrder :=
  [.coreFirst, .linkedSourcesInCompositionOrder, .upMigrationsInMigratorOrder]

/-- Placement of migration ledgers. -/
inductive LedgerSelection where
  | coreDefault
  | spiiceDefault
  | explicitlyConfigured
  deriving DecidableEq

/-- The table selected by a migration source's configuration. -/
inductive LedgerPlacement where
  | publicCoreLedger
  | publicIdDerivedLedger
  | configuredLedger
  deriving DecidableEq

/-- Spiices derive a durable public ledger unless they configure their own. -/
def ledgerPlacement : LedgerSelection → LedgerPlacement
  | .coreDefault => .publicCoreLedger
  | .spiiceDefault => .publicIdDerivedLedger
  | .explicitlyConfigured => .configuredLedger

/-- Maximum byte length of a spiice id in a derived ledger name. -/
def maxLedgerIdBytes : Nat := 40

/-- The advisory lock key shared by migration sessions and source transactions. -/
def lockKey : Nat := 0x70726f786d696772

/-- The default wait for migration locks in milliseconds. -/
def lockWaitMillis : Nat := 5000

/-- How migrations dispose of session state on completion or cancellation. -/
inductive SessionDisposal where
  | markCloseOnDropBeforeChangingState
  | closeAndReleaseSessionState
  deriving DecidableEq

/-- Mark the connection for close before it can retain session state. -/
def sessionDisposal : List SessionDisposal := [.markCloseOnDropBeforeChangingState, .closeAndReleaseSessionState]

/-- The transaction boundaries of source migration and final schema installation. -/
inductive MigrationTransaction where
  | requireTransactionalSource
  | sourceSqlAndLedger
  | finalCandidateDefinitionsAndPolicies
  deriving DecidableEq

/-- Refuse nontransactional source work, and commit the final catalog installation with its policies. -/
def migrationTransactions : List MigrationTransaction :=
  [.requireTransactionalSource, .sourceSqlAndLedger, .finalCandidateDefinitionsAndPolicies]

/-- The maximum attempts for a source transaction encountering shared-catalog contention. -/
def catalogRetryAttempts : Nat := 5

/-- The per-attempt multiplier of the shared-catalog retry delay, in milliseconds. -/
def catalogRetryDelayMillis : Nat := 100

/-- The steps that prepare a private ledger in the migration transaction. -/
inductive LedgerProtection where
  | createFromCoreTrackingShape
  | revokeNonOwnerWrites
  | refuseResidualWriteGrants
  deriving DecidableEq

/-- Private ledgers are prepared with writes confined to their owner. -/
def ledgerProtection : List LedgerProtection :=
  [.createFromCoreTrackingShape, .revokeNonOwnerWrites, .refuseResidualWriteGrants]

/-- What the repository migration check requires of a lane. -/
inductive HistoryCheck where
  | preserveReleasedBlobsInActiveLanes
  | retireOnlyEmptySpiiceLanes
  | requireVersionedSqlFilenames
  | newVersionsAboveReleasedLaneHead
  | distinctVersionsWithinLane
  | excludeMutableDefinitions
  | pendingEpochOnlyForNextRelease
  deriving DecidableEq

/-- Released migration history, filenames and numbering are checked per lane. -/
def historyChecks : List HistoryCheck :=
  [.preserveReleasedBlobsInActiveLanes, .retireOnlyEmptySpiiceLanes, .requireVersionedSqlFilenames,
   .newVersionsAboveReleasedLaneHead, .distinctVersionsWithinLane, .excludeMutableDefinitions,
   .pendingEpochOnlyForNextRelease]

/-- What the schema inspection tool does with its temporary database and output. -/
inductive InspectionStep where
  | createDisposableDatabase
  | replayEmbeddedSources
  | dumpSeparatedSchemasWithoutLedgers
  | normalizeDumpPreamble
  | dropDisposableDatabaseOnExit
  deriving DecidableEq

/-- Inspection replays into an isolated database and drops that database when finished. -/
def inspectionSteps : List InspectionStep :=
  [.createDisposableDatabase, .replayEmbeddedSources, .dumpSeparatedSchemasWithoutLedgers,
   .normalizeDumpPreamble, .dropDisposableDatabaseOnExit]

/-- Sources in order for the development CLI's database URL. -/
inductive DevDatabaseSource where
  | databaseUrlFlag
  | databaseUrlSetting
  deriving DecidableEq

/-- The development migration CLI prefers its URL flag over the environment. -/
def devDatabaseSources : List DevDatabaseSource := [.databaseUrlFlag, .databaseUrlSetting]

/-- Required checks for the development database reset. -/
inductive ResetCheck where
  | exactConfirmation
  | localConnection
  | unprotectedDatabase
  | censusForeignDependents
  | deletePermissionForDependentLedgersOnOptIn
  deriving DecidableEq

/-- The development reset inspects dependencies and requires opt-in before clearing other lanes. -/
def resetChecks : List ResetCheck :=
  [.exactConfirmation, .localConnection, .unprotectedDatabase, .censusForeignDependents,
   .deletePermissionForDependentLedgersOnOptIn]

/-- Work committed together by the development database reset. -/
inductive ResetWork where
  | dropProxiimaSchemas
  | dropCompiledSpiiceLedgers
  | deleteUnattributedAndDependentRowsOnOptIn
  | deleteAttributableSharedVersions
  deriving DecidableEq

/-- The reset drops schemas and compiled ledgers, then clears opted-in dependent rows before attributable shared versions. -/
def resetCommit : List ResetWork :=
  [.dropProxiimaSchemas, .dropCompiledSpiiceLedgers, .deleteUnattributedAndDependentRowsOnOptIn,
   .deleteAttributableSharedVersions]

/-- Decisions on preflight failures requiring operator action. -/
inductive ReadinessFailure where
  | unreconciledCoreHistory
  | pendingCoreOrLinkedMigration
  | missingRequiredSidecarState
  deriving DecidableEq

/-- Admission errors that distinguish reset from migration. -/
inductive ReadinessRefusal where
  | requireReset
  | requireMigration
  deriving DecidableEq

/-- Boot preserves typed migration and reset refusals. -/
def readinessRefusal : ReadinessFailure → ReadinessRefusal
  | .unreconciledCoreHistory => .requireReset
  | .pendingCoreOrLinkedMigration | .missingRequiredSidecarState => .requireMigration

/-- Shared-catalog retry classifications. -/
inductive CatalogFailure where
  | concurrentTupleChange
  | uniqueViolationOnRoleCatalog
  | other
  deriving DecidableEq

/-- Only shared-catalog contention is eligible for the migration retry budget. -/
def retryCatalog : CatalogFailure → Bool
  | .concurrentTupleChange | .uniqueViolationOnRoleCatalog => true
  | .other => false

/-- How one step on the migration transaction answers. -/
inductive StepAnswer where
  /-- The step ran; the transaction stays open for the next step or the commit. -/
  | done
  /-- The step refused, with or without a failed statement. -/
  | refused
  deriving DecidableEq

/-- Whether the caller of a migration transaction may still run a step on it or commit it. -/
inductive TransactionState where
  /-- Every step so far ran; the caller may run another step or commit. -/
  | open
  /-- A step refused: the caller holds nothing to run a step on or to commit. The step asked for the rollback before it answered; a retry begins a new transaction. -/
  | closed
  deriving DecidableEq

/-- A refused step closes the migration transaction to its caller, so no later step or commit runs on it; only a step that ran leaves it open. A run of steps stays open exactly when none refused (`Causa.migration_stays_open_iff_no_step_refused`). -/
def transactionAfter : TransactionState → StepAnswer → TransactionState
  | .open, .done => .open
  | .open, .refused => .closed
  | .closed, .done | .closed, .refused => .closed

/-- A migration transaction is open after a step only when it was open before and the step ran. -/
theorem transaction_open_only_past_a_step_that_ran (s : TransactionState) (a : StepAnswer) :
    transactionAfter s a = .open ↔ s = .open ∧ a = .done := by
  cases s <;> cases a <;> simp [transactionAfter]

end Proxiima.Migrations
