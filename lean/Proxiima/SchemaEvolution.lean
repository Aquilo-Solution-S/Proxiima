/-! # Schema evolution -/

namespace Proxiima.SchemaEvolution

/-- The inputs checked before ordering the executable steps. -/
inductive ScheduleInput where
  | owningMigrationAnchors
  | explicitDependencies
  | crossSchemaProducers
  | earlierAnchorsInOwningLane
  deriving DecidableEq

/-- The inputs that order one composed host's evolution steps. -/
def scheduleInputs : List ScheduleInput :=
  [.owningMigrationAnchors, .explicitDependencies, .crossSchemaProducers, .earlierAnchorsInOwningLane]

/-- The inputs of an owner-scoped conversion. -/
inductive ConversionInput where
  | ownedSourceAdmissionsIncludingForgotten
  | earlierMappingsForOwner
  | earlierForeignMappingsForReferencedTargets
  deriving DecidableEq

/-- The transform receives one owner's historical admissions and only the earlier mappings it may inspect. -/
def conversionInputs : List ConversionInput :=
  [.ownedSourceAdmissionsIncludingForgotten, .earlierMappingsForOwner, .earlierForeignMappingsForReferencedTargets]

/-- The obligations of the declared source-to-target relation. -/
inductive MappingCheck where
  | everySourceMapped
  | everyTargetDeclaredAndMapped
  | sameOwner
  | sameAdmissionKind
  | compatibleRetainedState
  /-- `Causa.admitsGoalPlacement`. -/
  | goalSeriesWholeInOrder
  /-- `Causa.admitsEvidencePins`. -/
  | goalEvidenceGoesWithItsMemory
  deriving DecidableEq

/-- Every source and target participates in an owner-preserving relation, including splits and merges. A Goal's target series holds each of its source series whole and in order (`Causa.admitsGoalPlacement`), and a Goal version's evidence pin goes only with its memory (`Causa.admitsEvidencePins`), so a read of a version shows the evidence it showed before the cutover, along the memories' new ids. -/
def mappingChecks : List MappingCheck :=
  [.everySourceMapped, .everyTargetDeclaredAndMapped, .sameOwner, .sameAdmissionKind,
   .compatibleRetainedState, .goalSeriesWholeInOrder, .goalEvidenceGoesWithItsMemory]

/-- Goal fields carrying exact version targets during cutover. -/
inductive GoalPinRole where
  | assignment
  | dependency
  | evidence
  | motivation
  | closeFact
  | writeAct
  deriving DecidableEq

/-- The exact Goal pins checked at cutover. -/
def goalPinRoles : List GoalPinRole :=
  [.assignment, .dependency, .evidence, .motivation, .closeFact, .writeAct]

/-- How retained identities are routed after transformation. -/
inductive IdentityRoute where
  | retainAdmissionAndSeries
  | primaryForHistoricalReplay
  | everySuccessorForCaptureErase
  deriving DecidableEq

/-- A target can retain its admission and series identity, replay follows the primary target, and capture erase follows every successor. -/
def identityRoutes : List IdentityRoute :=
  [.retainAdmissionAndSeries, .primaryForHistoricalReplay, .everySuccessorForCaptureErase]

/-- The Goal collaboration obligations of successor admissions. -/
inductive CollaborationCheck where
  | sameAuthorityOnEveryMergeContributor
  | sameAuthorityOnEachSplitSuccessor
  | compatibleGeneration
  deriving DecidableEq

/-- A cutover carries exact collaboration authority with its generation. -/
def collaborationChecks : List CollaborationCheck :=
  [.sameAuthorityOnEveryMergeContributor, .sameAuthorityOnEachSplitSuccessor, .compatibleGeneration]

/-- The source lock sequence used before transformation. -/
inductive SourceFence where
  | admissionTables
  | sortedSourceSchemaKeys
  | ownerRouteLocks
  | sourceGoalHeads
  | ownerRelationLocks
  deriving DecidableEq

/-- Evolution locks the admission tables, then the ordered source schema keys, then tries each source Owner's route revision lock shared in ascending order without waiting, then the head lifecycle lock of each series with a version in a source schema, then each such Goal Owner's relation lock exclusive, each in ascending order without waiting, before it reads an Owner's rows. A purge holding a route lock can wait on a transfer that waits on the admission tables, and a Goal writer holding a head's lock or a relation lock waits on them too. A held readiness read holds its head's lock, and a declaration of a prerequisite or a follow-up holds its Owner's relation lock from before it reads the heads it admits against, each until its transaction ends, so the evolution can neither move a held head nor retire a series a declaration in flight names. A lock not taken rolls the whole migration transaction back to retry. -/
def sourceFenceOrder : List SourceFence :=
  [.admissionTables, .sortedSourceSchemaKeys, .ownerRouteLocks, .sourceGoalHeads, .ownerRelationLocks]

