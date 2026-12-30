import Proxiima.Migrations

/-! # Embeddings -/

namespace Proxiima.Embeddings

/-- Request timeout in seconds when the host leaves it unset. -/
def requestSeconds : Nat := 120
/-- Longest request timeout in seconds. -/
def requestSecondsMax : Nat := 3600
/-- Longest wait in seconds of a search for the vector of its words. A person waits for the answer, and a search by words needs none. A shorter request timeout of the host still counts. -/
def querySecondsMax : Nat := 10
/-- Texts per provider batch when the host leaves it unset. -/
def batchSize : Nat := 32
/-- Maximum texts per provider batch. -/
def batchSizeMax : Nat := 1024
/-- Batches a drain pass sends at once, each its Owners' claims at once, when the host leaves it unset. -/
def drainConcurrency : Nat := 1
/-- Maximum batches a drain pass sends at once. -/
def drainConcurrencyMax : Nat := 64
/-- First idle poll interval in seconds when the host leaves it unset. -/
def idleSeconds : Nat := 5
/-- Largest configured first idle poll interval in seconds. -/
def idleSecondsMax : Nat := 3600
/-- Idle poll backoff ceiling in seconds. -/
def idleBackoffSeconds : Nat := 60
/-- Stale claim timeout in seconds when the host leaves it unset. -/
def staleClaimSeconds : Nat := 900
/-- Largest stale claim timeout in seconds. -/
def staleClaimSecondsMax : Nat := 86400
/-- Divide the stale claim interval by this number for heartbeat and reclaim throttling. -/
def heartbeatDivisor : Nat := 3
/-- Largest number of memory IDs in a diagnostics request. -/
def diagnosticsMax : Nat := 256
/-- Default candidate budget for startup and engine reconciliation. -/
def reconcileDefaultLimit : Nat := 50000
/-- Page cardinality and downstream probes per head relation in one reconcile or host-index sweep page. -/
def reconcilePageSize : Nat := 2000
/-- Number of owners routed per reconcile owner page, and owners whose stale claims one reclaim transaction of a pass over every owner locks and resets. -/
def reconcileOwnerPageSize : Nat := 1000
/-- Wall-clock ceiling in seconds for the embedding worker's best-effort startup reconcile before entering the gated drain loop. -/
def startupReconcileSeconds : Nat := 10
/-- Maximum blocked owners whose routes one drain pass refreshes concurrently. -/
def blockedRouteRefreshBatch : Nat := 16
/-- Wall-clock ceiling in seconds for refreshing blocked owner routes in one drain pass. -/
def blockedRouteRefreshSeconds : Nat := 2
/-- Characters of one passage. A text is embedded passage by passage, so that one matter of a long text is found like a text of its own. -/
def passageChars : Nat := 300
/-- Minimum client character cap: room for a query with its instruction, which is longer than any passage. -/
def inputCapMin : Nat := 4095
/-- Character cap for the canonical host when the input ceiling is unset. -/
def inputCapDefault : Nat := 16384
/-- The vector width when the canonical host leaves it unset. -/
def defaultWidth : Nat := 1024
/-- Nested-prefix requests are off by default in the canonical host. -/
def defaultMatryoshka : Bool := false
/-- Default embedding slot. -/
def defaultSlot : String := "default"
/-- Maximum sampled chunks in an owner and embedding-space canary stratum. -/
def recallSampleCap : Nat := 32
/-- Neighbors compared by the recall canary. -/
def recallNeighbors : Nat := 10
/-- Maximum prefix bytes collected for a provider error diagnostic. -/
def errorBodyPrefixBytes : Nat := 512

/-- Minimum pgvector version accepted by the PostgreSQL vector lane. -/
def pgvectorMinimum : List Nat := [0, 8, 0]

