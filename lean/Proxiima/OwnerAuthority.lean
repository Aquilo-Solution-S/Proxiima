import Proxiima.Identity
import Proxiima.Memory

/-! # Owner authority -/

namespace Proxiima.OwnerAuthority

/-- The highest memory kind a role can read or write. -/
inductive AccessCeiling where
  | none | fact | abstraction | perspective
  deriving DecidableEq

/-- The ordinal of a ceiling, with zero covering no memory. -/
def AccessCeiling.rank : AccessCeiling → Nat
  | .none => 0
  | .fact => 1
  | .abstraction => 2
  | .perspective => 3

/-- The lowest ceiling covering each of the three memory kinds. -/
def coveringCeiling : Proxiima.Memory.Kind → AccessCeiling
  | .Fact => .fact
  | .Abstraction => .abstraction
  | .Perspective => .perspective

/-- A direction-specific ceiling covers the selected memory kind and every lower kind. -/
def covers : AccessCeiling → Proxiima.Memory.Kind → Bool
  | .perspective, .Fact | .perspective, .Abstraction | .perspective, .Perspective
  | .abstraction, .Fact | .abstraction, .Abstraction | .fact, .Fact => true
  | .none, .Fact | .none, .Abstraction | .none, .Perspective
  | .fact, .Abstraction | .fact, .Perspective | .abstraction, .Perspective => false

/-- Goal access is independent of memory access. -/
inductive GoalAccess where
  | none | reads | works
  deriving DecidableEq

/-- The ordering used to cap or join Goal access. -/
def GoalAccess.rank : GoalAccess → Nat
  | .none => 0
  | .reads => 1
  | .works => 2

/-- An owner role with Goal access reads the owner's Goals. -/
def GoalAccess.canRead : GoalAccess → Bool
  | .none => false
  | .reads | .works => true

/-- Only the work capability admits owner Goal work. -/
def GoalAccess.canWork : GoalAccess → Bool
  | .none | .reads => false
  | .works => true

/-- An owner role cannot write above its read ceiling. -/
def ceilingAdmitted : (read write : AccessCeiling) → Bool
  | .none, .none | .fact, .none | .fact, .fact
  | .abstraction, .none | .abstraction, .fact | .abstraction, .abstraction
  | .perspective, .none | .perspective, .fact | .perspective, .abstraction
  | .perspective, .perspective => true
  | .none, .fact | .none, .abstraction | .none, .perspective
  | .fact, .abstraction | .fact, .perspective | .abstraction, .perspective => false

/-- The role's memory ceilings, Goal access and independent administration and management bits. -/
structure RolePreset where
  read : AccessCeiling
  write : AccessCeiling
  goals : GoalAccess
  administers : Bool
  manages : Bool
  ok : ceilingAdmitted read write = true

/-- The names accepted for direct membership relations. -/
inductive Relation where
  | admin | editor | viewer | ingest
  deriving DecidableEq

/-- The lowercase storage label of a membership relation. -/
def relationLabel : Relation → String
  | .admin => "admin"
  | .editor => "editor"
  | .viewer => "viewer"
  | .ingest => "ingest"

/-- Whether member-add supplies a relation. -/
inductive MemberAddRelation where
  | omitted
  | supplied (relation : Relation)
  deriving DecidableEq

/-- Member-add uses the supplied relation and defaults an omitted relation to Viewer. -/
def memberAddRelation : MemberAddRelation → Relation
  | .omitted => .viewer
  | .supplied .admin => .admin
  | .supplied .editor => .editor
  | .supplied .viewer => .viewer
  | .supplied .ingest => .ingest

/-- How a personal role or one of the group presets is acquired. -/
inductive Preset where
  | personal
  | member (relation : Relation)
  deriving DecidableEq

/-- The derived personal role and the available group membership presets. -/
def rolePresets : Preset → RolePreset
  | .personal => ⟨.perspective, .perspective, .works, true, false, rfl⟩
  | .member .admin => ⟨.perspective, .perspective, .works, true, true, rfl⟩
  | .member .editor => ⟨.perspective, .perspective, .works, false, false, rfl⟩
  | .member .viewer => ⟨.perspective, .none, .works, false, false, rfl⟩
  | .member .ingest => ⟨.fact, .fact, .none, false, false, rfl⟩

/-- The key selecting the session's current memory space. -/
def currentSpaceKey : String := "current"

/-- A space key labels the actual row owner, with the current key reserved for the session's bound owner. -/
inductive SpaceKey where
  | current
  | ownerUuid
  deriving DecidableEq

