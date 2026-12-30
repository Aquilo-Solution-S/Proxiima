import Proxiima.OwnerAuthority

/-! # Query -/

namespace Proxiima.Query

/-- A point read selects the named admission or the newest readable admission of its series. -/
inductive ReadAt where
  | version
  | seriesHead
  deriving DecidableEq

/-- An ordered query can select only live heads or also live superseded admissions. -/
inductive History where
  | headsOnly
  | includeSuperseded
  deriving DecidableEq

/-- Select a live row, and in a head-only window require that it is a visible head. -/
def includesVersion : History → (live : Bool) → (visibleHead : Bool) → Bool
  | .headsOnly, true, true | .includeSuperseded, true, true | .includeSuperseded, true, false => true
  | .headsOnly, true, false | .headsOnly, false, true | .headsOnly, false, false
  | .includeSuperseded, false, true | .includeSuperseded, false, false => false

/-- Check the space on the local route or when a space is supplied explicitly. -/
def validateReadSpace : (localStore : Bool) → (explicitSpace : Bool) → Bool
  | true, true | true, false | false, true => true
  | false, false => false

/-- Which stored owner a Memory projection can name in the current session. -/
inductive ReadOwner where
  | currentLocal
  | otherLocal
  | remote
  | unknown
  deriving DecidableEq

/-- Label the stored owner with its key, or use null when the owner is unknown. -/
def spaceLabel : ReadOwner → Option Proxiima.OwnerAuthority.SpaceKey
  | .currentLocal => some .current
  | .otherLocal | .remote => some .ownerUuid
  | .unknown => none

/-- An answer says of a memory that another member wrote it, so that its "I" and "my" are not taken for the asker's. What stands in the asker's own space is theirs, whoever stored it for them. -/
def writtenByAnother : (inOwnSpace : Bool) → (askerWroteIt : Bool) → Bool
  | false, false => true
  | true, true | true, false | false, true => false

/-- The result of looking up a requested version through its issuing store. -/
inductive RemoteOutcome where
  | found
  | absent
  | erased
  | unknownStore
  | unanswered
  deriving DecidableEq

/-- The three outcomes of another store's UUID in the wire batch. -/
inductive BatchAnswer where
  | found
  | missing
  | unanswered
  deriving DecidableEq

/-- A batch separates answered absence from an unanswered, retryable read. -/
def batchAnswer : RemoteOutcome → BatchAnswer
  | .found => .found
  | .absent | .erased | .unknownStore => .missing
  | .unanswered => .unanswered

/-- How a remote admission compares with the requested admission. -/
inductive RemoteIdentity where
  | sameVersion
  | otherVersionOfStore
  | otherStore
  deriving DecidableEq

/-- Exact replies must echo the requested admission, and head replies must come from the requested store. -/
def acceptsRemoteVersion : ReadAt → RemoteIdentity → Bool
  | .version, .sameVersion | .seriesHead, .sameVersion | .seriesHead, .otherVersionOfStore => true
  | .version, .otherVersionOfStore | .version, .otherStore | .seriesHead, .otherStore => false

/-- The store route for a query without an explicit store selection. -/
inductive ImplicitRoute where
  | localOnly
  | uniqueRemote
  | allReadable
  deriving DecidableEq

/-- How many readable remote stores declare the selected schema. -/
inductive RemoteSchemaMatches where
  | none
  | one
  | multiple
  deriving DecidableEq

/-- A uniquely declared schema routes to its store; otherwise query all readable stores. -/
def implicitRoute : (localMatches : Bool) → RemoteSchemaMatches → ImplicitRoute
  | true, .none => .localOnly
  | false, .one => .uniqueRemote
  | true, .one | true, .multiple | false, .none | false, .multiple => .allReadable

/-- The default per-store request timeout in seconds. -/
def remoteTimeoutSeconds : Nat := 2

/-- The shared deadline in seconds for an origin batch. -/
def remoteBatchDeadlineSeconds : Nat := 10

/-- The maximum concurrent origin reads per store in a batch. -/
def maxRemoteReadsPerStore : Nat := 8

/-- Reject a remote inventory containing the local number or repeated numbers. -/
def acceptsInventory : (includesLocal : Bool) → (duplicates : Bool) → Bool
  | false, false => true
  | true, true | true, false | false, true => false

/-- The caller's selection when remote inventory fails to answer. -/
inductive StoreSelection where
  | implicit
  | explicitLocal
  | explicitRemote
  deriving DecidableEq

