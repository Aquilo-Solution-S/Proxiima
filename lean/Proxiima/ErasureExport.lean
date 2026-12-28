import Proxiima.Edges

/-! # Erasure and export -/

namespace Proxiima.ErasureExport

/-- The shortest configurable retention in days. -/
def minKeepDays : Nat := 1

/-- The longest configurable retention in days. -/
def maxKeepDays : Nat := 36500

/-- The series ceiling for an explicit erase or the seed window of an erase page. -/
def maxEraseSeries : Nat := 256

/-- The maximum versions erased in one call. -/
def maxEraseVersions : Nat := 1024

/-- The default export and bulk erase fence wait in seconds. -/
def fenceWaitSeconds : Nat := 5

/-- The route that receives forwarded retention erase requests. -/
def retentionErasePath : String := "/retention/erase"

/-- The signed claim inspected by the receiving retention host. -/
def vouchClaim : String := "vouch"

/-- The vouch value accepted for a verified forwarded retention caller. -/
def retentionVouch : String := "retention"

/-- The route that receives a forwarded erase of a removed person. -/
def ownerErasePath : String := "/owner/erase"

/-- The vouch value accepted for a verified forwarded removal of a person. -/
def ownerRemovalVouch : String := "owner-removal"

/-- The signed claim that names the host's drop event of a removed person. -/
def dropClaim : String := "drop"

/-- The longest drop event in characters. -/
def dropEventMaxChars : Nat := 128

/-- The vouch value accepted for a verified forwarded erase of a person's content that keeps the person. -/
def ownerContentVouch : String := "owner-content"

/-- The route that receives a forwarded erase of a person's content that keeps the person. -/
def ownerContentErasePath : String := "/owner/content-erase"

/-- The route that reads the logical counts of a person's own content and issues the opaque decision token carrying the store's move count. -/
def ownerContentPath : String := "/owner/content"

/-- The evidence that a target owner may be erased. -/
inductive OwnerEraseEvidence where
  | personal (dropVerified : Bool)
  | groupForPersonalTarget
  | other (hasMembers : Bool)
  deriving DecidableEq

/-- The preconditions storage distinguishes while holding the membership fence. -/
inductive OwnerEraseAdmission where
  | allow
  | missingDropProof
  | notAPerson
  | stillLive
  deriving DecidableEq

/-- A registered personal owner needs verified drop proof, a personal target never erases a registered group, and any other owner must have no members. -/
def admitOwnerErase : OwnerEraseEvidence → OwnerEraseAdmission
  | .personal true | .other false => .allow
  | .personal false => .missingDropProof
  | .groupForPersonalTarget => .notAPerson
  | .other true => .stillLive

/-- What a whole personal owner erase leaves of the person: the removed mark, under the exclusive owner fence. Every other acquisition of the owner fence, shared or exclusive, refuses a marked owner, and so does registering a marked id as an owner of any kind; the erase's own acquisitions alone do not, whole or of one source, so an erase on a removed person answers its admission. -/
inductive RemovedOwnerStep where
  | holdExclusiveFence
  | eraseOwnedRows
  | markRemoved
  deriving DecidableEq

/-- The erase marks the owner removed in the transaction that erased its rows. -/
def removedOwnerOrder : List RemovedOwnerStep :=
  [.holdExclusiveFence, .eraseOwnedRows, .markRemoved]

/-- Outcomes of the shared owner-inverse authority route. A System context is `sealed` when this engine's runtime witness sealed it itself; outside core the witness is the only way to a System context, a context sealer's context is not `sealed` here (`Proxiima.Authentication.systemHoldGrants`), and core's own unsealed one only names provenance to hooks. -/
inductive AuthorityRoute where
  | delegated
  | system (sealed : Bool)
  | host (provider : Bool)
  deriving DecidableEq

/-- The action to take before storage admission. -/
inductive AuthorityAction where
  | refuse
  | grant
  | askHost
  deriving DecidableEq

/-- A System context this engine's witness sealed grants directly, the host route consults its provider when present, and delegated, unsealed System or unconfigured requests are refused. -/
def inverseAuthority : AuthorityRoute → AuthorityAction
  | .delegated | .system false | .host false => .refuse
  | .system true => .grant
  | .host true => .askHost

/-- Owner export, import and erase are granted outright only to a System context this engine's witness sealed. -/
theorem only_the_witness_grants_an_owner_inverse (route : AuthorityRoute) :
    inverseAuthority route = .grant → route = .system true := by
  cases route with
  | delegated => simp [inverseAuthority]
  | system sealed => cases sealed <;> simp [inverseAuthority]
  | host provider => cases provider <;> simp [inverseAuthority]

/-- The route of the context core shows an owner resolver or an authorization hook, which may keep a clone of it: the caller's own, with a System context's seal removed. -/
def shownRoute : AuthorityRoute → AuthorityRoute
  | .delegated => .delegated
  | .system true | .system false => .system false
  | .host true => .host true
  | .host false => .host false

/-- A context shown to a resolver or a hook grants no owner export, import or erase, no group-admin bootstrap and no operator maintenance. -/
theorem a_shown_context_grants_no_owner_inverse (route : AuthorityRoute) :
    inverseAuthority (shownRoute route) ≠ .grant := by
  cases route with
  | delegated => simp [shownRoute, inverseAuthority]
  | system sealed => cases sealed <;> simp [shownRoute, inverseAuthority]
  | host provider => cases provider <;> simp [shownRoute, inverseAuthority]

/-- How owner erase outcomes reach the host. -/
inductive OperationReceipt where
  | completed
  | notFound
  | unauthorized
  | refused
  deriving DecidableEq

/-- The outcomes carrying the operation ID minted for the attempt. -/
def eraseReceiptOutcomes : List OperationReceipt :=
  [.completed, .notFound, .unauthorized, .refused]

/-- Which authority rows are selected by an erase. -/
inductive AuthorityRows where
  | exactOwner
  | erasedSubject
  deriving DecidableEq

/-- The scope of a bulk inverse. `content` is every memory and goal of one person's own space and the files those memories cite, without the person (`PersonalErase.content`). -/
inductive BulkScope where
  | owner
  | source
  | content
  deriving DecidableEq