/-- Write selection resolves the space and narrows to its owner before the concrete verb checks its own authority. -/
inductive SpaceWriteStep where
  | resolve
  | narrow
  | authorizeVerb
  deriving DecidableEq

/-- The admission order of a write into a selected space. -/
def spaceWriteOrder : List SpaceWriteStep := [.resolve, .narrow, .authorizeVerb]

/-- Whom a request acts for, as its verified credential and the owner registry say. -/
inductive ActsFor where
  /-- A person's own sign-in, a delegated one and a runner's act for their principal. -/
  | principal
  | forwardedPerson
  | forwardedGroup
  deriving DecidableEq

/-- The space a request may call the caller's own. -/
inductive OwnSpace where
  | ofPrincipal
  | ofForwardedPerson
  | none
  deriving DecidableEq

/-- The caller's own space: the personal space of the person the request acts for, where the request has a role there. In a forwarded request its `owner` says whose space it is, not the writer it names in `by`. -/
def ownSpace : ActsFor → (inScope : Bool) → OwnSpace
  | .principal, true => .ofPrincipal
  | .forwardedPerson, true => .ofForwardedPerson
  | .principal, false | .forwardedPerson, false
  | .forwardedGroup, true | .forwardedGroup, false => .none

/-- Whether a request may write to the caller's own space. A tool that writes there is listed, taught and run exactly then. -/
def writesOwnSpace : OwnSpace → (writesFacts : Bool) → Bool
  | .ofPrincipal, true | .ofForwardedPerson, true => true
  | .ofPrincipal, false | .ofForwardedPerson, false | .none, true | .none, false => false

/-- A forwarded request never reaches the space of the forwarder. -/
theorem a_forwarders_space_is_never_the_callers (acts : ActsFor) (inScope : Bool) :
    ownSpace acts inScope = .ofPrincipal → acts = .principal := by
  cases acts <;> cases inScope <;> decide

/-- A request for a group has no own space, and neither has a sign-in confined to a group, although its principal is a person. So neither writes to one. -/
theorem a_request_for_a_group_has_no_own_space (acts : ActsFor) (inScope writesFacts : Bool)
    (group : acts = .forwardedGroup ∨ inScope = false) :
    writesOwnSpace (ownSpace acts inScope) writesFacts = false := by
  cases acts <;> cases inScope <;> cases writesFacts <;> simp_all [ownSpace, writesOwnSpace]

/-- A stored owner reference is classified by the owner registry. -/
inductive OwnerKind where
  | personal | group
  deriving DecidableEq

/-- Ordinary admission registers unknown owners as personal, and groups require explicit registration. -/
inductive Registration where
  | admit
  | createGroup
  deriving DecidableEq

/-- The registration state of an owner ID. -/
inductive RegistrationState where
  | unregistered
  | registered (kind : OwnerKind)
  deriving DecidableEq

/-- The first owner registration fixes the kind. Explicit group creation refuses a personal ID. -/
def registerOwner : RegistrationState → Registration → Option OwnerKind
  | .unregistered, .admit | .registered .personal, .admit => some .personal
  | .unregistered, .createGroup | .registered .group, .admit
  | .registered .group, .createGroup => some .group
  | .registered .personal, .createGroup => none

/-- What a forwarding credential says its owner is. -/
inductive ClaimedKind where
  | person
  | group
  /-- The credential names the owner's id alone. -/
  | unstated
  deriving DecidableEq

/-- What a forwarded call registers before it is bound to its owner. An owner the store holds is what the store holds them as, whatever the credential says. An owner it does not hold is registered as what the credential says, so a new person or group needs no visit of their own first. An owner nobody describes is not registered, and the call is refused. -/
def forwardedRegistration : RegistrationState → ClaimedKind → Option Registration
  | .unregistered, .person => some .admit
  | .unregistered, .group => some .createGroup
  | .unregistered, .unstated
  | .registered .personal, .person | .registered .personal, .group
  | .registered .personal, .unstated
  | .registered .group, .person | .registered .group, .group
  | .registered .group, .unstated => none

/-- A forwarded call registers a new owner as exactly what its credential says. -/
theorem a_new_owner_is_registered_as_the_credential_says :
    (∃ registration, forwardedRegistration .unregistered .person = some registration
        ∧ registerOwner .unregistered registration = some .personal)
      ∧ (∃ registration, forwardedRegistration .unregistered .group = some registration
        ∧ registerOwner .unregistered registration = some .group) :=
  ⟨⟨_, rfl, rfl⟩, ⟨_, rfl, rfl⟩⟩