/-- How the query proceeds without a remote inventory answer. -/
inductive InventoryFallback where
  | localWithUnanswered
  | validateLocalSelection
  | retryableRefusal
  deriving DecidableEq

/-- Preserve explicit local selection, flag implicit fallback, and refuse explicit remote selection. -/
def inventoryFallback : StoreSelection → InventoryFallback
  | .implicit => .localWithUnanswered
  | .explicitLocal => .validateLocalSelection
  | .explicitRemote => .retryableRefusal

/-- A page past the newest row, a continuation that reuses the local cursor or a listing that skips its newest rows, asks no remote store; only the first page asks them for hits. -/
def asksRemoteStores : (selectedRemote : Bool) → (continuation : Bool) → Bool
  | true, false => true
  | true, true | false, true | false, false => false

/-- A page's ordered keys are compared newest first. -/
inductive DescendingPageKey where
  | seriesHandle
  | createdAt
  | observedAt
  | admissionId
  deriving DecidableEq

/-- The Goal keyset puts its stable series handle before the version ID. -/
def goalPageKeys : List DescendingPageKey := [.seriesHandle, .admissionId]

/-- The clock of a search's window and of its order of recency: the day a memory is about, which is the default, or the day it was stored. -/
inductive SearchTimeBasis where
  | observed
  | created
  deriving DecidableEq

/-- The time of a memory that a clock reads. -/
inductive ClockTime where
  /-- When a Fact happened or was said. -/
  | occurrence
  /-- When the memory was stored. -/
  | storing
  deriving DecidableEq

/-- The time a clock reads of a memory with or without an occurrence, which Facts alone have (`Proxiima.Memory.occurrenceSource`). -/
def clockTime : SearchTimeBasis → (occurs : Bool) → ClockTime
  | .observed, true => .occurrence
  | .observed, false | .created, true | .created, false => .storing

/-- What happened in a week includes what was concluded in it: a memory that did not happen counts on the day it was stored, so no kind is outside every window. -/
theorem every_memory_has_a_day : clockTime .observed false = .storing := rfl

/-- A reader who takes up what was stored since it last read asks for that clock, and no backdated Fact escapes it. -/
theorem the_storing_clock_reads_no_occurrence (occurs : Bool) :
    clockTime .created occurs = .storing := by
  cases occurs <;> rfl

/-- A recency search resumes by the selected timestamp and then by admission ID. -/
def searchRecencyKeys : SearchTimeBasis → List DescendingPageKey
  | .observed => [.observedAt, .admissionId]
  | .created => [.createdAt, .admissionId]

/-- Both clocks break timestamp ties by exact admission, including batched imports. -/
theorem search_recency_breaks_ties (basis : SearchTimeBasis) :
    ∃ stamp : DescendingPageKey, searchRecencyKeys basis = [stamp, .admissionId] := by
  cases basis
  · exact ⟨.observedAt, rfl⟩
  · exact ⟨.createdAt, rfl⟩

/-- A page's ordered keys are compared oldest first. -/
inductive AscendingPageKey where
  | occurredAt
  | admissionId
  deriving DecidableEq

/-- One conversation is read in the order said: by occurrence, then by admission. -/
def conversationPageKeys : List AscendingPageKey := [.occurredAt, .admissionId]

/-- Turns said at one instant, as the parts of one long turn are, are read in the order they were admitted. -/
theorem conversation_order_breaks_ties :
    conversationPageKeys = [.occurredAt, .admissionId] := rfl

/-- Default size of a page of one conversation. -/
def conversationPageDefault : Nat := 20

/-- Ceiling for a page of one conversation. -/
def conversationPageMax : Nat := 50

/-- Where a read of one conversation starts. A turn names its own conversation and owner, so no caller can pair a turn with another conversation. -/
inductive ConversationStart where
  | beginning
  | turn
  deriving DecidableEq

/-- What admits the read is the owner's read gate, for either start. A read from a turn reads that turn first. That a Goal shows a turn to a reader admits that turn and not the conversation around it. -/
def conversationAdmitted : ConversationStart → (ownerReadable : Bool) → (turnReadable : Bool) → Bool
  | .beginning, true, true | .beginning, true, false | .turn, true, true => true
  | .turn, true, false | .beginning, false, true | .beginning, false, false
  | .turn, false, true | .turn, false, false => false

/-- A turn the caller may read, in a space they may not, does not open its conversation. -/
theorem a_shown_turn_does_not_open_its_conversation (start : ConversationStart) :
    conversationAdmitted start false true = false := by
  cases start <;> rfl