/-- Component count for the 384-wide lane. -/
def width384 : Nat := 384
/-- Component count for the 768-wide lane. -/
def width768 : Nat := 768
/-- Component count for the 1024-wide lane. -/
def width1024 : Nat := 1024
/-- Component count for the 1536-wide lane. -/
def width1536 : Nat := 1536
/-- Component count for the 2048-wide lane. -/
def width2048 : Nat := 2048
/-- Component count for the 3072-wide lane. -/
def width3072 : Nat := 3072

/-- Widths by component count, in ascending order. -/
def indexedWidths : List Nat := [width384, width768, width1024, width1536, width2048, width3072]

/-- Parts of the selected vector storage lane. -/
inductive VectorStoragePart where
  | heads | pgvector | localVectors
  deriving DecidableEq

/-- Both lanes keep heads, and the PostgreSQL lane also installs pgvector and stores vectors locally. -/
def vectorStorageParts : Proxiima.Migrations.VectorLane → List VectorStoragePart
  | .local => [.heads, .pgvector, .localVectors]
  | .hostIndex => [.heads]

/-- The placeholder required and substituted by a query instruction. -/
def queryPlaceholder : String := "{query}"
/-- The environment sequence expanded to a newline in the query template. -/
def queryNewlineEscape : String := "\\n"

/-- Instruction source for a search query. -/
inductive QueryWording where
  | named | default | original
  deriving DecidableEq

/-- A search takes its named instruction, then the default, then the original query. -/
def queryWording : (named : Bool) → (hasDefault : Bool) → QueryWording
  | true, true | true, false => .named
  | false, true => .default
  | false, false => .original

/-- An owner route has zero, one or two bindings with different spaces. -/
inductive Route where
  | absent | current | nextOnly | moving
  deriving DecidableEq

/-- A position in the owner route. -/
inductive RoutePosition where
  | current | next
  deriving DecidableEq

/-- Queue each admission in current-then-next order where those spaces exist. -/
def writeSpaces : Route → List RoutePosition
  | .absent => []
  | .current => [.current]
  | .nextOnly => [.next]
  | .moving => [.current, .next]

/-- Search uses the current owner binding while the next space fills. -/
def searchSpace : Route → Option RoutePosition
  | .absent | .nextOnly => none
  | .current | .moving => some .current

/-- Entry points that resolve the data owner's embedding route. -/
inductive RouteUse where
  | write | drain | search | reconcile | reconcileOwner | purge
  deriving DecidableEq

/-- What the engine does when the owner route lookup refuses. -/
inductive RouteFailure where
  | refuse | release | lexical | skip
  deriving DecidableEq

/-- Route failures refuse writes, single-owner reconcile, and purge; yield lexical search; and release or skip sweep work. -/
def routeFailure : RouteUse → RouteFailure
  | .write | .reconcileOwner | .purge => .refuse
  | .drain => .release
  | .search => .lexical
  | .reconcile => .skip

/-- Embedding configuration outcomes for the canonical host. -/
inductive ProviderConfig where
  | disabled | enabled | refuse
  deriving DecidableEq

/-- Both endpoint and model enable embeddings, and a partial configuration refuses startup. -/
def providerConfig : (endpoint : Bool) → (model : Bool) → (overrideSet : Bool) → ProviderConfig
  | true, true, true | true, true, false => .enabled
  | false, false, false => .disabled
  | false, false, true | true, false, true | true, false, false
  | false, true, true | false, true, false => .refuse

/-- Where the canonical host takes each Owner's embedding route from. -/
inductive RouteSource where
  /-- The single-model settings, as `providerConfig` reads them. -/
  | settings
  | router
  | refuse
  deriving DecidableEq

/-- A router URL routes every Owner, and a single-model setting beside it refuses startup. -/
def routeSource : (routerUrl : Bool) → (singleModelSetting : Bool) → RouteSource
  | true, false => .router
  | true, true => .refuse
  | false, true | false, false => .settings

/-- The owner route a router answer names by the targets it carries. -/
def routeOfTargets : (current : Bool) → (next : Bool) → Route
  | false, false => .absent
  | true, false => .current
  | false, true => .nextOnly
  | true, true => .moving