/-- The fields used to scope explicitly attributable bulk rows. -/
inductive SelectionKey where
  | owner
  | source
  deriving DecidableEq

/-- A source narrows the owner selection to rows attributable to it. -/
def bulkSelectionKey : BulkScope → List SelectionKey
  | .owner | .content => [.owner]
  | .source => [.owner, .source]

/-- Source and content erase leave owner-level grants in place and owner erase removes exact owner and subject grants. -/
def grantSelection : BulkScope → List AuthorityRows
  | .owner => [.exactOwner, .erasedSubject]
  | .source | .content => []

/-- Whether a blob belongs to the erase scope. Source and content erase select the blobs their erased memories cite, and keep one a surviving admission still cites. -/
def eraseBlob : BulkScope → (selected retainedCitation : Bool) → Bool
  | .owner, true, true | .owner, true, false => true
  | .source, true, false | .content, true, false => true
  | .owner, false, true | .owner, false, false
  | .source, true, true | .source, false, true | .source, false, false
  | .content, true, true | .content, false, true | .content, false, false => false

/-- Stages that turn an authorized physical erase into a completed receipt. -/
inductive CompletionStep where
  | settleHostIndex
  | commitDatabaseAndColdDebt
  | attemptColdPurge
  | reportOutstandingDebt
  deriving DecidableEq

/-- The order of index settlement, database commit, cold purge attempt and debt reporting. -/
def completionOrder : List CompletionStep :=
  [.settleHostIndex, .commitDatabaseAndColdDebt, .attemptColdPurge, .reportOutstandingDebt]

/-- The access route of an own-series erase. -/
inductive SeriesAuthority where
  | ownerAdmin
  | system
  | hostState
  | goalWork
  deriving DecidableEq

/-- Owner administrators and system authority can issue scoped erasure. -/
def seriesAuthority : SeriesAuthority → Bool
  | .ownerAdmin | .system => true
  | .hostState | .goalWork => false

/-- Whose Memory schemas a series erase names. -/
inductive SeriesSchema where
  /-- A schema the named spiice, other than core, declares. -/
  | spiice
  /-- The core schema of recorded conversation turns. -/
  | conversationTurn
  /-- Any other core schema. -/
  | otherCore
  deriving DecidableEq

/-- Which schemas an access route may erase series of. Of core's schemas only the conversation turns, and only the host's system authority: the host keeps how long a person stores what was said and what they asked to delete, and no erase call of a person, an agent or a role in the space stands in for the host's. A retention row, which an owner administrator writes with `core_set_retention`, states the wish: it erases nothing until the host carries it out, and none is set for a core schema no route erases. -/
def admitSeriesSchema : SeriesAuthority → SeriesSchema → Bool
  | .ownerAdmin, .spiice | .system, .spiice | .system, .conversationTurn => true
  | .ownerAdmin, .conversationTurn | .ownerAdmin, .otherCore | .system, .otherCore
  | .hostState, .spiice | .hostState, .conversationTurn | .hostState, .otherCore
  | .goalWork, .spiice | .goalWork, .conversationTurn | .goalWork, .otherCore => false

/-- A series erase reaches a core schema exactly when the host's system authority names the conversation turns. -/
theorem only_the_host_erases_a_core_series_and_only_a_turn (route : SeriesAuthority)
    (schema : SeriesSchema) (core : schema ≠ .spiice) :
    admitSeriesSchema route schema = true ↔ route = .system ∧ schema = .conversationTurn := by
  cases route <;> cases schema <;> simp_all [admitSeriesSchema]

/-- Opening core's turns to the host changes no route's reach over a spiice's own schemas. -/
theorem a_spiice_series_follows_the_erase_authority (route : SeriesAuthority) :
    admitSeriesSchema route .spiice = seriesAuthority route := by
  cases route <;> rfl

/-- How a series erase says which conversation turns it means. -/
inductive TurnSelection where
  /-- The ids of single turns. -/
  | ids
  /-- The turns of one conversation. -/
  | oneConversation
  /-- The turns said before a cutoff, beside a list of the conversations to keep. -/
  | ageKeepingConversations
  /-- The turns before a cutoff, as any schema's series are aged, with no word on what to keep. -/
  | age
  /-- The turns that share a value other than their conversation. -/
  | otherValue
  deriving DecidableEq

/-- Which selections of conversation turns an access route may erase. A sweep that ages every schema with a retention row alike reaches no turn: a host may record conversations of its own as turns, so it names the turns, their conversation, or what it keeps. -/
def admitTurnErase : SeriesAuthority → TurnSelection → Bool
  | .system, .ids | .system, .oneConversation | .system, .ageKeepingConversations => true
  | .system, .age | .system, .otherValue | .ownerAdmin, .ids
  | .ownerAdmin, .oneConversation | .ownerAdmin, .ageKeepingConversations | .ownerAdmin, .age
  | .ownerAdmin, .otherValue | .hostState, .ids | .hostState, .oneConversation
  | .hostState, .ageKeepingConversations | .hostState, .age | .hostState, .otherValue
  | .goalWork, .ids | .goalWork, .oneConversation | .goalWork, .ageKeepingConversations
  | .goalWork, .age | .goalWork, .otherValue => false

/-- An erase by age that does not say which conversations stay takes no turn, whoever asks. -/
theorem no_turn_is_erased_by_age_alone (route : SeriesAuthority) :
    admitTurnErase route .age = false := by
  cases route <;> rfl

/-- Turns are erased exactly when the host names them, their conversation, or the conversations it keeps. -/
theorem the_host_says_which_turns_it_erases (route : SeriesAuthority) (selection : TurnSelection) :
    admitTurnErase route selection = true ↔ route = .system ∧
      (selection = .ids ∨ selection = .oneConversation ∨ selection = .ageKeepingConversations) := by
  cases route <;> cases selection <;> simp [admitTurnErase]

/-- What the person wants to become of the words another space was given, when they delete the conversation the words were said in. -/
inductive GivenWords where
  /-- The space keeps what it was given. -/
  | leave
  /-- The words were taken back first, and the erase refuses while any remain (`Proxiima.Decisions.erasePage`). -/
  | takeBack
  deriving DecidableEq

