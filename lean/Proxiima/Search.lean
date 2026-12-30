import Proxiima.Memory
import Proxiima.Query

/-! # Search -/

namespace Proxiima.Search

/-- The kind a search of memories may ask for is a Memory layer. A Goal is none of them: a recall asks the same search for Goals by itself, so they never stand among the memories of a page. -/
def searchKind : Proxiima.Memory.EntityKind → Option Proxiima.Memory.Kind
  | .Fact => some .Fact
  | .Abstraction => some .Abstraction
  | .Perspective => some .Perspective
  | .Goal => none

/-- A Goal is not a search kind. -/
theorem goal_is_not_a_search_kind :
    searchKind Proxiima.Memory.EntityKind.Goal = none := by
  rfl

/-- Search kinds are the Memory layers. -/
theorem searchKind_eq_memoryKind (kind : Proxiima.Memory.EntityKind) :
    searchKind kind = Proxiima.Memory.memoryKind kind := by
  cases kind <;> rfl

/-- The shared ceiling in characters for tool text and hydrated search bodies. -/
def textMaxChars : Nat := 8000

/-- Maximum bytes of a serialized search answer. -/
def answerBytesMax : Nat := 32768

/-- A maximal unescaped ASCII body leaves room for metadata in a single answer. Escaped text and multibyte characters require measuring the serialized result. -/
theorem unescaped_ascii_fits :
    Proxiima.Memory.bodyMax < answerBytesMax := by
  decide

/-- Which order the caller requested, if any. -/
inductive RequestedOrder where
  | omitted
  | relevance
  | recency
  deriving DecidableEq

/-- The order of an admitted search, or refusal of a ranking without a query. -/
inductive SearchOrder where
  | relevance
  | recency
  | refused
  deriving DecidableEq

/-- Default to relevance with a query and recency without one. A listing cannot rank by relevance. -/
def effectiveOrder : (hasQuery : Bool) → RequestedOrder → SearchOrder
  | true, .omitted | true, .relevance => .relevance
  | true, .recency | false, .recency | false, .omitted => .recency
  | false, .relevance => .refused

/-- The default requested search page size. -/
def defaultPageSize : Nat := 8

/-- The maximum number of hits in a Memory search page. -/
def pageSizeMax : Nat := 50

/-!
## Why a listing has its own page size

A queryless recency listing pages by keyset and ranks nothing, so its page is
bounded by the response it builds, not by a candidate horizon. A client that
lists a whole window takes a few pages, not one per `pageSizeMax` rows.
-/

/-- The maximum number of memories in one page of a queryless recency listing. -/
def listingPageSizeMax : Nat := 1000

/-- The most conversation turns a search answers apart from the memories. -/
def conversationHitsMax : Nat := 8

/-- The most conversation turns matching its question that a recall answers apart from its sketches. Its turns are cut short, so it can show more of them than a search. -/
def recallTurnsMax : Nat := 12

/-- How many wordings of its question a recall takes: the query, and once the same in other words. People note a thing in the words of that day, and who asks later seldom uses them. Each wording is asked as the query alone would be. What they find stands in turn, the query's best first, each memory once, and shares the places one wording has. A second ranking orders it anew where the host serves one (`rerankedRead`). -/
def recallWordings : Nat := 2

/-- The most turns a recall adds to those that were said later on the matter of the best one it found. A talk that changes a matter is often near the talk that opened it, not near the question. -/
def laterTurnsMax : Nat := 2

/-- The most places of a recall's sketches that go to memories newer than one of the first matches and near to it: the last ones, and never more than half. A note that changes a matter is often near the note it changes, not near the question. -/
def laterMemoriesMax : Nat := 2

/-- How many of the first matches of a recall it looks for newer memories of, of those that keep their place: the best match is not always the note on the matter. The ones nearest to the question and their match, read as one text, take the places. -/
def laterMemoriesOf : Nat := 2