/-- Longest wait in seconds of a router client for an Owner's route. A search, and a write, wait for the answer. A shorter request timeout of the client still counts. -/
def routeSecondsMax : Nat := 10
/-- Seconds a router client reuses an Owner's route before it asks the router again. -/
def routeCacheSeconds : Nat := 10
/-- Owners whose routes one router client keeps at once. -/
def routeCacheOwners : Nat := 4096
/-- Largest route answer in bytes a router client reads. -/
def routeBodyBytes : Nat := 65536

/-- The phases of admitting ordinary embedding work. -/
inductive AdmissionPhase where
  | resolveRoute | enqueueWithWrite | commit | drain
  deriving DecidableEq

/-- Admission queues routed work in its transaction, and provider work follows commit. Every Memory version of an embeddable schema and every Goal version is admitted this way. -/
def admissionOrder : List AdmissionPhase := [.resolveRoute, .enqueueWithWrite, .commit, .drain]

/-- The closed embedding eligibility state of a schema ID. -/
inductive SchemaEligibility where
  | unknown
  | everyLayerDeclines
  | aLayerEmbeds
  deriving DecidableEq

/-- A memory's schema ID is excluded only when every memory layer registered under it declines embeddings. No Goal is excluded: core embeds each Goal version from its title and text, whatever the payload schema declares. -/
def schemaEmbeddable : SchemaEligibility → Bool
  | .unknown | .aLayerEmbeds => true
  | .everyLayerDeclines => false

/-- Kinds of calls to the embedding provider. -/
inductive ProviderCall where
  | indexing
  | query
  deriving DecidableEq

/-- The client gate state observed at dispatch. -/
inductive ClientState where
  | ready
  | backingOff
  | paused
  deriving DecidableEq

/-- Queries bypass transient indexing backoff, while configuration pauses block both call kinds. -/
def admitCall : ClientState → ProviderCall → Bool
  | .ready, .indexing | .ready, .query | .backingOff, .query => true
  | .backingOff, .indexing | .paused, .indexing | .paused, .query => false

/-- The final outcome of a provider call that the drain may receive, or a call the backed-off client withheld. -/
inductive ProviderResult where
  | success
  | inputRefused
  | transient
  | configuration
  | withheld
  deriving DecidableEq

/-- Actions following a provider result at the drain, for the claims its call was for. -/
inductive DrainAction where
  | publish
  | isolate
  | defer
  | release
  deriving DecidableEq

/-- Publish vectors, send the texts of a refused request one by one, defer what the provider failed, and release what it never saw or cannot serve. -/
def drainAction : ProviderResult → DrainAction
  | .success => .publish
  | .inputRefused => .isolate
  | .transient => .defer
  | .configuration | .withheld => .release

/-- Validation result from a managed client response. -/
inductive VectorValidation where
  | accepted | widthFault | invalidComponent
  deriving DecidableEq

/-- A wrong width pauses the managed binding, and nonfinite components at the expected width are retryable. -/
def validateVector : (widthMatches : Bool) → (finite : Bool) → VectorValidation
  | false, false | false, true => .widthFault
  | true, false => .invalidComponent
  | true, true => .accepted

/-- Outcomes of fenced release after an aborted drain. -/
inductive ClaimRelease where
  | settled
  | alreadyFencedOut
  | storageFailure
  deriving DecidableEq

/-- How outstanding claims cease to belong to a returned drain. -/
inductive ClaimRecovery where
  | settled
  | leaseExpiry
  deriving DecidableEq

/-- An aborted drain attempts fenced release and falls back to lease expiry if release fails. -/
def claimRecovery : ClaimRelease → ClaimRecovery
  | .settled | .alreadyFencedOut => .settled
  | .storageFailure => .leaseExpiry

/-- Stored states of a durable job. -/
inductive JobState where
  | pending
  | processing
  | failed
  | failedPermanent
  deriving DecidableEq

/-- The routing or lock state of a candidate in the claim queue. -/
inductive ClaimAvailability where
  | available | locked | ownerExcluded | spaceBlocked
  deriving DecidableEq