/-- Why the host erases conversation turns. The host says it with every erase of turns, and nothing is guessed from the selection: a retention row and a person can name the same turns. -/
inductive EraseCause where
  /-- The time the person set for the turns ran out. -/
  | aged
  /-- The person deleted what was said. -/
  | personDeleted (words : GivenWords)
  deriving DecidableEq

/-- The required parts of scoped erase admission. -/
inductive SeriesScopeCheck where
  | oneOwner
  | schemaOpenToRoute
  | ownMemorySchemas
  | invokingActionIsDeclaredDestructive
  | noUnerasableReferences
  deriving DecidableEq

/-- The scoped inverse checks the owner's footprint, the schemas open to its route (`admitSeriesSchema`), and the invoking spiice and action. -/
def seriesScope : List SeriesScopeCheck :=
  [.oneOwner, .schemaOpenToRoute, .ownMemorySchemas, .invokingActionIsDeclaredDestructive,
   .noUnerasableReferences]

/-- How a scoped inverse handles its exclusive transaction. -/
inductive SeriesTransaction where
  | refuse
  | runAndKeepForCommit
  | runAndRollback
  deriving DecidableEq

/-- Scoped erase requires an unused unit, then runs the same inverse for either mode. -/
def seriesTransaction : (unused dryRun : Bool) → SeriesTransaction
  | false, false | false, true => .refuse
  | true, false => .runAndKeepForCommit
  | true, true => .runAndRollback

/-- The version or versions examined by a selector. -/
inductive SelectionVersions where
  | explicit
  | newestIncludingForgotten
  | oldestMatchingSidecar
  | newestWithDeclaredClock
  deriving DecidableEq

/-- The supported scoped erase selectors. -/
inductive Selector where
  | ids
  | admittedBefore
  | occurredBefore
  | sidecarEquals
  | declaredBefore
  | conversationTurnsBefore
  deriving DecidableEq

/-- The seed versions considered by each selector before expansion. -/
def seedVersions : Selector → SelectionVersions
  | .ids => .explicit
  | .admittedBefore | .occurredBefore | .conversationTurnsBefore => .newestIncludingForgotten
  | .sidecarEquals => .oldestMatchingSidecar
  | .declaredBefore => .newestWithDeclaredClock

/-- The selected series age clock. -/
inductive AgeClock where
  | admission
  | occurrenceOrAdmission
  | declared
  deriving DecidableEq

/-- The age selections and their effective clocks. -/
inductive AgeSelector where
  | admittedBefore
  | occurredBefore
  | declaredBefore
  | conversationTurnsBefore
  deriving DecidableEq

/-- The effective clock for each time-based selector. -/
def ageClock : AgeSelector → AgeClock
  | .admittedBefore => .admission
  | .occurredBefore | .conversationTurnsBefore => .occurrenceOrAdmission
  | .declaredBefore => .declared

/-- The steps that close and erase a scoped relational footprint. -/
inductive ClosureStep where
  | expandWholeSeries
  | includeKeyedRestrictReferrers
  | orderDependantsBeforeTargets
  | lockAndRecheck
  | deleteInternalReferenceRows
  | deleteVersions
  deriving DecidableEq

/-- Whole series and keyed restricting referrers form the closure checked before delete. -/
def closureOrder : List ClosureStep :=
  [.expandWholeSeries, .includeKeyedRestrictReferrers, .orderDependantsBeforeTargets,
   .lockAndRecheck, .deleteInternalReferenceRows, .deleteVersions]

/-- The indivisible units of a scoped erase page. -/
inductive PageUnit where
  | series
  | mutuallyReferringSeries
  deriving DecidableEq

/-- A page may split its ordered closure only between these units. -/
def pageUnits : List PageUnit := [.series, .mutuallyReferringSeries]

/-- The actions taken when a seed cannot be included in a page. -/
inductive BlockedSeedAction where
  | refuse
  | returnEarlierPage
  deriving DecidableEq

/-- Explicit selections refuse as a whole, and paged selections stop before a blocked seed if earlier work fits. -/
def blockedSeed : (paged hasEarlierWork : Bool) → BlockedSeedAction
  | true, true => .returnEarlierPage
  | true, false | false, true | false, false => .refuse

/-- The surviving Memory pin fields counted in a scoped erase receipt. -/
def countedInboundFields : List Proxiima.Edges.PinField := [.origins, .refs]

/-- Acquisition order for a Memory erase selection, using sorted distinct identities at each stage. -/
inductive SelectionLock where
  | seriesHandle
  | versionLifecycle
  | admissionRow
  deriving DecidableEq

/-- Handle and lifecycle locks precede row locks on the complete footprint. They follow the erase's fences (`Proxiima.SchemaEvolution.eraseFenceOrder`): an admission holds its Owner's shared fence while it waits on a series handle, so an erase that held a handle while it waited for the Owner's exclusive fence would close a cycle with it. -/
def selectionLockOrder : List SelectionLock := [.seriesHandle, .versionLifecycle, .admissionRow]

/-- Liveness checks before a cited object becomes cold debt. -/
inductive BlobLivenessCheck where
  | noSurvivingAdmission
  | noSurvivingUploadAlias
  deriving DecidableEq

/-- Blob deletion checks remaining citations and object deletion separately checks remaining aliases. -/
def blobLiveness : List BlobLivenessCheck := [.noSurvivingAdmission, .noSurvivingUploadAlias]

/-- The operations on the owner-and-schema retention row. -/
inductive RetentionOperation where
  | set
  | clear
  | list
  | inventory
  deriving DecidableEq

/-- The witness used by each retention operation. -/
inductive RetentionAuthority where
  | ownerEraseAdmin
  | readableOwners
  | system
  deriving DecidableEq

/-- Retention edits take erase administration, listing takes scoped read authority, and inventory takes system authority. -/
def retentionAuthority : RetentionOperation → RetentionAuthority
  | .set | .clear => .ownerEraseAdmin
  | .list => .readableOwners
  | .inventory => .system