/-- A credential never changes what a registered owner is: the call registers nothing. -/
theorem a_credential_never_changes_a_registered_owner (kind : OwnerKind) (claim : ClaimedKind) :
    forwardedRegistration (.registered kind) claim = none := by
  cases kind <;> cases claim <;> rfl

/-- The invariants checked when an edge is written to the group forest. -/
inductive GroupForestInvariant where
  /-- A subgroup has at most one parent. -/
  | singleParent
  /-- A group cannot contain itself. -/
  | distinctEndpoints
  /-- A parent cannot be a descendant of its own child. -/
  | acyclic
  deriving DecidableEq

/-- The invariants of a group containment edge. -/
def groupForest : List GroupForestInvariant := [.singleParent, .distinctEndpoints, .acyclic]

/-- Authorization facts obtained without changing the caller's transaction or treating the facts as permits. -/
inductive AuthorityFact where
  | currentPersonRole
  | directRelations
  | registeredOwnerKind
  | containment
  deriving DecidableEq

/-- An authority session fences the declared targets before returning role, registry and topology facts. -/
def authorityFacts : List AuthorityFact :=
  [.currentPersonRole, .directRelations, .registeredOwnerKind, .containment]

/-- The steps that protect a declared membership authority footprint in a caller-owned read-committed transaction. -/
inductive AuthorityFenceStep where
  | lockGroupTrees
  /-- Verify that the captured roots still match after locking the trees. -/
  | verifyRoots
  | lockOwnerKinds
  | lockPersonProjections
  /-- Re-read direct groups and refuse any root outside the locked footprint. -/
  | verifyDirectGroupRoots
  deriving DecidableEq

/-- Membership authority fence steps, in order. -/
def authorityFenceOrder : List AuthorityFenceStep :=
  [.lockGroupTrees, .verifyRoots, .lockOwnerKinds, .lockPersonProjections, .verifyDirectGroupRoots]

/-- The closed effects of group membership administration. -/
inductive MembershipChange where
  /-- Host-only bootstrap with an atomic refusal when an Admin already exists. -/
  | bootstrapFirstAdmin
  /-- Insert the requested person relation or attach a subgroup under its cap. -/
  | add
  /-- Remove all direct relations for the member. -/
  | removeAll
  /-- Remove only the named relation, succeeding on absence. -/
  | removeOne
  /-- Require the old relation and run remove then add vetoes before replacing it atomically. -/
  | replace
  deriving DecidableEq

/-- The role gates for a membership change once the member kind is resolved. -/
inductive MembershipConsent where
  | hostBootstrap
  | parent
  /-- Administration and management on the parent, and management on the subgroup. -/
  | bothGroups
  /-- Administration and management on the selected endpoint, with the parent tried first. -/
  | eitherGroup
  deriving DecidableEq

/-- Adding or changing a group edge needs both groups. Detaching needs either group, and person edits need the parent. -/
def membershipConsent : MembershipChange → OwnerKind → MembershipConsent
  | .bootstrapFirstAdmin, .personal | .bootstrapFirstAdmin, .group => .hostBootstrap
  | .add, .group | .replace, .group => .bothGroups
  | .removeOne, .group | .removeAll, .group => .eitherGroup
  | .add, .personal | .replace, .personal | .removeOne, .personal | .removeAll, .personal => .parent

/-- An engine membership removal or replacement preserves a previously managed group. -/
def preservesManager : (hadManager hasManager : Bool) → Bool
  | true, false => false
  | false, false | false, true | true, true => true

/-- The components of a member-page cursor. -/
inductive MemberPageKey where
  | memberId
  | relation
  deriving DecidableEq

/-- The ordered key of a member page. -/
def memberPageOrder : List MemberPageKey := [.memberId, .relation]

/-- A resolved owner gate checks the effect before running ordered host vetoes and observing the decision. -/
inductive OwnerGateStep where
  | resolve
  | checkEffect
  | hostVeto
  | observe
  deriving DecidableEq

/-- Owner gate steps, in order. -/
def ownerGateOrder : List OwnerGateStep := [.resolve, .checkEffect, .hostVeto, .observe]

/-- The request paths with different owner Goal-work requirements. -/
inductive GoalWorkPath where
  | hostBearer
  | delegated
  | system
  deriving DecidableEq