/-- Claim only pending rows whose locks and owner-space bindings permit work. -/
def claimEligible : JobState → ClaimAvailability → Bool
  | .pending, .available => true
  | .pending, .locked | .pending, .ownerExcluded | .pending, .spaceBlocked
  | .processing, .available | .processing, .locked | .processing, .ownerExcluded | .processing, .spaceBlocked
  | .failed, .available | .failed, .locked | .failed, .ownerExcluded | .failed, .spaceBlocked
  | .failedPermanent, .available | .failedPermanent, .locked
  | .failedPermanent, .ownerExcluded | .failedPermanent, .spaceBlocked => false

/-- The two status groups in an owner's backlog read. -/
inductive BacklogGroup where
  | queued
  | failed
  deriving DecidableEq

/-- The backlog groups pending and processing, and both kinds of failure. -/
def backlogGroup : JobState → BacklogGroup
  | .pending | .processing => .queued
  | .failed | .failedPermanent => .failed

/-- Only processing diagnostics expose claim age. -/
def diagnosticClaimAge : JobState → Bool
  | .processing => true
  | .pending | .failed | .failedPermanent => false

/-- Events on a token-fenced processing claim; the newest memory's pending jobs are claimed first, and a deferral queues the job behind all others that wait. -/
inductive ClaimEvent where
  | renew | finish | retryableFailure | permanentFailure | release | defer | expire
  deriving DecidableEq

/-- When its fence matches, a claim can renew, disappear, fail or return to pending. -/
def settleClaim : ClaimEvent → Option JobState
  | .renew => some .processing
  | .finish => none
  | .retryableFailure => some .failed
  | .permanentFailure => some .failedPermanent
  | .release | .defer | .expire => some .pending

/-- Changing a job's Owner ends its claim in the same transaction, clearing its token and claim time without changing its queue position or error. -/
def transferJob : JobState → JobState
  | .pending | .processing => .pending
  | .failed => .failed
  | .failedPermanent => .failedPermanent

/-- Whether a reconcile target already has a job. -/
inductive ReconcileJob where
  | absent | pending | processing | failed | failedPermanent
  deriving DecidableEq

/-- Missing coverage can open a job or reopen a retryable failure. -/
def reconcileJob : ReconcileJob → Bool
  | .absent | .failed => true
  | .pending | .processing | .failedPermanent => false

/-- Metadata examined by the missing-embedding read and reconcile before text resolution. -/
inductive CandidateMetadata where
  | liveHead | allowedSchema | requestedSpace
  deriving DecidableEq

/-- Metadata used to select candidate heads. A Goal version is a candidate as a Memory version is: the current version of each series. -/
def candidateMetadata : List CandidateMetadata := [.liveHead, .allowedSchema, .requestedSpace]

/-- The durable write steps for a completed embedding version. -/
inductive ChunkWrite where
  | settleFencedClaim
  | lockHead
  | appendOrderedChunks
  | advanceHead
  | deleteEarlierVersions
  deriving DecidableEq

/-- Publish ordered chunks, advance the head and delete the vectors it moved past in the same transaction as fenced completion. -/
def publishChunks : List ChunkWrite := [.settleFencedClaim, .lockHead, .appendOrderedChunks, .advanceHead, .deleteEarlierVersions]

/-- The order of host-index publication for an embedding key. -/
inductive HostWrite where
  | writeIntent
  | pushVersion
  | commitHead
  deriving DecidableEq

/-- Durable delete intent with a monotonic generation commits before pushing to the host index, and the head commits only if that intent still owns the key. -/
def hostPublication : List HostWrite := [.writeIntent, .pushVersion, .commitHead]

/-- Keys in one host-index call, so a call's body stays small however many heads one transaction changed. -/
def hostIndexKeysPerCall : Nat := 500
/-- Seconds a publish intent or a debt drain claim holds its lease before a drain may reclaim it. -/
def debtLeaseSeconds : Nat := 60
/-- Seconds between lease renewals of a live publication or debt drain. -/
def debtLeaseRenewSeconds : Nat := 20
/-- Smallest keyset page one debt drain or unsent-intent reconcile scans. -/
def debtScanMinPage : Nat := 64
/-- Suspect keys one host-index sweep repairs per transaction. -/
def sweepRepairsPerTransaction : Nat := 50