/-- The most places of a recall's sketches that go to memories holding a name that the best one holds and the question does not, the rarer the name the more it counts, the first `rescueWordsMax` distinct ones of them: the last places, and with those for newer memories never more than half. A name is a word with a capital letter or a digit from 0 to 9, `or` aside; one with a sign inside, as `atlas-42`, is found by a part of it too, and a piece of a longer word is none. What the best one names, another memory often says more about. -/
def sameNamesMax : Nat := 2

/-- What a recall reads for the memories that belong to its first matches: for the newer ones of each of the first `laterMemoriesOf`, and for those with the best one's names, best first. What keeps its place is passed over, and so is what must be newer and is not. -/
def relatedRead : Nat := 10

/-- Turns read for the later ones a recall shows, nearest first. More than for memories, since a talk continued in another place leaves copies of its turns: they are merged, and each takes a place of the read. -/
def laterTurnsRead : Nat := 24

/-- The most turns a recall adds because a turn it shows names them in `said_later_near_this`, nearest first and one of each talk it does not show. It has read them behind those it shows. -/
def namedTurnsMax : Nat := 2

/-- How near a later turn must be for a turn of a recall to name it in `said_later_near_this`: closer than this many percent of the median distance of the turns shown, taken over the pairs of one embedding model and of two conversations that were said at two known times. A share of the recall's own distances and no distance: how far apart texts lie differs from model to model. -/
def saidLaterPercent : Nat := 75

/-- What a wording of a recall's question reads of its turns, its memories and its Goals, at least, where the host serves a second ranking: a model that reads the question and a text together, and so ranks them better than the search, which reads each apart. It ranks what both wordings found by the query, one list at a time: the first `recallWordings` times this many of each, the rest stays behind them, so that a request has a bound. -/
def rerankedRead : Nat := 48

/-- How many times the second ranking counts against the order of the search, where both are fused by reciprocal ranks (`rankOffset`). The search still counts: alone, the second ranking loses a few texts the search had among its first. -/
def rerankWeight : Nat := 3

/-- The longest a recall waits for the second ranking, in milliseconds. After it, and where the ranking fails, the order of the search stands. -/
def rerankTimeoutMs : Nat := 2000

/-- Turns read for each one shown, so that copies are merged before the list is cut. -/
def copiesReadPerHit : Nat := 4

/-!
## A turn answers for the day it was said

A search with a query is the question of what was said, so a turn whose time
nobody sent stands apart from the days it can be asked for. This holds for the
day a memory is about (`Proxiima.Query.SearchTimeBasis.observed`); by the day of
storing every turn has one.
-/

/-- Whether a window of observed time can hold a turn. A turn sent without a time was said on no known day, so a search with a query and a window leaves it out rather than count the day it was stored. -/
def windowHoldsTurn : (ranked : Bool) → (windowed : Bool) → (timeSent : Bool) → Bool
  | true, true, false => false
  | true, true, true | true, false, true | true, false, false
  | false, true, true | false, true, false | false, false, true | false, false, false => true

/-- Without a window a search finds a turn whether or not its time was sent. -/
theorem no_window_holds_every_turn (ranked timeSent : Bool) :
    windowHoldsTurn ranked false timeSent = true := by
  cases ranked <;> cases timeSent <;> rfl

/-- Whether a turn stands after every dated one when turns are listed newest first by observed time. A search with a query puts a turn sent without a time there, as a recall does (`Proxiima.Query.standsBefore`); a listing puts it on the day it was stored. -/
def standsAfterDatedTurns : (ranked : Bool) → (timeSent : Bool) → Bool
  | true, false => true
  | true, true | false, true | false, false => false

/-- An import that sent no times never pushes a dated turn out of the newest of a search. -/
theorem an_undated_turn_ranks_below_every_dated_one :
    standsAfterDatedTurns true false = true ∧ standsAfterDatedTurns true true = false := by decide

/-- Maximum characters of each line a found turn carries of what was said around it. -/
def nextTurnLineMaxChars : Nat := 160