/-- A read from a turn the caller may not read is refused, though its space is theirs to read. -/
theorem a_read_from_a_turn_needs_the_turn (ownerReadable : Bool) :
    conversationAdmitted .turn ownerReadable false = false := by
  cases ownerReadable <;> rfl

/-- The two wire encodings of a cursor envelope. -/
inductive CursorEncoding where
  | json
  | unpaddedBase64Url
  deriving DecidableEq

/-- Serialize the envelope as JSON and encode its bytes as unpadded base64url. -/
def cursorEncoding : List CursorEncoding := [.json, .unpaddedBase64Url]

/-- Distinguish result shaping, position and presentation when minting a cursor. -/
inductive CursorInput where
  | resultFilter
  | resultOrder
  | resumePosition
  | pageSize
  | presentation
  deriving DecidableEq

/-- Where an input to a paged response belongs in the continuation. -/
inductive CursorBinding where
  | fingerprint
  | keyset
  | excluded
  deriving DecidableEq

/-- Filters and order bind the fingerprint, the resume position forms the keyset, and page size and presentation are excluded. -/
def cursorBinding : CursorInput → CursorBinding
  | .resultFilter | .resultOrder => .fingerprint
  | .resumePosition => .keyset
  | .pageSize | .presentation => .excluded

/-- The fields checked before a cursor exposes its continuation. -/
inductive CursorCheck where
  | formatVersion
  | queryFingerprint
  deriving DecidableEq

/-- Validate a decoded cursor's version and then its query fingerprint. -/
def cursorChecks : List CursorCheck := [.formatVersion, .queryFingerprint]

/-- Initial version of the fingerprinted cursor envelope. -/
def cursorVersion : Nat := 1

/-- The query binding fingerprint width in hexadecimal characters. -/
def cursorFingerprintHexChars : Nat := 16

/-- The two keysets used by ordered queries. -/
inductive CursorKind where
  | memory
  | goal
  deriving DecidableEq

/-- An ordered query over one entity kind or the mixed Memory stream. -/
inductive Stream where
  | mixed
  | fact
  | abstraction
  | perspective
  | goal
  deriving DecidableEq

/-- A continuation requires exactly one stream and its matching keyset kind. -/
def cursorMatchesStream : CursorKind → Stream → Bool
  | .memory, .fact | .memory, .abstraction | .memory, .perspective
  | .goal, .goal => true
  | .memory, .mixed | .memory, .goal | .goal, .mixed
  | .goal, .fact | .goal, .abstraction | .goal, .perspective => false

/-- A nonempty exact filter selects Goal handles, evidence or motivation pins, Fact references to Goals, tags, or the turns of one conversation. -/
inductive ExactFilter where
  | goalHandles
  | goalMemoryPins
  | referencedGoalHandles
  | tags
  | conversation
  deriving DecidableEq

/-- Nonempty exact filters are accepted only on a stream that implements them. -/
def acceptsExactFilter : ExactFilter → Stream → Bool
  | .goalHandles, .goal | .goalMemoryPins, .goal | .referencedGoalHandles, .fact
  | .tags, .fact | .tags, .abstraction | .tags, .perspective | .conversation, .fact => true
  | .goalHandles, .fact | .goalHandles, .abstraction | .goalHandles, .perspective
  | .goalMemoryPins, .fact | .goalMemoryPins, .abstraction | .goalMemoryPins, .perspective
  | .goalMemoryPins, .mixed
  | .referencedGoalHandles, .goal | .referencedGoalHandles, .abstraction
  | .referencedGoalHandles, .perspective | .tags, .goal
  | .goalHandles, .mixed | .referencedGoalHandles, .mixed | .tags, .mixed
  | .conversation, .mixed | .conversation, .abstraction | .conversation, .perspective
  | .conversation, .goal => false

/-- A conversation holds turns, which are Facts, so its filter cannot widen to another stream. -/
theorem a_conversation_selects_only_facts (s : Stream) :
    acceptsExactFilter .conversation s = true ↔ s = .fact := by
  cases s <;> decide

/-- An evidence or motivation lookup cannot widen to memories or a mixed stream. -/
theorem goal_memory_pins_select_only_goals (s : Stream) :
    acceptsExactFilter .goalMemoryPins s = true ↔ s = .goal := by
  cases s <;> decide