/-- The identity of one retention policy row. -/
inductive RetentionKeyPart where
  | owner
  | schema
  deriving DecidableEq

/-- The retention row key in inventory sort order. -/
def retentionKey : List RetentionKeyPart := [.owner, .schema]

/-- A remote retention request must establish forwarded authority, a retention vouch and owner binding. -/
inductive RemoteAdmission where
  | forwardedOwner
  | signedRetentionVouch
  | sameRequestOwner
  | cutoffNotFuture
  deriving DecidableEq

/-- The remote retention checks performed before the series selection. -/
def remoteAdmission : List RemoteAdmission :=
  [.forwardedOwner, .signedRetentionVouch, .sameRequestOwner, .cutoffNotFuture]

/-- A remote erase of a removed person must establish a verified forwarded owner, the removal vouch, the signed drop event and owner binding. The owner need not be registered: a store that never held the person still marks them removed. -/
inductive RemovalAdmission where
  | forwardedOwner
  | signedRemovalVouch
  | signedDropEvent
  | sameRequestOwner
  | personalOwner
  deriving DecidableEq

/-- The remote removal checks performed before the erase reads any owned row. -/
def removalAdmission : List RemovalAdmission :=
  [.forwardedOwner, .signedRemovalVouch, .signedDropEvent, .sameRequestOwner, .personalOwner]

/-- The loop order for a remotely requested retention erase. -/
inductive RetentionPageStep where
  | eraseEligibleSeries
  | commitPage
  | sumReceipt
  | repeatWhileMore
  deriving DecidableEq

/-- Remote retention commits each page before adding its receipt to the answer. -/
def retentionPageOrder : List RetentionPageStep :=
  [.eraseEligibleSeries, .commitPage, .sumReceipt, .repeatWhileMore]

/-- The two operations sharing the export and erase table fence. -/
inductive FenceUse where
  | export
  | erase
  deriving DecidableEq

/-- The combinations admitted to run concurrently by the fence. -/
def compatibleFence : FenceUse → FenceUse → Bool
  | .export, .export | .erase, .erase => true
  | .export, .erase | .erase, .export => false

/-- The steps that establish an export snapshot. -/
inductive ExportSnapshotStep where
  | takeSharedEraseFence
  | readRepeatableReadOnlySnapshot
  deriving DecidableEq

/-- Export waits for the shared erase fence before taking its repeatable read snapshot. -/
def exportSnapshotOrder : List ExportSnapshotStep :=
  [.takeSharedEraseFence, .readRepeatableReadOnlySnapshot]

/-- The order used for a generated export surface. -/
inductive ExportOrderPart where
  | declaredKey
  | remainingPrimaryKey
  deriving DecidableEq

/-- The declared key followed by the remaining primary key columns produces a total export order. -/
def exportRowOrder : List ExportOrderPart := [.declaredKey, .remainingPrimaryKey]

/-- Publication copies reached by a bulk erase. -/
inductive PublicationCopySelector where
  | selectedPhysicalFacts
  | originalOwnerAndSource
  deriving DecidableEq

/-- Both physical identity and original attribution select delivery copies, including copies that followed a transfer. -/
def publicationCopySelectors : List PublicationCopySelector :=
  [.selectedPhysicalFacts, .originalOwnerAndSource]

/-- The copy selectors of each scope. A content erase keeps the person, so the copies of the person's Facts that other owners hold keep their original attribution; it revokes the copies of the Facts it erases. -/
def scopeCopySelectors : BulkScope → List PublicationCopySelector
  | .owner | .source => publicationCopySelectors
  | .content => [.selectedPhysicalFacts]

/-- A remote erase of a person's content must establish a verified forwarded owner and the content vouch, and storage must find a person, not a group. The owner need not be registered: a store that holds nothing of the person erases nothing. -/
inductive ContentAdmission where
  | forwardedOwner
  | signedContentVouch
  | personalOwner
  deriving DecidableEq

/-- The remote content erase checks performed before the erase reads any owned row. -/
def contentAdmission : List ContentAdmission :=
  [.forwardedOwner, .signedContentVouch, .personalOwner]

/-- What a store holds of one person, by class. -/
inductive PersonRow where
  /-- A memory or goal version in the person's own space, of every kind and schema, core schemas included. -/
  | ownSpaceMemory
  /-- A file an own-space memory cites: its rows, its stored object, and the embeddings and search entries derived from the memories. -/
  | citedFile
  /-- The original of a sentence the person said, also where a group holds the decision that rests on it. -/
  | sentenceOriginal
  /-- An upload of the person no own-space memory cites, such as one staged and not yet cited. -/
  | uncitedUpload
  /-- A memory the person wrote into another owner's space. -/
  | otherSpaceMemory
  /-- The person's owner row, which no erase deletes. -/
  | registration
  /-- The person's group memberships. -/
  | membership
  /-- Grants the person holds or issued: delegations and access to other owners' goals. -/
  | grant
  /-- Owner settings: retention rows and source cursors. -/
  | ownerSettings
  /-- The original attribution of the person's Facts copied into other spaces. -/
  | copyProvenanceElsewhere
  deriving DecidableEq

/-- The two erases of a whole person: `removal` erases the person and marks them removed, `content` erases the person's own-space content and keeps the person. -/
inductive PersonalErase where
  | removal
  | content
  deriving DecidableEq

/-- The bulk scope each personal erase runs as. -/
def PersonalErase.scope : PersonalErase → BulkScope
  | .removal => .owner
  | .content => .content

/-- Which rows of the person each erase deletes. Both delete the own-space content; only a removal reaches what keeps the person a member, a grantee and an attributed publisher. Neither deletes the owner row or another owner's memories. -/
def PersonalErase.erases : PersonalErase → PersonRow → Bool
  | .removal, .ownSpaceMemory | .removal, .citedFile | .removal, .sentenceOriginal
  | .removal, .uncitedUpload | .removal, .membership
  | .removal, .grant | .removal, .ownerSettings | .removal, .copyProvenanceElsewhere => true
  | .removal, .otherSpaceMemory | .removal, .registration => false
  | .content, .ownSpaceMemory | .content, .citedFile | .content, .sentenceOriginal => true
  | .content, .uncitedUpload | .content, .otherSpaceMemory | .content, .registration
  | .content, .membership
  | .content, .grant | .content, .ownerSettings | .content, .copyProvenanceElsewhere => false