/-- Goal work requires its own capability, with administration also required for delegated and system work. -/
def goalWorkAdmitted : GoalWorkPath → (works administers : Bool) → Bool
  | .hostBearer, true, true | .hostBearer, true, false
  | .delegated, true, true | .system, true, true => true
  | .hostBearer, false, true | .hostBearer, false, false
  | .delegated, false, true | .delegated, false, false
  | .system, false, true | .system, false, false
  | .delegated, true, false | .system, true, false => false

/-- Whether a role that works an owner's Goals forgets and restores them. The Facts that tell of a Goal go and come back with it, so the role also writes the owner's Facts. The request path is asked by `goalWorkAdmitted`. -/
def goalForgetAdmitted : (write : AccessCeiling) → (works : Bool) → Bool
  | .fact, true | .abstraction, true | .perspective, true => true
  | .none, true
  | .none, false | .fact, false | .abstraction, false | .perspective, false => false

/-- An editor of a group forgets its closed Goals, and a viewer works them and forgets none. -/
theorem an_editor_forgets_a_goal_and_a_viewer_does_not :
    goalForgetAdmitted (rolePresets (.member .editor)).write (rolePresets (.member .editor)).goals.canWork = true ∧
      (rolePresets (.member .viewer)).goals.canWork = true ∧
      goalForgetAdmitted (rolePresets (.member .viewer)).write (rolePresets (.member .viewer)).goals.canWork = false := by
  decide

/-- Owner lists put the subject's owner first and then sort by owner ID. -/
inductive OwnerListKey where
  | personalFirst
  | ownerId
  deriving DecidableEq

/-- Ordering across read, write and Goal owner lists. -/
def ownerListOrder : List OwnerListKey := [.personalFirst, .ownerId]

/-- The endpoint whose role gives consent to an owner transfer. -/
inductive TransferEndpoint where
  | source
  | destination
  deriving DecidableEq

/-- The source of the role offered for transfer consent. -/
inductive TransferRoleSource where
  | personalRole
  | groupRole
  deriving DecidableEq

/-- Consent needed at one endpoint of an owner transfer. -/
inductive TransferConsent where
  | administer
  | administerAndManage
  | refuse
  deriving DecidableEq

/-- A source administers and group endpoints must also manage. Receiving consent requires the group role. -/
def transferConsent : TransferEndpoint → TransferRoleSource → TransferConsent
  | .source, .personalRole => .administer
  | .source, .groupRole | .destination, .groupRole => .administerAndManage
  | .destination, .personalRole => .refuse

/-- Request authority considered when a transfer looks up destination consent. -/
inductive DestinationAuthority where
  | rolePresent
  | eligibleSubjectWithoutRole
  /-- Delegated and verified forwarded requests cannot use stored destination membership. -/
  | ineligibleSubjectWithoutRole
  deriving DecidableEq

/-- The role route used for destination consent. -/
inductive DestinationRoute where
  | requestRole
  | storedMembership
  | refuse
  deriving DecidableEq

/-- Stored membership supplies destination consent only for an eligible subject whose request carries no destination role. -/
def destinationRoute : DestinationAuthority → DestinationRoute
  | .rolePresent => .requestRole
  | .eligibleSubjectWithoutRole => .storedMembership
  | .ineligibleSubjectWithoutRole => .refuse

/-- Where the role a write was admitted on comes from. -/
inductive WriteRoleSource where
  /-- The subject's own personal space. -/
  | personalSpace
  /-- A direct bearer's role on a Group, from the subject's stored membership. -/
  | bearerMembership
  /-- A redeemed delegation's role on a Group: its issuer's stored membership met with the grant's ceiling. -/
  | delegatedMembership
  /-- A verified forwarded owner's or a system context's role, which no stored membership supplies. -/
  | forwardedOrSystem
  deriving DecidableEq

/-- A role held through stored Group membership is read again under the membership fences in the transaction that commits the write; the write commits only if the stored role, met with the sealed one, still gives what the write needs. A transfer reads its Group destination's receiving consent the same way. -/
def recheckedAtCommit : WriteRoleSource → Bool
  | .bearerMembership | .delegatedMembership => true
  | .personalSpace | .forwardedOrSystem => false

/-- Every role a membership removal can take away is read again at commit, the delegated one included. -/
theorem membership_roles_rechecked (source : WriteRoleSource)
    (fromMembership : source = .bearerMembership ∨ source = .delegatedMembership) :
    recheckedAtCommit source = true := by
  rcases fromMembership with rfl | rfl <;> rfl