/-- The two row streams an exact-id read can name. -/
inductive IdStream where
  | memory
  | goal
  deriving DecidableEq

/-- A read naming no id answers every stream its filters admit. An exact-id read answers only the streams it names ids for: memory ids or series handles name memories, Goal version ids name Goals. -/
def idReadAnswers : (namesMemories : Bool) → (namesGoals : Bool) → IdStream → Bool
  | false, false, .memory | false, false, .goal
  | true, false, .memory | true, true, .memory
  | false, true, .goal | true, true, .goal => true
  | false, true, .memory | true, false, .goal => false

/-- An exact-id read never widens to a stream it names no id for, so a Goal id read reads no memory row. -/
theorem id_read_stays_on_named_streams (namesMemories namesGoals : Bool) :
    (namesMemories || namesGoals) = true →
      idReadAnswers namesMemories namesGoals .memory = namesMemories ∧
        idReadAnswers namesMemories namesGoals .goal = namesGoals := by
  cases namesMemories <;> cases namesGoals <;> decide

/-- Nonempty exact tag predicates check overlap or containment on one declared tag column. -/
inductive TagMatch where
  | any
  | all
  deriving DecidableEq

/-- Any requires at least one matching tag, and All requires every requested tag on that row. -/
def matchesTags : TagMatch → (anyMatch : Bool) → (allMatch : Bool) → Bool
  | .any, true, true | .any, true, false | .all, true, true | .all, false, true => true
  | .any, false, true | .any, false, false | .all, false, false | .all, true, false => false

/-- The stages of an ordered page assembled from indexed owner streams. -/
inductive OwnerPageStage where
  | filterVisibleRows
  | limitPerOwner
  | mergeAndLimit
  deriving DecidableEq

/-- Apply visibility and query predicates before each owner limit, then merge and bound the page. -/
def ownerPageStages : List OwnerPageStage := [.filterVisibleRows, .limitPerOwner, .mergeAndLimit]

/-- Fetch one extra row for an exhaustion witness in single-stream ordered reads. -/
def memoryPageExtraRows : Stream → Nat
  | .fact | .abstraction | .perspective | .goal => 1
  | .mixed => 0

/-- An unrestricted motivation filter, no motivations, or a set of matching Perspectives. -/
inductive Motivation where
  | any
  | unmotivated
  | matchingPerspectives
  deriving DecidableEq

/-- Match the Goal's motivation against the selected filter and Perspective intersection. -/
def matchesMotivation : Motivation → (hasMotivation : Bool) → (intersects : Bool) → Bool
  | .any, true, true | .any, true, false | .any, false, true | .any, false, false
  | .unmotivated, false, true | .unmotivated, false, false
  | .matchingPerspectives, true, true => true
  | .unmotivated, true, true | .unmotivated, true, false
  | .matchingPerspectives, true, false | .matchingPerspectives, false, true
  | .matchingPerspectives, false, false => false

/-- The two authority gates used by row reads and the graph overview. -/
inductive ReadSurface where
  | rows
  | graphOverview
  deriving DecidableEq

/-- Row reads use row visibility and the graph overview requires owner administration. -/
def permitsReadSurface : ReadSurface → (rowsReadable : Bool) → (ownerAdmin : Bool) → Bool
  | .rows, true, true | .rows, true, false
  | .graphOverview, true, true | .graphOverview, false, true => true
  | .rows, false, true | .rows, false, false
  | .graphOverview, true, false | .graphOverview, false, false => false

/-- Steps for authorizing a caller's explicit list of entry reads. -/
inductive EntryAuthorizationStep where
  | loadVisibleEntriesTogether
  | authorizeInRequestOrder
  deriving DecidableEq

/-- Fetch visibility in one batch and then authorize each entry in request order. -/
def entryAuthorization : List EntryAuthorizationStep :=
  [.loadVisibleEntriesTogether, .authorizeInRequestOrder]

/-- An ordered owner read needs read authority, and a row-locking read also needs write authority. -/
def permitsOwnerVersionRead : (readable : Bool) → (lock : Bool) → (writable : Bool) → Bool
  | true, false, true | true, false, false | true, true, true => true
  | true, true, false | false, false, true | false, false, false
  | false, true, true | false, true, false => false

/-- A requested sketch needs either a readable live Memory or a readable Goal parent. -/
def readableSketch : (liveMemoryParent : Bool) → (goalParent : Bool) → Bool
  | true, false | true, true | false, true => true
  | false, false => false