/-- Whether a turn a search or a recall found carries the first line of the turn after it in its conversation, in the order `Proxiima.Query.conversationPageKeys`: the next one the caller reads there, so a turn that is gone is passed over. Where the agent said it, the person's next turn after it is their reply, and its first line comes with it. An agent's turn also carries the first line of the person's last turn before it, which it replies to. A turn from another store carries the turn after it alone. -/
def showsNextTurn : (ranked : Bool) → (ownerReadable : Bool) → Bool
  | true, true => true
  | true, false | false, true | false, false => false

/-- The line is a read on from the turn, so it needs what that read needs: a turn a Goal shows from a space the caller may not read carries none. -/
theorem a_next_turn_needs_what_reading_on_needs (ranked ownerReadable : Bool) :
    showsNextTurn ranked ownerReadable = true →
      Proxiima.Query.conversationAdmitted .turn ownerReadable true = true := by
  cases ranked <;> cases ownerReadable <;> decide

/-!
## Why `spacesMax` bounds a list and not a reader

An explicit `spaces` list is a client's own enumeration, so it is bounded: the
bound caps one request's work and the list a cursor must repeat. It is not a
bound on what a reader may search. A reader can belong to any number of groups,
so no list bound holds for "every space". That selector, `all_spaces`, resolves
inside the engine from the reader's read owners, the set the reads by id use,
and the engine bounds its own per-space work with `laneConcurrency`.

Each lookup or query holds a store connection or a gateway request for its whole
duration, so without the bound a search over every space would claim as many as
the reader has spaces. The results keep their order. The bound changes how long
a search takes. What it answers changes only where providers are so slow that
some vectors do not come within the time a search waits for them.
-/

/-- The maximum number of search space selectors before deduplication. -/
def spacesMax : Nat := 16

/-- The most per-space route lookups, query embeddings and vector statements one search runs at once. A recall runs the statements of both its wordings within it, and looks up and embeds each wording as a search of its own, so that neither waits for the other. -/
def laneConcurrency : Nat := 8

/-- The maximum consumed depth of a relevance cursor. -/
def relevanceDepthMax : Nat := 5000
/-- Seconds a store keeps a search continuation plan after it was stored or last continued. -/
def continuationPlanTtlSeconds : Nat := 300
/-- Maximum search continuation plans a store keeps. -/
def continuationPlanMaxEntries : Nat := 1024
/-- Maximum bytes of search continuation plans a store keeps. -/
def continuationPlanMaxBytes : Nat := 16777216

/-- The lower endpoint of the search score interval. -/
def unitScoreFloor : Nat := 0

/-- The upper endpoint of the search score interval. -/
def unitScoreCeiling : Nat := 1

/-- The denominator offset for hybrid and federated reciprocal ranks. -/
def rankOffset : Nat := 20

/-- The default semantic weight on a ten-point scale. -/
def hybridSemanticWeightTenths : Nat := 5

/-- The fixed candidate horizon per hybrid leg. -/
def hybridWindow : Nat := 200

/-- The core projection candidate limit per statement. -/
def coreProjectionCap : Nat := 1000

/-- The non-hybrid budget multiplier before the projection cap. -/
def requestOverfetchFactor : Nat := 20

/-- The per-query cap for scanning semantic candidates. -/
def semanticScanCap : Nat := 1000

/-- The snippet budget in bytes. -/
def snippetBytes : Nat := 480

/-- The deadline in seconds on a vector index request. -/
def vectorRequestSeconds : Nat := 10

/-- The byte limit on a vector index request body. -/
def vectorBodyBytes : Nat := 33554432

/-- The minimum character count for a vector index token. -/
def vectorTokenMinChars : Nat := 32

/-- The explicit automatic lexical configuration request. -/
def lexicalAuto : String := "auto"

/-- The explicit deployment lexical configuration sentinel. -/
def lexicalDeploymentDefault : String := "@deployment"

/-- PostgreSQL text search weight classes in increasing weight order. -/
def weightClasses : List String := ["D", "C", "B", "A"]