/-- A memory transfer may reach these admission checks in order. -/
inductive TransferStep where
  | checkEntityKind
  | refuseOwnPersonalDestination
  /-- Find the source among the caller's readable owners, including a selected forgotten version. -/
  | findVisibleSource
  | authorizeSource
  | authorizeDestination
  | checkSchema
  | refuseSameOwner
  | applyVetoes
  | resolveDestinationEmbeddings
  /-- Ensure the destination owner row and move the series in the same transaction. -/
  | moveSeries
  /-- In the same transaction, blank the sentences of a decision that leaves a personal space (`Proxiima.Decisions.afterMove`). -/
  | withholdSentences
  /-- Re-read the caller's stored Group roles on both endpoints under the membership fences before commit (`recheckedAtCommit`). -/
  | recheckCurrentRoles
  deriving DecidableEq

/-- Owner transfer admission steps, in order. -/
def transferOrder : List TransferStep :=
  [.checkEntityKind, .refuseOwnPersonalDestination, .findVisibleSource, .authorizeSource, .authorizeDestination,
   .checkSchema, .refuseSameOwner, .applyVetoes, .resolveDestinationEmbeddings, .moveSeries,
   .withholdSentences, .recheckCurrentRoles]

/-- The Memory series eligibility checked by transfer admission. -/
inductive TransferClass where
  | schemaRefuses
  | linkedToGoal
  | eligibleMemory
  deriving DecidableEq

/-- A Memory series with Goal causality or a refusal in its schema cannot transfer. -/
def transferAdmitted : TransferClass → Bool
  | .eligibleMemory => true
  | .schemaRefuses | .linkedToGoal => false

/-- The storage checks that keep a captured transfer bound to its original series. -/
inductive TransferFence where
  | lockBothOwners
  | lockSeriesVersions
  | requireSelectedVersion
  | compareHeadOwner
  deriving DecidableEq

/-- A stale capture cannot transfer a replacement series at the same handle. -/
def capturedTransfer : List TransferFence :=
  [.lockBothOwners, .lockSeriesVersions, .requireSelectedVersion, .compareHeadOwner]

/-- Whether a request may share a decision with a group or give the group a sentence, and is shown a preview of that. It takes the person's own role in two spaces. A forwarded request carries a role in one and no memberships, and a confined one may use one alone. -/
def handsOver : ActsFor → (confined : Bool) → Bool
  | .principal, false => true
  | .principal, true | .forwardedPerson, false | .forwardedPerson, true
  | .forwardedGroup, false | .forwardedGroup, true => false

/-- Nobody hands anything over for somebody else, and a sign-in confined to one space hands nothing out of it. -/
theorem only_a_persons_own_sign_in_hands_over (acts : ActsFor) (confined : Bool) :
    handsOver acts confined = true ↔ acts = .principal ∧ confined = false := by
  cases acts <;> cases confined <;> decide

/-- Whether a space takes a decision its writer shares, by the write ceiling the writer has there. The writer needs no administration, and the decision comes from their own space. -/
def shareConsent : OwnerKind → AccessCeiling → Bool
  | .group, .perspective => true
  | .group, .none | .group, .fact | .group, .abstraction
  | .personal, .none | .personal, .fact | .personal, .abstraction | .personal, .perspective => false

/-- A member who writes in a group hands it a decision, and a member who only reads there does not. -/
theorem an_editor_shares_and_a_viewer_does_not :
    shareConsent .group (rolePresets (.member .editor)).write = true ∧
      shareConsent .group (rolePresets (.member .viewer)).write = false := by decide

/-- Nothing less than the write ceiling of an editor takes a decision into a group. -/
theorem only_a_writer_shares (ceiling : AccessCeiling) :
    shareConsent .group ceiling = true ↔ ceiling = .perspective := by
  cases ceiling <;> decide

/-- No role lets anybody put a decision into a person's space. -/
theorem a_share_never_reaches_a_person (ceiling : AccessCeiling) :
    shareConsent .personal ceiling = false := by
  cases ceiling <;> rfl

/-- The group a share names, as the caller stands to it. -/
inductive NamedGroup where
  /-- `shareConsent` holds. -/
  | writesIn
  | readsAlone
  | notIn
  | doesNotExist
  deriving DecidableEq

/-- Whether anything about the group is looked at, as whether it has room, and told by a preview or a share. The role is settled before. -/
def looksInto : NamedGroup → Bool
  | .writesIn => true
  | .readsAlone | .notIn | .doesNotExist => false