/-- What the index reported about one entry of a failed put batch. -/
inductive PutDelivery where
  /-- The index may have written the entry. -/
  | uncertain
  /-- The index proved it never dispatched the entry. -/
  | unsent
  deriving DecidableEq

/-- What failure cleanup finds on the entry's intent row. -/
inductive IntentRow where
  /-- The row still carries this publication's generation, and cleanup locked it without waiting. -/
  | unlocked
  /-- Another transaction holds the row, or a newer publication took it over. -/
  | heldOrSuperseded
  /-- No row carries this publication's generation or a newer one: a purge or a drain settled the key. -/
  | invalidated
  deriving DecidableEq

/-- The cleanup step for one entry of a failed put batch. -/
inductive FailedPutStep where
  /-- Owe a delete now, so the drain removes a partial write without waiting for the lease. -/
  | oweDelete
  /-- Give the key back the debt it carried before this publication staged its intent. -/
  | restorePrior
  /-- Leave the intent to its holder; it stays owed as a delete once its lease lapses. -/
  | leaveToLease
  /-- Record the unsent intent durably for the drain or the next publication to restore. -/
  | recordUnsent
  /-- Keep the debt that settled the key, and record nothing. -/
  | keepSettled
  deriving DecidableEq

/-- An uncertain entry owes a delete and an unsent one restores its prior debt; a held row is left to its lease or recorded as unsent; an invalidated intent keeps the debt that settled it. -/
def failedPutStep : PutDelivery → IntentRow → FailedPutStep
  | .uncertain, .unlocked => .oweDelete
  | .uncertain, .heldOrSuperseded => .leaveToLease
  | .uncertain, .invalidated => .keepSettled
  | .unsent, .unlocked => .restorePrior
  | .unsent, .heldOrSuperseded => .recordUnsent
  | .unsent, .invalidated => .keepSettled

/-- A failed put never restores or records an intent a purge or a drain already settled. -/
theorem an_invalidated_intent_keeps_its_settled_debt (delivery : PutDelivery) :
    failedPutStep delivery .invalidated = .keepSettled := by
  cases delivery <;> rfl

/-- The settled debt a host-index key can owe. -/
inductive IndexDebt where
  | delete | owner | head
  deriving DecidableEq

/-- The debt an unsent key carried before its publication staged an intent, after its unsent predecessors are walked. -/
inductive UnsentPrior where
  | absent
  /-- An earlier publication's intent whose outcome no unsent record resolves. -/
  | live
  | settled (debt : IndexDebt)
  deriving DecidableEq

/-- What restoring an unsent key's prior debt leaves on the key. -/
inductive UnsentRestore where
  /-- No debt: the key is as it was before the publication. -/
  | drop
  | owe (debt : IndexDebt)
  /-- The live predecessor's intent returns with a fresh lease. -/
  | restoreLive
  deriving DecidableEq

/-- A pending delete is never weakened, an owner move outranks a head flip, and either one turns a dropped intent into debt. -/
def unsentRestore : (ownerMoved : Bool) → (headFlipped : Bool) → UnsentPrior → UnsentRestore
  | true, true, .absent | true, false, .absent
  | true, true, .settled .owner | true, false, .settled .owner
  | false, true, .settled .owner | false, false, .settled .owner
  | true, true, .settled .head | true, false, .settled .head => .owe .owner
  | false, true, .absent | false, true, .settled .head | false, false, .settled .head => .owe .head
  | false, false, .absent => .drop
  | true, true, .live | true, false, .live | false, true, .live | false, false, .live => .restoreLive
  | true, true, .settled .delete | true, false, .settled .delete
  | false, true, .settled .delete | false, false, .settled .delete => .owe .delete