/-- Default PostgreSQL weights by increasing class on a ten-point scale. -/
def postgresWeightTenths : List Nat := [1, 2, 4, 10]

/-- The declared relative weight of a uniformly weighted field. -/
def uniformWeight : Nat := 1

/-- The flag combination omitting normalization. -/
def normalizationNone : Nat := 0

/-- The PostgreSQL rank scaling flag. -/
def normalizationScale : Nat := 32

/-- The PostgreSQL logarithmic document length flag. -/
def normalizationLogLength : Nat := 1

/-- The decimal precision of rendered band endpoints. -/
def bandDecimalPlaces : Nat := 2

/-- The exact match band floor as a percentage. -/
def exactFloorPercent : Nat := 50

/-- The exact match band ceiling as a percentage. -/
def exactCeilingPercent : Nat := 100

/-- The rescue band floor as a percentage. -/
def rescueFloorPercent : Nat := 25

/-- The rescue band ceiling as a percentage. -/
def rescueCeilingPercent : Nat := 45

/-- How many of a query's words weigh a rescue match in relevance order. The rarer a word is among the rescue matches, the more it counts; a word after these selects a memory and adds nothing to its score. -/
def rescueWordsMax : Nat := 32

/-- The flat substring score as a percentage. -/
def substringPercent : Nat := 25

/-- The minimum admitted HNSW search breadth. -/
def hnswEfSearchMin : Nat := 1

/-- The maximum admitted HNSW search breadth. -/
def hnswEfSearchMax : Nat := 1000

/-- The minimum admitted HNSW iterative scan tuple cap. -/
def hnswScanTuplesMin : Nat := 1

/-- What a candidate source can conclude about the search window. -/
inductive CandidateBound where
  | complete
  | bounded
  | unknown
  deriving DecidableEq

/-- Any known cap dominates, and exhaustion needs confirmation from every leg. -/
def combineBounds : CandidateBound → CandidateBound → CandidateBound
  | .complete, .complete => .complete
  | .bounded, .complete | .bounded, .bounded | .bounded, .unknown
  | .complete, .bounded | .unknown, .bounded => .bounded
  | .complete, .unknown | .unknown, .complete | .unknown, .unknown => .unknown

/-- Comparison outcomes for a pair of ranked hits. -/
inductive RankComparison where
  | lt
  | eq
  | gt
  deriving DecidableEq

/-- Compare federated scores first, then list position, then source rank. -/
def storeHitOrder : RankComparison → RankComparison → RankComparison → RankComparison
  | .lt, .lt, .lt
  | .lt, .lt, .eq
  | .lt, .lt, .gt
  | .lt, .eq, .lt
  | .lt, .eq, .eq
  | .lt, .eq, .gt
  | .lt, .gt, .lt
  | .lt, .gt, .eq
  | .lt, .gt, .gt
  | .eq, .lt, .lt
  | .eq, .lt, .eq
  | .eq, .lt, .gt
  | .eq, .eq, .lt => .lt
  | .eq, .eq, .eq => .eq
  | .eq, .eq, .gt
  | .eq, .gt, .lt
  | .eq, .gt, .eq
  | .eq, .gt, .gt
  | .gt, .lt, .lt
  | .gt, .lt, .eq
  | .gt, .lt, .gt
  | .gt, .eq, .lt
  | .gt, .eq, .eq
  | .gt, .eq, .gt
  | .gt, .gt, .lt
  | .gt, .gt, .eq
  | .gt, .gt, .gt => .gt

/-- Keep a distinct edge when at least one endpoint survives the merged page. -/
def neighborEdgeEligible : (sourceSurvives : Bool) → (targetSurvives : Bool) → (duplicate : Bool) → Bool
  | true, true, false | true, false, false | false, true, false => true
  | true, true, true | true, false, true | false, true, true
  | false, false, true | false, false, false => false

/-- The requested ranking mode and the effective mode on an owner lane. -/
inductive SearchMode where
  | lexical
  | semantic
  | hybrid
  deriving DecidableEq