/-- A page limit before defaulting or clamping. -/
inductive LimitInput where
  | omitted
  | zero
  | withinBound
  | aboveBound
  deriving DecidableEq

/-- The action for an ordered page limit. -/
inductive LimitAction where
  | useDefault
  | refuse
  | keep
  | clamp
  deriving DecidableEq

/-- Default an omitted limit, refuse zero, keep a positive limit up to the ceiling, and clamp above it. -/
def pageLimit : LimitInput → LimitAction
  | .omitted => .useDefault
  | .zero => .refuse
  | .withinBound => .keep
  | .aboveBound => .clamp

/-- The lengths distinguished after trimming whitespace and counting characters. -/
inductive TrimmedLength where
  | blank
  | withinBound
  | oversized
  deriving DecidableEq

/-- The field can be accepted, refused as blank, or refused with an exceeded bound. -/
inductive TextAdmission where
  | accept
  | blank
  | tooLong
  deriving DecidableEq

/-- Reject blank or oversized trimmed text with distinct reasons. -/
def admitTrimmedText : TrimmedLength → TextAdmission
  | .blank => .blank
  | .withinBound => .accept
  | .oversized => .tooLong

/-- Default size of a common ordered page when the caller omits its limit. -/
def defaultPageLimit : Nat := 50

/-- Ceiling for the common ordered-page limit. -/
def maxPageLimit : Nat := 200

/-- Maximum input UUIDs in one batch read, forget or restore, before deduplication. -/
def maxBatchMemoryIds : Nat := 100

/-- Maximum accepted query length in characters after trimming. -/
def maxQueryChars : Nat := 512

/-- Default for the most sketches a recall returns, the Goals beyond it aside. -/
def defaultRecallLimit : Nat := 16

/-- The most sketches a recall may be asked for, the Goals beyond it aside. -/
def maxRecallLimit : Nat := 32

/-- Maximum number of subjects in a recall cue. -/
def maxRecallSubjects : Nat := 16

/-- Characters of a recall sketch cut from the start of a text. A turn's sketch is the passage nearest to the question where that reaches further, at most `Proxiima.Embeddings.passageChars`. -/
def sketchChars : Nat := 160

/-- Characters of a memory's own text beside its sketch in a recall. Of a longer text the passage nearest to the question is shown where it is known and this start does not hold it, at most `Proxiima.Embeddings.passageChars`. -/
def recallTextChars : Nat := 240

/-- The most earlier versions a memory read names beside the version it reads, the newest ones. -/
def earlierVersionsMax : Nat := 4

/-- Recall requires a nonblank question or at least one subject. -/
def recallHasCue : (hasQuestion : Bool) → (hasSubjects : Bool) → Bool
  | true, true | true, false | false, true => true
  | false, false => false

/-- Which Perspective heads of the selected space can supply an assigned Goal for the remaining recall space; a Goal that is itself the last question match occupies it. -/
inductive RecallGoalSlot where
  | available
  | question
  | occupied
  deriving DecidableEq

/-- Free slots accept any recalled head of the selected space. Only a supplied Perspective can displace the last question match. -/
def recallGoalSource : RecallGoalSlot → (explicitSubject : Bool) → Bool
  | .available, true | .available, false | .question, true => true
  | .question, false | .occupied, true | .occupied, false => false

/-- A question match that is no Goal yields exactly to work motivated by a supplied Perspective. -/
theorem question_yields_only_to_subject (explicitSubject : Bool) :
    recallGoalSource .question explicitSubject = true ↔ explicitSubject = true := by
  cases explicitSubject <;> decide

/-- A supplied subject or a cue-touch Perspective never yields its slot to a Goal. -/
theorem protected_recall_slot (explicitSubject : Bool) :
    recallGoalSource .occupied explicitSubject = false := by
  cases explicitSubject <;> rfl

/-- The most Goals a recall that also answers memories shows for its question, the best ones as the search of the memories finds and ranks them, and a second ranking after it where the host serves one (`Proxiima.Search.rerankedRead`). Where the limit is full they stand beyond it: the memories nearest to a question fill it however far they are, so a Goal waiting for a free place would never be shown. A recall of Goals alone shows as many as its limit. -/
def recallNamedGoalsMax : Nat := 4

/-- Where a search answers the conversation turns it matches. -/
inductive TurnPlace where
  /-- Among the memories, paged with them. -/
  | memories
  /-- Apart from the memories, on the first page alone. -/
  | conversations
  /-- The request's own filters leave no turn, or its first page answered them. -/
  | absent
  deriving DecidableEq