/-- Which steps of `removedOwnerOrder` each personal erase takes under the exclusive owner fence. Only a removal marks the person removed, so a content erase leaves the person writable. -/
def PersonalErase.takes : PersonalErase → RemovedOwnerStep → Bool
  | .removal, .holdExclusiveFence | .removal, .eraseOwnedRows | .removal, .markRemoved => true
  | .content, .holdExclusiveFence | .content, .eraseOwnedRows => true
  | .content, .markRemoved => false

/-- #891: a content erase deletes exactly the person's own-space memories, the files they cite and the originals of the sentences they said, every other row of the person stays (an upload no erased memory cites among them), and it does not mark the person removed, so the person goes on writing. A second run finds no such row left and erases nothing. -/
theorem a_content_erase_keeps_the_person_and_leaves_no_content :
    (∀ row, PersonalErase.content.erases row = true ↔
      (row = .ownSpaceMemory ∨ row = .citedFile ∨ row = .sentenceOriginal))
      ∧ PersonalErase.content.takes .markRemoved = false := by
  refine ⟨?_, rfl⟩
  intro row
  cases row <;> simp [PersonalErase.erases]

/-- The newest memory or goal in the person's own space, against the cutoff the caller of a content erase decided on. -/
inductive NewestOwnWrite where
  | nothing
  | beforeCutoff
  | afterCutoff
  deriving DecidableEq

/-- Whether any memory series changed owner, anywhere in the store, since the caller read the store's count of owner moves for its decision. A series moved into the person's space keeps its earlier version ids, so its admission says nothing; the count does. -/
inductive OwnerMovesSince where
  | unchanged
  | changed
  deriving DecidableEq

/-- What a content erase does, decided under the exclusive owner fence it holds to its commit. -/
inductive ContentEraseVerdict where
  | erase
  | refuseWrittenAfterCutoff
  | refuseSeriesMoved
  deriving DecidableEq

/-- A content erase takes nothing from a person who wrote after its cutoff, nor once a series changed owner since the decision, which may have moved one into the person's space; it erases an own space written only before the cutoff or holding nothing, which is what a retry after a completed erase finds. A write after the cutoff is named first: the person came back. -/
def contentEraseVerdict : NewestOwnWrite → OwnerMovesSince → ContentEraseVerdict
  | .afterCutoff, .unchanged | .afterCutoff, .changed => .refuseWrittenAfterCutoff
  | .nothing, .changed | .beforeCutoff, .changed => .refuseSeriesMoved
  | .nothing, .unchanged | .beforeCutoff, .unchanged => .erase

/-- #891: a write after the cutoff is never erased, so a retry after a lost reply leaves a returning person's new memories; a retry after a completed erase finds nothing and completes. -/
theorem a_content_erase_takes_nothing_written_after_its_cutoff (moves : OwnerMovesSince) :
    contentEraseVerdict .afterCutoff moves ≠ .erase
      ∧ contentEraseVerdict .beforeCutoff .unchanged = .erase
      ∧ contentEraseVerdict .nothing .unchanged = .erase := by
  cases moves <;> decide

/-- #891: once a series changed owner since the decision, the erase takes nothing, so a series moved into the person's space between a lost reply and its retry survives. -/
theorem a_content_erase_takes_no_series_moved_in_since_its_decision (newest : NewestOwnWrite) :
    contentEraseVerdict newest .changed ≠ .erase := by
  cases newest <;> decide

/-- Only a removal marks the person removed. -/
theorem only_a_removal_marks_the_person_removed (erase : PersonalErase) :
    erase.takes .markRemoved = true ↔ erase = .removal := by
  cases erase <;> simp [PersonalErase.takes]

/-- The stock host's forwarded routes that act under the home's signed vouch. -/
inductive VouchedRoute where
  | retentionErase
  | ownerRemoval
  | ownerContentErase
  | ownerContentRead
  deriving DecidableEq

/-- The signed vouch claim presented by a caller to a forwarded route. -/
inductive PresentedVouch where
  | none
  | retention
  | ownerRemoval
  | ownerContent
  | unknown
  deriving DecidableEq

/-- The caller shape arriving at a forwarded vouched route: an ordinary caller, a forwarded call bound to another owner, or a verified forwarded call bound to the requested owner carrying `vouch`. -/
inductive VouchedCaller where
  | ordinary
  | forwardedOtherOwner
  | forwarded (vouch : PresentedVouch)
  deriving DecidableEq

/-- Whether `caller` is admitted to `route`. Each route admits only a verified forwarded owner matching the request with its own signed vouch; an ordinary caller, a call bound to another owner, an unvouched forwarded call, another route's vouch or an unknown vouch is refused before anything is read. -/
def admitVouchedRoute : VouchedRoute → VouchedCaller → Bool
  | .retentionErase, .forwarded .retention => true
  | .ownerRemoval, .forwarded .ownerRemoval => true
  | .ownerContentErase, .forwarded .ownerContent => true
  | .ownerContentRead, .forwarded .ownerContent => true
  | .retentionErase, .ordinary | .retentionErase, .forwardedOtherOwner
  | .retentionErase, .forwarded .none | .retentionErase, .forwarded .ownerRemoval
  | .retentionErase, .forwarded .ownerContent | .retentionErase, .forwarded .unknown
  | .ownerRemoval, .ordinary | .ownerRemoval, .forwardedOtherOwner
  | .ownerRemoval, .forwarded .none | .ownerRemoval, .forwarded .retention
  | .ownerRemoval, .forwarded .ownerContent | .ownerRemoval, .forwarded .unknown
  | .ownerContentErase, .ordinary | .ownerContentErase, .forwardedOtherOwner
  | .ownerContentErase, .forwarded .none | .ownerContentErase, .forwarded .retention
  | .ownerContentErase, .forwarded .ownerRemoval | .ownerContentErase, .forwarded .unknown
  | .ownerContentRead, .ordinary | .ownerContentRead, .forwardedOtherOwner
  | .ownerContentRead, .forwarded .none | .ownerContentRead, .forwarded .retention
  | .ownerContentRead, .forwarded .ownerRemoval | .ownerContentRead, .forwarded .unknown => false