/-- Search proceeds on a ready lane, or degrades or refuses an unavailable semantic leg. -/
inductive LaneRoute where
  | lexical
  | semantic
  | hybrid
  | degradedLexical
  | refuse
  deriving DecidableEq

/-- Hybrid falls back to lexical, while explicitly semantic search requires a ready vector leg. -/
def laneRoute : SearchMode → (semanticReady : Bool) → LaneRoute
  | .lexical, true | .lexical, false => .lexical
  | .semantic, true => .semantic
  | .semantic, false => .refuse
  | .hybrid, true => .hybrid
  | .hybrid, false => .degradedLexical

/-- What a semantic search does with a covered space that has no usable embedding route. -/
inductive UnroutedSpace where
  | leaveOut
  | refuse
  deriving DecidableEq

/-- A search over every readable space leaves out, and names, a space it cannot search by vector while another space is searched; a named space is refused, and so is a search whose every covered space would be left out; a refusal names every space it could not search, and so does the refusal of a search that left spaces out and then met its provider's failure on the query. -/
def unroutedSemanticSpace : (everyReadableSpace : Bool) → (anotherSpaceSearched : Bool) → UnroutedSpace
  | true, true => .leaveOut
  | true, false | false, true | false, false => .refuse

/-- A supplied fusion weight follows only an effective hybrid search. -/
def keepSemanticWeight : SearchMode → (supplied : Bool) → Bool
  | .hybrid, true => true
  | .hybrid, false | .lexical, true | .lexical, false
  | .semantic, true | .semantic, false => false

/-- The order of choosing candidates and presenting their snippet on a result page. -/
inductive CandidateStage where
  | restrictToAdmissible
  | boundRankedWindow
  | admitVisibleMemory
  | selectPage
  | hydrateSnippet
  deriving DecidableEq

/-- Restrict lexical and vector candidates before spending the ranked window. The store still admits visible Memories, or Goals where a search asks for them, before paging. -/
def candidateStages : List CandidateStage :=
  [.restrictToAdmissible, .boundRankedWindow, .admitVisibleMemory, .selectPage, .hydrateSnippet]

/-- A vector's schema relative to the participating projections. An older host index may lack a schema label. -/
inductive VectorSchema where
  | participating
  | excluded
  | unknown
  deriving DecidableEq

/-- Before limiting the nearest, discard known schema or kind mismatches. A search ranks memories, of any layer or of one, or Goals: an entry of the other is a kind mismatch, and every entry says which of the two it is. Missing labels leave the decision to store admission. -/
def vectorSchemaEligible : (kindEligible : Bool) → VectorSchema → Bool
  | true, .participating | true, .unknown => true
  | true, .excluded | false, .participating | false, .unknown | false, .excluded => false

/-- Excluded schemas never spend a vector slot, even when the kind matches. -/
theorem excluded_schema_never_ranked (kindEligible : Bool) :
    vectorSchemaEligible kindEligible .excluded = false := by
  cases kindEligible <;> decide

/-- How the statement for the memories sees the turns' schema. -/
def turnVector : Proxiima.Query.TurnPlace → VectorSchema
  | .memories => .participating
  | .conversations | .absent => .excluded

/-- Turns that stand apart spend no candidate place of the memories, so the number of stored turns cannot move a note. -/
theorem ranked_turn_spends_no_candidate (kindEligible admitted continuation : Bool) :
    vectorSchemaEligible kindEligible (turnVector (Proxiima.Query.turnPlace true false admitted continuation)) = false := by
  cases kindEligible <;> cases admitted <;> cases continuation <;> decide

/-- An unlabelled vector cannot bypass a known kind mismatch. -/
theorem excluded_kind_never_ranked (schema : VectorSchema) :
    vectorSchemaEligible false schema = false := by
  cases schema <;> decide

/-- The fields determining whether a ranked projection participates in the shared search. -/
inductive ProjectionRequirement where
  | rendererBands
  | comparableScale
  | matchesRequestedKind
  | matchesRequestedSchema
  | supportsRequestedTags
  deriving DecidableEq