/-- An owner move during a failed put is never restored as no debt or as a head update. -/
theorem an_owner_move_survives_an_unsent_restore (headFlipped : Bool) (prior : UnsentPrior) :
    unsentRestore true headFlipped prior ≠ .drop ∧
      unsentRestore true headFlipped prior ≠ .owe .head := by
  cases headFlipped <;> cases prior <;> (try rename_i debt; cases debt) <;> decide

/-- Stages of repairing a host-index key during reconciliation. -/
inductive IndexRepair where
  | comparePages | lockKey | compareCurrentHead | repair
  deriving DecidableEq

/-- A page difference authorizes repair only after the key lock and a fresh head comparison. -/
def indexRepair : List IndexRepair := [.comparePages, .lockKey, .compareCurrentHead, .repair]

/-- The presence of a stored space on the current owner route. -/
inductive SpaceRole where
  | current | next | unrouted
  deriving DecidableEq

/-- Purge removes only unrouted residue and leaves processing jobs to settle. -/
def purgeJob : SpaceRole → JobState → Bool
  | .unrouted, .pending | .unrouted, .failed | .unrouted, .failedPermanent => true
  | .unrouted, .processing
  | .current, .pending | .current, .processing | .current, .failed | .current, .failedPermanent
  | .next, .pending | .next, .processing | .next, .failed | .next, .failedPermanent => false

/-- What a model-move call (fence, reconcile, coverage, purge) at a named route revision does. -/
inductive AtRevision where
  | acts
  /-- Nothing is written: the route moved past the named revision. -/
  | routeMoved
  /-- Refused: the router answered below the named revision, a lagging replica. -/
  | stale
  deriving DecidableEq

/-- The revision the router answers, against the one a call names. -/
inductive Answered where
  | below | at | above
  deriving DecidableEq

/-- Each transaction of a call commits only while the router answers its revision and the durable minimum, read under the route revision lock in that transaction, is not above it; a fence records no minimum above the revision it was asked for. -/
def exactRevision : (answered : Answered) → (minimumAbove : Bool) → AtRevision
  | .below, true | .below, false => .stale
  | .above, true | .above, false | .at, true => .routeMoved
  | .at, false => .acts

/-- A call acts at no revision but its own. -/
theorem acts_only_at_its_revision (answered : Answered) (minimumAbove : Bool) :
    exactRevision answered minimumAbove = .acts → answered = .at ∧ minimumAbove = false := by
  cases answered <;> cases minimumAbove <;> decide

/-- A host publishes each newer route revision by raising the Owner's durable minimum to it under the route revision lock, in the transaction that writes it, and a purge or reconcile reads that minimum under the same lock in its one transaction: a publication that came first is above the call's revision, so the call writes nothing, and one that comes second waits until the call's transaction ended. -/
theorem nothing_written_after_a_publication :
    exactRevision .at true = .routeMoved := by
  decide

/-- The route a write is read through, against the Owner's durable minimum revision. -/
inductive WriteRoute where
  /-- No space and no revision, such as a router's answer while its provider is off. -/
  | namesNothing
  | meetsMinimum
  | lagsMinimum
  deriving DecidableEq

/-- What a write stores. -/
inductive RoutedWrite where
  | storedWithJobs
  /-- The memory or Goal is stored and searchable by words; the catch-up embeds its current version once a route names a space. -/
  | storedWithoutJobs
  | refused
  deriving DecidableEq

/-- An ingest through a route that names nothing never refuses the memory or the Goal. -/
def storedWithoutRoute : WriteRoute → RoutedWrite
  | .namesNothing => .storedWithoutJobs
  | .meetsMinimum => .storedWithJobs
  | .lagsMinimum => .refused

/-- What an Owner's route and reconcile leave the drain's catch-up of it. -/
inductive CatchUpPass where
  /-- The route names no space: the host's catch-up queues the current version once a route names one again. -/
  | namesNothing
  /-- The reconcile queued every memory and Goal the route's spaces lack. -/
  | queuedAll
  /-- The reconcile reached its limit with more left. -/
  | moreLeft
  /-- The route moved under the reconcile, which wrote nothing, or names no space below the durable minimum, a lagging answer. -/
  | routeMoved
  deriving DecidableEq