/-- Turns stand apart from the memories in a search that has a query and does not name their schema, and a listing keeps them; `admitted` says that another schema, an exclusion, another kind or a tag does not leave them out. -/
def turnPlace : (ranked : Bool) → (named : Bool) → (admitted : Bool) → (continuation : Bool) → TurnPlace
  | true, true, true, true | true, true, true, false
  | false, true, true, true | false, true, true, false
  | false, false, true, true | false, false, true, false => .memories
  | true, false, true, false => .conversations
  | true, false, true, true
  | true, true, false, true | true, true, false, false
  | true, false, false, true | true, false, false, false
  | false, true, false, true | false, true, false, false
  | false, false, false, true | false, false, false, false => .absent

/-- A search with a query that does not name the turns never answers one among the memories. -/
theorem ranked_turn_never_takes_a_note_place (admitted continuation : Bool) :
    turnPlace true false admitted continuation ≠ .memories := by
  cases admitted <;> cases continuation <;> decide

/-- A first page answers every turn its filters admit somewhere. -/
theorem first_page_never_drops_turns (ranked named : Bool) :
    turnPlace ranked named true false ≠ .absent := by
  cases ranked <;> cases named <;> decide

/-- A listing keeps its turns on every page, so it stays the exhaustive read of a time window. -/
theorem listing_keeps_turns (named continuation : Bool) :
    turnPlace false named true continuation = .memories := by
  cases named <;> cases continuation <;> decide

/-- Two stored turns are one message, as a forked conversation leaves them, only when they agree in all of this and lie in two conversations; two unknown tools are not the same tool. -/
def sameMessage (sameOwner sameTool otherConversation sameSpeaker sameText bothTimesKnown sameInstant : Bool) : Bool :=
  match sameOwner with
  | true => sameTool && otherConversation && sameSpeaker && sameText && bothTimesKnown && sameInstant
  | false => false

/-- Two turns of one conversation both stay, whatever their words and times. -/
theorem one_conversation_keeps_both (owner tool speaker text known instant : Bool) :
    sameMessage owner tool false speaker text known instant = false := by
  cases owner <;> simp [sameMessage]

/-- The same words at another time are another remark. -/
theorem another_time_keeps_both (owner tool other speaker text known : Bool) :
    sameMessage owner tool other speaker text known false = false := by
  cases owner <;> simp [sameMessage]

/-- Turns without a known time are never taken for one message. -/
theorem unknown_time_keeps_both (owner tool other speaker text instant : Bool) :
    sameMessage owner tool other speaker text false instant = false := by
  cases owner <;> simp [sameMessage]

/-- Turns of an unknown tool, or of two tools, are never taken for one message. -/
theorem unknown_tool_keeps_both (owner other speaker text known instant : Bool) :
    sameMessage owner false other speaker text known instant = false := by
  cases owner <;> simp [sameMessage]

/-- Turns of two owners are never taken for one message. -/
theorem another_owner_keeps_both (tool other speaker text known instant : Bool) :
    sameMessage false tool other speaker text known instant = false := rfl

/-- How the time a turn was said compares with another turn's. -/
inductive SaidOrder where
  | later
  | sameInstant
  | earlier
  /-- Only this turn's time is known. -/
  | otherUnknown
  /-- Only the other turn's time is known. -/
  | unknown
  | bothUnknown
  deriving DecidableEq

/-- Recall shows the turns it found newest first and those without a known time last; two that may each stand before the other keep their relevance order. -/
def standsBefore : SaidOrder → Bool
  | .later | .sameInstant | .otherUnknown | .bothUnknown => true
  | .earlier | .unknown => false

/-- Among the turns a recall shows, a later word never stands below an earlier one. -/
theorem later_word_stands_first :
    standsBefore .later = true ∧ standsBefore .earlier = false := by decide

/-- What a memory schema's search declaration says about recall's question search. Goals are searched by title and text whatever their schema declares. -/
inductive RecallDeclaration where
  /-- No search surface: no search reads a memory of it. -/
  | noSurface
  /-- A search surface recall's question search reads. -/
  | searched
  /-- A search surface recall's question search leaves out. -/
  | leftOut
  deriving DecidableEq

/-- Recall's question search reads the memories of a schema only when it is a search surface declared searched. -/
def questionReadsSchema : RecallDeclaration → Bool
  | .searched => true
  | .noSurface | .leftOut => false

end Proxiima.Query