/-- An unscoped search still requires the renderer's comparable bands and narrows only by supplied filters. -/
def projectionRequirements : List ProjectionRequirement :=
  [.comparableScale, .rendererBands, .matchesRequestedKind, .matchesRequestedSchema, .supportsRequestedTags]

/-- The properties a shared lexical statement renders once for its spiice. -/
inductive RenderProperty where
  | language
  | bands
  | rankWeights
  deriving DecidableEq

/-- All projected schemas sharing the renderer agree on language, score windows and rank weights. -/
def uniformProperties : List RenderProperty := [.language, .bands, .rankWeights]

/-- Rank windows known to the shared projection renderer. -/
inductive CoreBand where
  | exact
  | rescue
  | substring
  deriving DecidableEq

/-- The shared renderer resolves exact, rescue and substring windows by name. -/
def requiredBands : List CoreBand := [.exact, .rescue, .substring]

/-- Lexical configuration policy for a projected row. -/
inductive LanguagePolicy where
  | perRow
  | pinned
  | pinnedUnion
  deriving DecidableEq

/-- Which configuration a lexical projection stamps. -/
inductive LanguageStamp where
  | rowConfig
  | pinnedConfig
  | firstPinnedConfig
  deriving DecidableEq

/-- Use the row's language, the pinned configuration, or the first member of a pinned union. -/
def languageStamp : LanguagePolicy → LanguageStamp
  | .perRow => .rowConfig
  | .pinned => .pinnedConfig
  | .pinnedUnion => .firstPinnedConfig

/-- A substring leg is used only when the schema opted in and returned no ranked hits. -/
def usesSubstring : (declared : Bool) → (rankedHit : Bool) → Bool
  | true, false => true
  | true, true | false, true | false, false => false

/-- The evidence that tells relevance paging how to merge the selected lanes. -/
inductive RelevanceLanes where
  | single
  | equalScale
  | unequalScale
  deriving DecidableEq

/-- The ordering space that also defines the continuation. -/
inductive RelevanceOrder where
  | score
  | perLaneRank
  deriving DecidableEq

/-- Compare scores on one scale and interleave ranks across unequal scales. -/
def relevanceOrder : RelevanceLanes → RelevanceOrder
  | .single | .equalScale => .score
  | .unequalScale => .perLaneRank

/-- What owner lanes agree on to share one search statement and its query embedding. -/
inductive StatementKey where
  | effectiveMode
  | embeddingSpace
  /-- The instruction the query is rendered in before it is embedded. -/
  | queryWording
  /-- The returned query vector itself, so one owner's vector is never substituted for another's. -/
  | queryVector
  deriving DecidableEq

/-- Owners share one statement when their lanes agree on the effective mode, the space, the query wording and the returned query vector; each statement is one lane of `relevanceOrder`. -/
def statementKeys : List StatementKey := [.effectiveMode, .embeddingSpace, .queryWording, .queryVector]

/-- Ordered keys carried by a relevance continuation. -/
inductive RelevanceKey where
  | scoreBits
  | admissionId
  | consumedDepth
  deriving DecidableEq

/-- Preserve the last emitted score exactly with its admission ID and consumed depth. -/
def relevanceCursorKeys : List RelevanceKey := [.scoreBits, .admissionId, .consumedDepth]

/-- The fields used to advance the index's entry scan. -/
inductive VectorKeyField where
  | entityId
  | model
  | dimension
  deriving DecidableEq

/-- Page vector entries strictly after entity ID, model and dimension. -/
def vectorEntryKeys : List VectorKeyField := [.entityId, .model, .dimension]

/-- A request that reaches the vector HTTP boundary. -/
inductive VectorOperation where
  | put
  | delete
  | owner
  | head
  | nearest
  | entries
  deriving DecidableEq

/-- The typed POST operations exposed by the vector index router. -/
def vectorOperations : List VectorOperation := [.put, .delete, .owner, .head, .nearest, .entries]