/-- The personal erase each vouched route invokes, if any. -/
def VouchedRoute.personalErase : VouchedRoute → Option PersonalErase
  | .ownerRemoval => some .removal
  | .ownerContentErase => some .content
  | .retentionErase | .ownerContentRead => none

/-- Both content routes admit only a verified forwarded owner bound to the request with `vouch = owner-content`; every other vouch, an unvouched call, a mismatched owner and an ordinary caller are refused. -/
theorem the_content_routes_admit_only_owner_content (caller : VouchedCaller) :
    (admitVouchedRoute .ownerContentErase caller = true ↔ caller = .forwarded .ownerContent)
      ∧ (admitVouchedRoute .ownerContentRead caller = true ↔ caller = .forwarded .ownerContent) := by
  cases caller with
  | ordinary => decide
  | forwardedOtherOwner => decide
  | forwarded vouch => cases vouch <;> decide

/-- No route's vouch is accepted on a route of another kind. -/
theorem no_vouch_crosses_routes :
    admitVouchedRoute .ownerRemoval (.forwarded .ownerContent) = false
      ∧ admitVouchedRoute .retentionErase (.forwarded .ownerContent) = false
      ∧ admitVouchedRoute .ownerContentErase (.forwarded .ownerRemoval) = false
      ∧ admitVouchedRoute .ownerContentErase (.forwarded .retention) = false
      ∧ admitVouchedRoute .ownerContentRead (.forwarded .ownerRemoval) = false
      ∧ admitVouchedRoute .ownerContentRead (.forwarded .retention) = false := by
  decide

/-- The content-erase route runs only `PersonalErase.content`, which never marks the person removed. -/
theorem the_content_erase_route_never_marks_removed :
    VouchedRoute.ownerContentErase.personalErase = some .content
      ∧ PersonalErase.content.takes .markRemoved = false := by
  decide

/-- Whether the caller's opaque `decision` parses cleanly, matches this store and owner, and carries a move count equal to the store's current count of owner moves. -/
inductive DecisionMoveState where
  | malformed
  | wrongStore
  | wrongOwner
  | matchesStore
  | stale
  deriving DecidableEq

/-- What the content-erase route answers for a decision and own-space write state, with no automatic retry. -/
inductive ContentRouteOutcome where
  | badRequest
  | erased
  | writtenAfterCutoff
  | movedSinceDecision
  deriving DecidableEq

/-- The content-erase route rejects a malformed decision or one bound to another store or owner at the spring (`badRequest`) before touching storage; otherwise it passes the decision's move count once to the engine and answers the engine's verdict directly, with no retry. -/
def contentRouteOutcome : DecisionMoveState → NewestOwnWrite → ContentRouteOutcome
  | .malformed, .nothing | .malformed, .beforeCutoff | .malformed, .afterCutoff
  | .wrongStore, .nothing | .wrongStore, .beforeCutoff | .wrongStore, .afterCutoff
  | .wrongOwner, .nothing | .wrongOwner, .beforeCutoff | .wrongOwner, .afterCutoff => .badRequest
  | .matchesStore, .afterCutoff | .stale, .afterCutoff => .writtenAfterCutoff
  | .stale, .nothing | .stale, .beforeCutoff => .movedSinceDecision
  | .matchesStore, .nothing | .matchesStore, .beforeCutoff => .erased

/-- Exact specification of `contentRouteOutcome`: the route erases if and only if the decision is valid for this store and owner, its move count equals the store's count, and no own-space write occurred at or after the cutoff; a malformed, wrong-store, or wrong-owner decision always answers `badRequest`; a write at or after the cutoff answers `writtenAfterCutoff` for every valid bound decision; and a stale bound decision with no newer write answers `movedSinceDecision`. -/
theorem content_route_erases_only_when_decision_matches_store
    (decision : DecisionMoveState) (newest : NewestOwnWrite) :
    (contentRouteOutcome decision newest = .erased
      ↔ decision = .matchesStore ∧ newest ≠ .afterCutoff)
    ∧ (contentRouteOutcome decision newest = .badRequest
      ↔ decision = .malformed ∨ decision = .wrongStore ∨ decision = .wrongOwner)
    ∧ (contentRouteOutcome decision newest = .writtenAfterCutoff
      ↔ (decision = .matchesStore ∨ decision = .stale) ∧ newest = .afterCutoff)
    ∧ (contentRouteOutcome decision newest = .movedSinceDecision
      ↔ decision = .stale ∧ newest ≠ .afterCutoff) := by
  cases decision <;> cases newest <;> decide

/-- For every valid decision, `contentRouteOutcome` matches `contentEraseVerdict` one-to-one with no automatic retry. -/
theorem content_route_matches_engine_verdict
    (moves : OwnerMovesSince) (newest : NewestOwnWrite) :
    let decision := match moves with
      | .unchanged => DecisionMoveState.matchesStore
      | .changed => DecisionMoveState.stale
    (contentRouteOutcome decision newest = .erased ↔ contentEraseVerdict newest moves = .erase)
    ∧ (contentRouteOutcome decision newest = .writtenAfterCutoff
      ↔ contentEraseVerdict newest moves = .refuseWrittenAfterCutoff)
    ∧ (contentRouteOutcome decision newest = .movedSinceDecision
      ↔ contentEraseVerdict newest moves = .refuseSeriesMoved) := by
  cases moves <;> cases newest <;> decide

/-- The erase declarations and evidence used to derive a physical leg. -/
inductive EraseDeclaration where
  | keyed (hasSingleHome bespoke : Bool)
  | owned (hasOwnerColumn sourceAttributed bespoke : Bool)
  | cascade
  | hostState
  | retain
  deriving DecidableEq

/-- The one physical leg or deliberate retention for a declared surface. -/
inductive EraseLeg where
  | keyed
  | ownerOnly
  | ownerAndSource
  | bespoke
  | cascade
  | hostState
  | retained
  | unreachable
  deriving DecidableEq