/-- Whether an Owner still owes a catch-up after a drain's pass. A write whose route names no space records a catch-up in its own transaction when its engine has a router, which no host without one ever drains; the drain clears the records it read only once nothing is left for them, and a record written after its read stays. -/
def catchUpOwed : CatchUpPass → (recordedSince : Bool) → Bool
  | .namesNothing, false | .queuedAll, false => false
  | .namesNothing, true | .queuedAll, true
  | .moreLeft, false | .moreLeft, true | .routeMoved, false | .routeMoved, true => true

/-- A write recorded after the drain's read keeps the Owner owed. -/
theorem a_write_recorded_since_keeps_the_catch_up (pass : CatchUpPass) :
    catchUpOwed pass true = true := by
  cases pass <;> decide

/-- Transfer drops non-destination coverage before queueing for the destination live head. -/
inductive TransferStep where
  | dropOutsideDestination
  | queueDestinationHead
  deriving DecidableEq

/-- The in-transaction steps that move embedding coverage with a series. -/
def transferCoverage : List TransferStep := [.dropOutsideDestination, .queueDestinationHead]

/-- The two methods compared by the owner-and-space stratified recall canary. -/
inductive RecallLeg where
  | exact
  | approximate
  deriving DecidableEq

/-- Compare exact and approximate chunk neighbors. -/
def recallComparison : List RecallLeg := [.exact, .approximate]

/-- Startup passes that precede the idle/poll cycle. -/
inductive WorkerPass where
  | reconcile
  | gatedDrain
  deriving DecidableEq

/-- Startup reconciles before the first gated claim. A transaction PostgreSQL has not confirmed settled leaves its backend, named by `pg_backend_pid()` and `backend_start`, possibly holding locks; the worker ends that backend with `pg_terminate_backend` and probes `pg_stat_activity`, with backoff, until no row names it. Only that absence settles it: not a later pass, a stop, a failed probe or a pass over other Owners. Neither the drain nor quiescence proceeds before then, and a pass whose work did not settle runs again, with backoff. Each pass resumes each Owner's sweep where the process's earlier passes settled every candidate, and a sweep that reaches the end starts again at the first memory or Goal, which share one key order; a restart starts there too. -/
def workerStart : List WorkerPass := [.reconcile, .gatedDrain]

/-- The provider responses that distinguish input and configuration failures. -/
inductive FailureStatus where
  | http400 | http401 | http403 | http404 | http413 | http422 | other
  deriving DecidableEq

/-- How a call reads a refusing status: as a provider result, or by one sentinel probe. -/
inductive StatusReading where
  | result (result : ProviderResult)
  | probe
  deriving DecidableEq

/-- Classify the HTTP status independently of its body; an indexing call reads its HTTP 400 by a probe. -/
def providerFailure : ProviderCall → FailureStatus → StatusReading
  | .indexing, .http400 => .probe
  | .query, .http400 | .indexing, .other | .query, .other => .result .transient
  | .indexing, .http401 | .indexing, .http403 | .indexing, .http404
  | .query, .http401 | .query, .http403 | .query, .http404 => .result .configuration
  | .indexing, .http413 | .indexing, .http422
  | .query, .http413 | .query, .http422 => .result .inputRefused

/-- What a one-character sentinel input answered after an indexing call drew HTTP 400. -/
inductive ProbeAnswer where
  | vector | http400 | http401 | http403 | http404 | other
  deriving DecidableEq

/-- A sentinel that embeds proves an input refusal, a refused sentinel a configuration fault; anything else is transient. -/
def badRequestProbe : ProbeAnswer → ProviderResult
  | .vector => .inputRefused
  | .http400 | .http401 | .http403 | .http404 => .configuration
  | .other => .transient

end Proxiima.Embeddings