/-- The branch that prices an index HTTP result. -/
inductive VectorHttpResult where
  | refused
  | unavailable
  | unknownStore
  deriving DecidableEq

/-- Dispatch distinguishes input or index refusal, backend unavailability and unknown stores. -/
def vectorErrorStatus : VectorHttpResult → Nat
  | .refused => 400
  | .unavailable => 503
  | .unknownStore => 404

/-- How an incoming generation or revision compares with the value the index holds for its key. -/
inductive Compared where
  | older | same | newer
  deriving DecidableEq

/-- A put lands only with a generation newer than the key's floor: its stored generation and its delete fence. -/
def putLands : Compared → Bool
  | .newer => true
  | .same | .older => false

/-- A fenced delete removes a stored entry whose generation is not newer than the fence. -/
def deleteRemoves : (storedVsFence : Compared) → Bool
  | .older | .same => true
  | .newer => false

/-- An owner or head update lands only on the exact stored generation, with a revision newer than that field's own stored revision. -/
def metadataLands : (target : Compared) → (revision : Compared) → Bool
  | .same, .newer => true
  | .same, .same | .same, .older
  | .older, .older | .older, .same | .older, .newer
  | .newer, .older | .newer, .same | .newer, .newer => false

/-- An owner or head update aimed at another generation never lands, whatever its revision. -/
theorem metadata_needs_the_exact_generation (revision : Compared) :
    metadataLands .older revision = false ∧ metadataLands .newer revision = false := by
  cases revision <;> decide

/-- The `unsent_indices` a refused `/put` body carries, measured against its request's entries. -/
inductive UnsentIndices where
  | absent | inRange | outOfRange
  deriving DecidableEq

/-- Which entries of a refused `/put` request the client treats as never dispatched. -/
inductive UnsentReading where
  | every
  | listed
  /-- None: every entry keeps its fenced delete cleanup. -/
  | uncertain
  deriving DecidableEq

/-- `all_unsent` alone marks every entry and in-range indices alone mark theirs; both together or an index out of range leave the request uncertain. -/
def putUnsentReading : (allUnsent : Bool) → UnsentIndices → UnsentReading
  | true, .absent => .every
  | false, .inRange => .listed
  | true, .inRange | true, .outOfRange | false, .absent | false, .outOfRange => .uncertain

/-- Default ranking mode when the search request omits it. -/
def defaultMode : SearchMode := .hybrid

/-- Warn a spiice caller when a nonempty hybrid page has no positive semantic score. -/
def warnsOnLexicalDegradation : SearchMode → (noRows : Bool) → (hasPositiveSemanticScore : Bool) → Bool
  | .hybrid, false, false => true
  | .hybrid, true, true | .hybrid, true, false | .hybrid, false, true
  | .lexical, true, true | .lexical, true, false | .lexical, false, true | .lexical, false, false
  | .semantic, true, true | .semantic, true, false | .semantic, false, true | .semantic, false, false => false

/-- Search tag processing stages. -/
inductive TagFilterStage where
  | capRawList
  | trim
  | foldAscii
  | discardBlank
  | sort
  | deduplicate
  deriving DecidableEq

/-- Bound raw filters before normalizing them to distinct nonblank exact tags. -/
def tagFilterStages : List TagFilterStage := [.capRawList, .trim, .foldAscii, .discardBlank, .sort, .deduplicate]

/-- The steps that turn admitted hybrid hits into a page. -/
inductive HybridStage where
  | floorEachLeg
  | rankEachLeg
  | sumWeightedReciprocals
  | pageFusedResults
  deriving DecidableEq

/-- Apply each leg's raw floor before reciprocal ranking and then page the weighted sum. -/
def hybridStages : List HybridStage := [.floorEachLeg, .rankEachLeg, .sumWeightedReciprocals, .pageFusedResults]

/-- Ranked search can retain a fixed horizon, widen with cursor depth or push the keyset into the candidate scan. -/
inductive CandidateHorizon where
  | fixed
  | depthPlusPage
  | recencyKeyset
  deriving DecidableEq