/-- Somebody who only holds the id of a group is answered as if there were none. -/
theorem a_foreign_group_answers_like_none (group : NamedGroup) :
    looksInto group = true ↔ group = .writesIn := by
  cases group <;> decide

/-- The steps of sharing a decision with a group. The preview runs the steps before `applyVetoes` and asks the vetoes too, and writes nothing. -/
inductive ShareStep where
  /-- The decision is in the caller's own space, and the version named is the one to share. -/
  | findOwnDecision
  /-- `shareConsent`, by the request's role or the stored membership (`destinationRoute`). -/
  | authorizeDestination
  /-- Every sentence named is the caller's and can be given (`Proxiima.Decisions.give`). -/
  | checkSentences
  | applyVetoes
  | resolveDestinationEmbeddings
  /-- Move the series, or join the correction of a group's decision to that decision (`Proxiima.Decisions.joinOrder`). -/
  | moveOrJoin
  /-- Blank every sentence the caller has in the decision that is not named. -/
  | withholdSentences
  /-- Fill the named sentences from their originals. -/
  | giveNamed
  /-- `recheckedAtCommit`, for the consent of the destination. -/
  | recheckCurrentRole
  deriving DecidableEq

/-- Share steps, in order. -/
def shareOrder : List ShareStep :=
  [.findOwnDecision, .authorizeDestination, .checkSentences, .applyVetoes, .resolveDestinationEmbeddings,
   .moveOrJoin, .withholdSentences, .giveNamed, .recheckCurrentRole]

/-- The admission checks of moving a group's memories into its caller's own personal space. No argument names the destination, so the call is the receiving side's consent. -/
inductive GroupMoveStep where
  /-- Administration and management on the source group, which a personal space never has. -/
  | authorizeSource
  | applyVetoes
  | resolveDestinationEmbeddings
  /-- Under both fences, the host's veto on each version's transfer, as a transfer of that memory asks it, for every series `transferAdmitted` admits; one refusal moves nothing. -/
  | vetoEachTransfer
  /-- In the same transaction, move every series `transferAdmitted` admits, and count the rest and the group's Goals, which stay. -/
  | moveAdmittedSeries
  /-- Re-read a caller's stored Group role for administration and management under the membership fences before commit. -/
  | recheckCurrentRole
  deriving DecidableEq

/-- Group move admission steps, in order. -/
def groupMoveOrder : List GroupMoveStep :=
  [.authorizeSource, .applyVetoes, .resolveDestinationEmbeddings, .vetoEachTransfer,
    .moveAdmittedSeries, .recheckCurrentRole]

/-- A host-owned complete move checks the current Group role under the membership fences before it reads the census. It refuses records that cannot transfer. The host may end membership after the move in that same transaction. -/
def hostGroupMoveOrder : List GroupMoveStep :=
  [.authorizeSource, .applyVetoes, .resolveDestinationEmbeddings, .recheckCurrentRole,
    .vetoEachTransfer, .moveAdmittedSeries]

/-- Both owner fences, held exclusively, keep every writer off both owners' rows, so a group move takes no series lock and each head still moves by compare-and-set. -/
def groupMoveFences : List TransferFence := [.lockBothOwners, .compareHeadOwner]

/-- The locks of a host's transaction that runs a complete group move. -/
inductive HostGroupMoveLock where
  /-- The destination's embedding route revision lock, then its floor-write lock. -/
  | destinationRoute
  /-- The group's and the destination's owner fences, exclusive. -/
  | ownerFences
  /-- The host's own locks, its cap regime and group trees among them. -/
  | hostsOwn
  /-- The membership trees, then the caller's owner-kind and person-projection keys, exclusive. -/
  | roleRecheck
  deriving DecidableEq

/-- The transaction begins with the move's first locks, a memory write's own first two, so waiting for them it holds nothing a write waits for, and the host's own locks cross no write admitted into either owner. One crossing stays: a write held through Group membership by the caller holds the caller's owner-kind keys shared while it waits for a cap regime the host holds, and the role recheck asks them exclusively. PostgreSQL aborts one side as a deadlock, or the host's lock timeout refuses its wait first; either answers retryable, and the host runs its whole transaction again (`Proxiima.Admission.retryTransaction`). -/
def hostGroupMoveLockOrder : List HostGroupMoveLock := [.destinationRoute, .ownerFences, .hostsOwn, .roleRecheck]

end Proxiima.OwnerAuthority