/-- A keyed erase needs a single selected home or a bespoke leg and an owned erase needs an owner column or a bespoke leg, while generated owner erase narrows by source only for source-attributable surfaces. -/
def classifyErase : EraseDeclaration → EraseLeg
  | .keyed true true | .keyed false true
  | .owned true true true | .owned true false true | .owned false true true | .owned false false true => .bespoke
  | .keyed true false => .keyed
  | .keyed false false | .owned false true false | .owned false false false => .unreachable
  | .owned true true false => .ownerAndSource
  | .owned true false false => .ownerOnly
  | .cascade => .cascade
  | .hostState => .hostState
  | .retain => .retained

/-- #909: without an owner column, an owned erase that no bespoke leg claims has no leg. -/
theorem an_owned_erase_without_an_owner_column_is_unreachable (sourceAttributed : Bool) :
    classifyErase (.owned false sourceAttributed false) = .unreachable := by
  cases sourceAttributed <;> rfl

/-- What a surface's rows are keyed on, as the erase of one version reads it. -/
inductive VersionKey where
  | memory
  | entity
  | other
  deriving DecidableEq

/-- The erase of one version also deletes rows a forget kept: those of a surface that an owner erase deletes by key, keyed by a memory or an entity version. -/
def versionEraseDeletesKept : (forgetKeeps ownerErasesByKey : Bool) → VersionKey → Bool
  | true, true, .memory | true, true, .entity => true
  | true, true, .other
  | true, false, .memory | true, false, .entity | true, false, .other
  | false, true, .memory | false, true, .entity | false, true, .other
  | false, false, .memory | false, false, .entity | false, false, .other => false

/-- A key that may also name a goal does not spare an erased memory's kept rows. -/
theorem an_erased_version_takes_its_entity_keyed_rows :
    versionEraseDeletesKept true true .entity = true := rfl

/-- The policy and key evidence used to derive a transfer leg. -/
inductive TransferDeclaration where
  | follow (hasVersionKeyAndOwner bespoke : Bool)
  | drop (hasVersionKey bespoke : Bool)
  | dedupe (bespoke : Bool)
  | stayOnKey
  | retainAtSource
  | refuseTransfer
  deriving DecidableEq

/-- The one leg selected for a surface during a Memory series transfer. -/
inductive TransferLeg where
  | follow
  | drop
  | dedupe
  | bespoke
  | stayOnKey
  | retained
  | refused
  | unreachable
  deriving DecidableEq

/-- Generated follow and drop require a version key, follow also needs an owner column, and dedupe needs a bespoke orchestrator. -/
def classifyTransfer : TransferDeclaration → TransferLeg
  | .follow true true | .follow false true | .drop true true | .drop false true => .bespoke
  | .follow true false => .follow
  | .drop true false => .drop
  | .dedupe true => .dedupe
  | .stayOnKey => .stayOnKey
  | .retainAtSource => .retained
  | .refuseTransfer => .refused
  | .follow false false | .drop false false | .dedupe false => .unreachable

/-- Each live core base relation belongs to exactly one lifecycle partition. -/
def coreRelationClassified : (ownerSurface storeWide : Bool) → Bool
  | true, false | false, true => true
  | true, true | false, false => false

/-- The bulk content inverse begins with selected admissions and checks what survives. -/
inductive ContentCollectionStep where
  | collectContentIds
  | deleteSelectedAdmissions
  | collectContentWithoutSurvivingAdmission
  deriving DecidableEq

/-- Shared content is collected after the selected admissions are gone. -/
def contentCollectionOrder : List ContentCollectionStep :=
  [.collectContentIds, .deleteSelectedAdmissions, .collectContentWithoutSurvivingAdmission]

/-- Stages of applying and accounting for a sealed bulk erase. -/
inductive BulkInverseStep where
  | seedDeclaredCounters
  | applyDeclaredKeyedAndOwnedLegs
  | verifySelectedRowsDeleted
  | readDeclaredCounts
  deriving DecidableEq

/-- Bulk erase uses registry-selected inverse legs and returns a complete tally only after the sealed rows are gone. -/
def bulkInverse : List BulkInverseStep :=
  [.seedDeclaredCounters, .applyDeclaredKeyedAndOwnedLegs, .verifySelectedRowsDeleted, .readDeclaredCounts]

/-- The row accepted from a declared timestamp selection. -/
inductive DeclaredClockCandidate where
  | newestWithTimestamp
  | newestWithoutTimestamp
  | historicalWithTimestamp
  deriving DecidableEq

/-- A declared clock admits only the newest version with a timestamp before the cutoff. -/
def declaredClockCandidate : DeclaredClockCandidate → (beforeCutoff : Bool) → Bool
  | .newestWithTimestamp, true => true
  | .newestWithTimestamp, false | .newestWithoutTimestamp, true | .newestWithoutTimestamp, false
  | .historicalWithTimestamp, true | .historicalWithTimestamp, false => false

/-- What an owner import does with one declared surface. -/
inductive ImportRule where
  | taken
  /-- The rows of the versions the stream holds are taken and the others left. -/
  | takenWithVersion
  | left
  | refused
  | rebuiltSeriesHead
  | rebuiltLexicalProjection
  | notWritten
  deriving DecidableEq

/-- What a surface's export carries of its rows. -/
inductive ExportCarries where
  | rows
  | derivedFrom
  | excluded
  deriving DecidableEq

/-- An import rule agrees with its surface's export: rows are taken, left or refused only where the export carries them, a series head is rebuilt only from the surface the export derives it from, and nothing else reads the stream. -/
def importInverse : ExportCarries → ImportRule → Bool
  | .rows, .taken | .rows, .takenWithVersion | .rows, .left | .rows, .refused => true
  | .rows, .rebuiltSeriesHead | .rows, .rebuiltLexicalProjection | .rows, .notWritten => false
  | .derivedFrom, .rebuiltSeriesHead | .derivedFrom, .rebuiltLexicalProjection
  | .derivedFrom, .notWritten => true
  | .derivedFrom, .taken | .derivedFrom, .takenWithVersion | .derivedFrom, .left
  | .derivedFrom, .refused => false
  | .excluded, .rebuiltLexicalProjection | .excluded, .notWritten => true
  | .excluded, .taken | .excluded, .takenWithVersion | .excluded, .left | .excluded, .refused
  | .excluded, .rebuiltSeriesHead => false