/-- The maximum attempts of a migration transaction whose schema evolution found a source Owner's route revision lock, a source Goal head's lifecycle lock or a source Goal Owner's relation lock held. -/
def routeLockRetryAttempts : Nat := 5

/-- The per-attempt multiplier of the route revision lock retry delay, in milliseconds. -/
def routeLockRetryDelayMillis : Nat := 100

/-- The fences acquired by erase where it serializes with evolution, with a purge batch and with every holder of the Owner's fence. -/
inductive EraseFence where
  | evolutionTables
  | routeRevisionLock
  | ownerFence
  | membershipLocks
  deriving DecidableEq

/-- Erase waits on the evolution tables, then takes the Owner's route revision lock shared, before its owner fence. Its membership tree and owner-kind locks come after the owner fence, as a holder of the Owner's shared fence takes them when it reads the Owner's authority, so neither waits for the other while holding what the other needs. The erase reads its admission once, under the membership tree lock of the Owner's id, and holds that lock to its commit. A first registration of the id as a person takes the same lock after the owner fence, so a person registered while a source-scope erase runs under the shared owner fence commits after the erase. A unit that read its subject's authority, which takes the owner-kind lock, and then registers the subject takes the tree lock after it, the reverse of a membership write; PostgreSQL aborts one of the two as a deadlock: an aborted transaction reruns whole (`Proxiima.Admission.retryTransaction`), and an aborted unit answers `capacity_exhausted`, which a caller that retries runs in a fresh unit (`Proxiima.HostState.unitRetriedWhole`). -/
def eraseFenceOrder : List EraseFence := [.evolutionTables, .routeRevisionLock, .ownerFence, .membershipLocks]

/-- The cutover order from anchored SQL through the remaining lane SQL. -/
inductive CutoverStage where
  | runSqlThroughAnchor
  | transformOwnerInputs
  | checkpointStepConstraints
  | retireSourcesAndFinishClosure
  | runTrailingSql
  deriving DecidableEq

/-- Trailing SQL follows closure and source retirement. -/
def cutoverOrder : List CutoverStage :=
  [.runSqlThroughAnchor, .transformOwnerInputs, .checkpointStepConstraints, .retireSourcesAndFinishClosure, .runTrailingSql]

/-- Final actions of the cutover transaction after all conversions. -/
inductive ClosureStage where
  | rejectUnresolvedIncomingPins
  | validateTargetsAndGraph
  | enforceDeferredDataConstraints
  | removePermits
  deriving DecidableEq

/-- Final validation holds the conversion permits through deferred constraint checks. -/
def closureChecks : List ClosureStage :=
  [.rejectUnresolvedIncomingPins, .validateTargetsAndGraph, .enforceDeferredDataConstraints, .removePermits]

/-- Which state a payload rewrite rebuilds or replaces. -/
inductive RebuildPart where
  | projections
  | sketches
  | embeddingJobsForMappedSpaces
  | discardObsoleteVectorsAndClaims
  deriving DecidableEq

/-- Generated payload state is rebuilt and embedding spaces follow the mapping without carrying old vectors or claims. A memory keeps the search projection of its current schema and no other: the source schema's row goes also where the target has no projection or no table. Host vector publication and this rebuild serialize on the admission tables. A publication that follows the rebuild must still match the live schema before it commits its head. -/
def rebuildParts : List RebuildPart :=
  [.projections, .sketches, .embeddingJobsForMappedSpaces, .discardObsoleteVectorsAndClaims]

/-- Steps in the boot-time inverse for a retired Fact. -/
inductive RetiredDrainStep where
  | inventoryRawAdmissionsByAscendingOwnerPages
  | commitEachOwnerPage
  | resumeFromRemainingAdmissions
  deriving DecidableEq

/-- Retired Fact drain uses raw admissions and resumes at committed page boundaries. -/
def retiredDrain : List RetiredDrainStep :=
  [.inventoryRawAdmissionsByAscendingOwnerPages, .commitEachOwnerPage, .resumeFromRemainingAdmissions]

/-- What a retirement declares about the Fact's stamped table. A table that an active schema or another retirement declares is outside this rule. That declaration decides what happens to its rows. -/
inductive RetiredFactTable where
  | named
  | neverHadOne
  | leftOut
  deriving DecidableEq

/-- What a host start does with a retired Fact. -/
inductive RetiredFactStart where
  | drain
  | refuse
  deriving DecidableEq

/-- A Fact that never had a table is retired by its schema alone. A declaration that leaves out a stamped table that no active schema or other retirement declares does not start, so no row of it stays behind. -/
def retiredFactStart : RetiredFactTable → RetiredFactStart
  | .named | .neverHadOne => .drain
  | .leftOut => .refuse

/-- A start drains exactly the declarations that leave no stamped table out. -/
theorem retiredFact_drains_iff_complete (table : RetiredFactTable) :
    retiredFactStart table = .drain ↔ table ≠ .leftOut := by
  cases table <;> decide

end Proxiima.SchemaEvolution