/-- The effective mode determines which candidates can be sought before ranking. -/
def candidateHorizon : SearchMode → (recency : Bool) → CandidateHorizon
  | .hybrid, true | .hybrid, false | .semantic, true => .fixed
  | .lexical, true => .recencyKeyset
  | .lexical, false | .semantic, false => .depthPlusPage

/-- Only lexical search can seek by time before choosing candidates. -/
theorem recency_horizon (mode : SearchMode) :
    candidateHorizon mode true = .fixed ↔ mode ≠ .lexical := by
  cases mode <;> decide

/-- The lexical forms of pgvector's iterative index scan. -/
inductive IterativeScan where
  | off
  | strictOrder
  | relaxedOrder
  deriving DecidableEq

/-- The GUCs that a semantic search over the store's own pgvector index sets locally for its transaction. -/
inductive HnswSetting where
  | searchBreadth
  | iterativeScan
  | scanTupleCap
  deriving DecidableEq

/-- Enabled iterative scans set the tuple cap in addition to the scan mode and breadth. -/
def hnswSettings : IterativeScan → List HnswSetting
  | .off => [.searchBreadth, .iterativeScan]
  | .strictOrder | .relaxedOrder => [.searchBreadth, .iterativeScan, .scanTupleCap]

/-- Default HNSW search breadth. -/
def hnswDefaultBreadth : Nat := 100

/-- Default tuple limit for iterative HNSW scans. -/
def hnswDefaultTupleCap : Nat := 20000

/-- Index bounds distinguish a capped chunk scan from a proof of Memory exhaustion. -/
def chunkCandidateBound : (empty : Bool) → (reachedCap : Bool) → CandidateBound
  | true, true | true, false => .complete
  | false, true => .bounded
  | false, false => .unknown

/-- The HTTP response carries hits without the source's completeness claim. -/
def httpCandidateBound : CandidateBound := .unknown

/-- Accept a comparable band with ordered endpoints both inside the score interval. -/
def admitComparableBand : (floorInRange : Bool) → (ceilingInRange : Bool) → (ordered : Bool) → Bool
  | true, true, true => true
  | true, true, false | true, false, true | true, false, false
  | false, true, true | false, true, false | false, false, true | false, false, false => false

/-- Shape of a lexical declaration at freeze. -/
inductive LanguageDeclaration where
  | pinned
  | emptyUnion
  | nonemptyUnion
  | emittedColumn
  | otherColumn
  deriving DecidableEq

/-- A pinned union needs a first member and a per-row policy needs the emitted column. -/
def admitLanguagePolicy : LanguageDeclaration → Bool
  | .pinned | .nonemptyUnion | .emittedColumn => true
  | .emptyUnion | .otherColumn => false

/-- Unique candidate IDs a spiice passes to the Query authority path in one request. -/
def authorizedCandidateMax : Nat := 2000

/-- The request classes at lexical configuration resolution. -/
inductive LexicalRequest where
  | omitted
  | reliableDetection
  | unreliableDetection
  | recognizedLanguage
  | plausibleConfig
  | malformed
  deriving DecidableEq

/-- What the lexical resolver hands to admission. -/
inductive LexicalResolution where
  | deployment
  | detectedConfig
  | languageConfig
  | explicitConfig
  | refusal
  deriving DecidableEq

/-- Resolve detection and language codes, defer a plausible explicit name to the catalog and refuse malformed input. -/
def lexicalResolution : LexicalRequest → LexicalResolution
  | .omitted | .unreliableDetection => .deployment
  | .reliableDetection => .detectedConfig
  | .recognizedLanguage => .languageConfig
  | .plausibleConfig => .explicitConfig
  | .malformed => .refusal

/-- The retirement routine may remove a non-default configuration without references. -/
def retireConfiguration : (isDefault : Bool) → (referenced : Bool) → Bool
  | false, false => true
  | true, false | true, true | false, true => false

end Proxiima.Search