/-- Where the importing store finds the target of a pin its stream carries. -/
inductive ImportPinTarget where
  | inStream
  | nowhereInStore
  | heldOutsideStream
  deriving DecidableEq

/-- What becomes of an imported pin. -/
inductive ImportedPin where
  | edge
  | unavailableEndpoint
  | refused
  deriving DecidableEq

/-- A pin to a version the stream holds is an edge, one to an id nothing in the store answers to stays an unavailable endpoint, and one to a memory the store holds outside the stream is refused, so an import forges no edge. -/
def importEndpoint : ImportPinTarget → ImportedPin
  | .inStream => .edge
  | .nowhereInStore => .unavailableEndpoint
  | .heldOutsideStream => .refused

open Proxiima.Edges (Admission SourceBinding SourceState admitSource pinAdmissionWitness)

/-- Every way a pin enters a stored row. It sits beside `importEndpoint`, which it needs, because this module imports `Proxiima.Edges`. -/
inductive PinEntry where
  /-- A write names it now (`Proxiima.Edges.pinAdmissionWitness .fresh`). -/
  | named (binding : SourceBinding) (state : SourceState)
  /-- Copied from a pin the source row holds; `held` is whether it holds it. -/
  | copied (admission : Admission) (held : Bool)
  /-- Carried by an owner import. -/
  | imported (target : ImportPinTarget)
  deriving DecidableEq

/-- Whether the entry leaves a pin in the stored row: a named source as `Proxiima.Edges.admitSource` keeps it, a copy where its witness is a captured pin the source row holds, an import as `importEndpoint` keeps it. -/
def PinEntry.stores : PinEntry → Bool
  | .named .declared .liveReadable => true
  | .named .declared .forgotten | .named .declared .erased | .named .declared .unreadable
  | .named .declared .unknown => false
  | .named (.certified .strict) .liveReadable | .named (.certified .replay) .liveReadable => true
  | .named (.certified .strict) .forgotten | .named (.certified .strict) .erased
  | .named (.certified .strict) .unreadable | .named (.certified .strict) .unknown => false
  | .named (.certified .replay) .forgotten | .named (.certified .replay) .erased
  | .named (.certified .replay) .unreadable | .named (.certified .replay) .unknown => false
  | .copied .forkRevision true | .copied .schemaEvolution true | .copied .forkCopy true => true
  | .copied .fresh true | .copied .fresh false | .copied .forkRevision false
  | .copied .schemaEvolution false | .copied .forkCopy false => false
  | .imported .inStream | .imported .nowhereInStore => true
  | .imported .heldOutsideStream => false

/-- The stored id names no memory row and no erased witness in this store. A copied pin names what a stored pin already named, which is a row or, after an erase, its witness. -/
def PinEntry.namesNothing : PinEntry → Bool
  | .named .declared .unknown | .named (.certified .strict) .unknown
  | .named (.certified .replay) .unknown => true
  | .named .declared .liveReadable | .named .declared .forgotten | .named .declared .erased
  | .named .declared .unreadable => false
  | .named (.certified .strict) .liveReadable | .named (.certified .strict) .forgotten
  | .named (.certified .strict) .erased | .named (.certified .strict) .unreadable => false
  | .named (.certified .replay) .liveReadable | .named (.certified .replay) .forgotten
  | .named (.certified .replay) .erased | .named (.certified .replay) .unreadable => false
  | .copied .fresh true | .copied .fresh false | .copied .forkRevision true
  | .copied .forkRevision false | .copied .schemaEvolution true
  | .copied .schemaEvolution false | .copied .forkCopy true | .copied .forkCopy false => false
  | .imported .nowhereInStore => true
  | .imported .inStream | .imported .heldOutsideStream => false

/-- `stores` is the three rules it lists, not a fourth: a named pin is kept as `admitSource` keeps it, a copied one where `pinAdmissionWitness` asks for the captured pin it holds, and an imported one unless `importEndpoint` refuses it. -/
theorem stores_follows_its_rules (binding : SourceBinding) (state : SourceState)
    (admission : Admission) (held : Bool) (target : ImportPinTarget) :
    ((PinEntry.named binding state).stores = true ↔ admitSource binding state = .keep)
      ∧ ((PinEntry.copied admission held).stores = true
          ↔ pinAdmissionWitness admission = .capturedSourcePin ∧ held = true)
      ∧ ((PinEntry.imported target).stores = true ↔ importEndpoint target ≠ .refused) := by
  refine ⟨?_, ?_, ?_⟩
  · cases binding with
    | declared => cases state <;> decide
    | certified policy => cases policy <;> cases state <;> decide
  · cases admission <;> cases held <;> decide
  · cases target <;> decide

/-- A pin a write names was live and readable to its writer when it wrote. -/
theorem named_pin_was_live_and_readable (binding : SourceBinding) (state : SourceState) :
    (PinEntry.named binding state).stores = true → state = .liveReadable := by
  cases binding with
  | declared => cases state <;> decide
  | certified policy => cases policy <;> cases state <;> decide

/-- #828, store-wide: the one stored pin that names nothing is an import endpoint. -/
theorem only_an_import_endpoint_names_nothing (entry : PinEntry) :
    entry.stores = true → entry.namesNothing = true → entry = .imported .nowhereInStore := by
  cases entry with
  | named binding state =>
    cases binding with
    | declared => cases state <;> decide
    | certified policy => cases policy <;> cases state <;> decide
  | copied admission held => cases admission <;> cases held <;> decide
  | imported target => cases target <;> decide

/-- A fresh admission never copies: a pin with no captured source pin is named. -/
theorem a_fresh_pin_is_never_copied (held : Bool) :
    (PinEntry.copied .fresh held).stores = false := by
  cases held <;> decide

end Proxiima.ErasureExport
