import Proxiima.OwnerAuthority

/-! # Authentication -/

namespace Proxiima.Authentication

/-- The required checks before returning claims from an OIDC token. -/
inductive TokenCheck where
  | keyFamilySignature | exactIssuer | audienceMembership | expiry | subjectString | presentNotBefore

/-- The OIDC checks required before verified claims are returned. -/
def tokenChecks : List TokenCheck :=
  [.keyFamilySignature, .exactIssuer, .audienceMembership, .expiry, .subjectString, .presentNotBefore]

/-- Verification key families considered by the JWT validator. -/
inductive KeyFamily where
  | rsa | p256 | ed25519 | sharedSecret

/-- The resolved key family determines the accepted signature algorithms. -/
def signatureAlgorithms : KeyFamily → List String
  | .rsa => ["RS256", "RS384", "RS512"]
  | .p256 => ["ES256"]
  | .ed25519 => ["EdDSA"]
  | .sharedSecret => []

/-- The short RFC 9068 access-token media type. -/
def shortAccessTokenType : String := "at+jwt"

/-- The full RFC 9068 access-token media type. -/
def fullAccessTokenType : String := "application/at+jwt"

/-- Access-token media types, matched without ASCII case distinctions. -/
def accessTokenTypes : List String := [shortAccessTokenType, fullAccessTokenType]

/-- The generic JWT media type, matched without ASCII case distinctions. -/
def genericTokenType : String := "JWT"

/-- The token type classified before key resolution. -/
inductive TokenType where
  | absentOrGeneric | access | other

/-- Strict mode accepts access-token types alone, while compatibility mode also accepts absent and generic types. -/
def admitTokenType : (strict : Bool) → TokenType → Bool
  | true, .access | false, .access | false, .absentOrGeneric => true
  | true, .absentOrGeneric | true, .other | false, .other => false

/-- Whether strict access-token type checking is enabled by default. -/
def requireAccessTokenType : Bool := false

/-- URL classes used to validate issuer and key endpoints. -/
inductive Transport where
  | https | loopbackHttp | other

/-- Issuer transport admits HTTPS and loopback HTTP. -/
def issuerTransport : Transport → Bool
  | .https | .loopbackHttp => true
  | .other => false

/-- Raw query and fragment delimiters excluded from issuer URLs. -/
def issuerUrlExcludedDelimiters : List String := ["?", "#"]

/-- Configured, discovered and redirected key endpoints use HTTPS, or loopback HTTP when their issuer is also loopback. -/
def keyTransport : (loopbackIssuer : Bool) → Transport → Bool
  | true, .https | false, .https | true, .loopbackHttp => true
  | false, .loopbackHttp | true, .other | false, .other => false

/-- The URL boundary checked before opening storage. -/
inductive BootstrapUrl where
  | publicUrl | issuer | explicitKeyEndpoint

/-- The URL checks performed before storage intake. -/
def bootstrapUrlChecks : List BootstrapUrl := [.publicUrl, .issuer, .explicitKeyEndpoint]

/-- The setting categories an operator may supply with an issuer. -/
inductive IssuerCompanion where
  | audience | publicUrl | admission | keyUri | inlineKeys | timeout | strictType

/-- An environment issuer requires a resource audience, a public URL and who may sign in, through a subject allowlist, a named forwarder or both. -/
def requiredIssuerCompanions : List IssuerCompanion := [.audience, .publicUrl, .admission]

/-- The remaining issuer settings may be omitted. -/
def optionalIssuerCompanions : List IssuerCompanion := [.keyUri, .inlineKeys, .timeout, .strictType]

/-- The source of the public verification keys. -/
inductive KeySource where
  | discovery | endpoint | inlineDocument | conflict

/-- A pinned document requires no fetch; explicit endpoints skip discovery, and the two overrides exclude each other. -/
def keySource : (uri document : Bool) → KeySource
  | false, false => .discovery
  | true, false => .endpoint
  | false, true => .inlineDocument
  | true, true => .conflict

/-- A resolver's view of a requested key before a refresh attempt. -/
inductive CachedKey where
  | fresh | aging | absent

/-- What a lookup does at the refresh gate. -/
inductive CacheAction where
  | returnCached | tryRefresh | waitForRefresh

/-- Aging hits may use an incumbent during refresh; absent or untrusted keys wait for the gate. -/
def cachedKeyLookup : CachedKey → CacheAction
  | .fresh => .returnCached
  | .aging => .tryRefresh
  | .absent => .waitForRefresh

/-- Minimum seconds between JWKS fetch attempts, including failed attempts. -/
def refreshCooldownSeconds : Nat := 60

/-- Age in seconds of a successful JWKS fetch at which cached keys become refreshable. -/
def freshKeySeconds : Nat := 3600

/-- Age in seconds of a successful JWKS fetch beyond which cached keys are no longer trusted. -/
def trustedKeySeconds : Nat := 14400

/-- Default complete-request timeout in seconds for each discovery or JWKS request. -/
def defaultKeyRequestSeconds : Nat := 10

/-- Maximum complete-request timeout in seconds for each discovery or JWKS request. -/
def maxKeyRequestSeconds : Nat := 300

/-- Maximum bytes read from each discovery or JWKS response. -/
def maxKeyResponseBytes : Nat := 1048576

/-- Byte width of P-256 coordinates and Ed25519 public keys. -/
def keyCoordinateBytes : Nat := 32

/-- The stock validator's JWT clock tolerance in seconds. -/
def clockSkewSeconds : Nat := 60

/-- The possible admission results for a verified subject. -/
inductive SubjectAdmission where
  | allow | refuse

/-- A verified subject comes in when the allowlist admits it or the host names it as a forwarder. -/
def subjectAdmission : (allowlisted forwarder : Bool) → SubjectAdmission
  | true, true | true, false | false, true => .allow
  | false, false => .refuse

/-- The configured subject allowlist at settings intake. -/
inductive SubjectAllowlistSetting where
  /-- Not set. -/
  | omitted
  /-- Set, and naming no login. -/
  | empty
  /-- Naming single logins. -/
  | populated
  /-- The mark for everyone the issuer signs in, on its own. -/
  | everyone
  /-- That mark beside single logins. -/
  | everyoneBesideOthers

/-- Who may sign in is stated: single logins or everyone, and left out only where a forwarder is named, who then is the only one to come in. -/
def admitSubjectAllowlist : SubjectAllowlistSetting → (forwarderNamed : Bool) → Bool
  | .populated, true | .populated, false | .everyone, true | .everyone, false | .omitted, true => true
  | .omitted, false
  | .empty, true | .empty, false
  | .everyoneBesideOthers, true | .everyoneBesideOthers, false => false

/-- The presented authorized party after reading the validated token's audience and exact nonempty route allowset. -/
inductive PartyCheck where
  | missingSingleAudience | missingMultipleAudiences | listed | unlisted | malformed

/-- A set route policy accepts a listed party or an omitted party with a single distinct audience. -/
def admitAuthorizedParty : PartyCheck → Bool
  | .listed | .missingSingleAudience => true
  | .unlisted | .missingMultipleAudiences | .malformed => false

/-- What a policy may do to a credential-bound authorization field. -/
inductive ShaperAction where
  | preserve | narrow

/-- Fields a host role shaper receives after verification and initial resolution. -/
inductive ShapedField where
  | identity | writer | path | runner | requiredOwner | roles | tools | expiry

/-- Host shaping preserves attribution and owner confinement, and can only reduce rights, tool scope and time. -/
def hostShape : ShapedField → ShaperAction
  | .identity | .writer | .path | .runner | .requiredOwner => .preserve
  | .roles | .tools | .expiry => .narrow

/-- When optional verified payload context is preserved. -/
inductive ClaimsCarry where
  | clone | narrowToOwner

/-- The context operations that preserve the optional verified payload. -/
def verifiedContext : List ClaimsCarry := [.clone, .narrowToOwner]

/-- Each transport request verifies its own credential and any session must agree with the current principal and owner. -/
inductive SessionAuthorityCheck where
  | authenticateRequest | agreeWithPrincipal | agreeWithOwner

/-- The credential and session agreement checks on each request. -/
def sessionChecks : List SessionAuthorityCheck :=
  [.authenticateRequest, .agreeWithPrincipal, .agreeWithOwner]

/-- The consumers that resolve roles through the runtime's once-bound owner access port. -/
inductive OwnerResolverConsumer where
  | mcpEdge | environmentOidc | delegation | platformFactory

/-- The consumers of the owner access port bound during serving. -/
def ownerResolverConsumers : List OwnerResolverConsumer :=
  [.mcpEdge, .environmentOidc, .delegation, .platformFactory]

/-- A layer may set neither, either or both authenticator forms. -/
inductive AuthenticatorForms where
  | neither | direct | factory | both

/-- Resolution keeps each layer's supplied form, rejects a selected layer with both forms. -/
inductive AuthenticatorSlot where
  | inherit | useDirect | buildWithPlatform | conflict

/-- How the selected layer supplies authentication. -/
def authenticatorSlot : AuthenticatorForms → AuthenticatorSlot
  | .neither => .inherit
  | .direct => .useDirect
  | .factory => .buildWithPlatform
  | .both => .conflict

/-- The non-managing role names admitted by forwarding policy. -/
inductive ForwardingRole where
  | viewer | ingest | editor
  deriving DecidableEq

/-- Forwarded roles may read Goals and have neither Goal work, owner administration nor group management. -/
def forwardingCap : Proxiima.OwnerAuthority.RolePreset :=
  ⟨.perspective, .perspective, .reads, false, false, rfl⟩

/-- The limit a forwarded credential's required read claim sets: the role that reads and writes memory no higher than `read` and limits nothing else. The edge meets the configured capped role with it, so the forwarder states the reach of the party it acts for. -/
def forwardedReadLimit :
    Proxiima.OwnerAuthority.AccessCeiling → Proxiima.OwnerAuthority.RolePreset
  | .none => ⟨.none, .none, .works, true, true, rfl⟩
  | .fact => ⟨.fact, .fact, .works, true, true, rfl⟩
  | .abstraction => ⟨.abstraction, .abstraction, .works, true, true, rfl⟩
  | .perspective => ⟨.perspective, .perspective, .works, true, true, rfl⟩

/-- The limit a forwarded credential's required Goal claim sets: the role whose Goal access is `goals` and that limits nothing else. The edge meets the configured capped role with it beside the read limit, so a forwarded request names no Goal the party it acts for does not read. -/
def forwardedGoalLimit :
    Proxiima.OwnerAuthority.GoalAccess → Proxiima.OwnerAuthority.RolePreset
  | .none => ⟨.perspective, .perspective, .none, true, true, rfl⟩
  | .reads => ⟨.perspective, .perspective, .reads, true, true, rfl⟩
  | .works => ⟨.perspective, .perspective, .works, true, true, rfl⟩

/-- A forwarded request keeps its subject, verifies owner agreement and resolves only the claim's registered personal or group owner at the configured capped role, read no higher than its claimed ceiling and its claimed Goal access. A call for an owner the registry does not hold registers them first where the credential says what they are (`Proxiima.OwnerAuthority.forwardedRegistration`). The owner erase and content routes register nobody, and they alone also take an owner the registry does not hold, at no role: `ownerEraseForwardingChecks`. -/
inductive ForwardingCheck where
  | verifiedIdentityAndWriter | exactOwner | liveCredential | configuredCeiling | claimedReadCeiling
  | claimedGoalAccess | registeredOwner

/-- The identity, owner, time, role, read, Goal and registry checks for a forwarded request. -/
def forwardingChecks : List ForwardingCheck :=
  [.verifiedIdentityAndWriter, .exactOwner, .liveCredential, .configuredCeiling,
    .claimedReadCeiling, .claimedGoalAccess, .registeredOwner]

/-- The checks for a forwarded request to the owner erase and content routes: every forwarding check except the registered owner, so a store that never held a person still marks a removed person removed, reads zero content counts and completes a content erase as a no-op. -/
def ownerEraseForwardingChecks : List ForwardingCheck :=
  [.verifiedIdentityAndWriter, .exactOwner, .liveCredential, .configuredCeiling,
    .claimedReadCeiling, .claimedGoalAccess]

/-- The sources that may seal owner authority. -/
inductive ScopeSource where
  | verifiedCredential | singleOwnerBoot

/-- The verified-credential and personal-owner boot paths that seal owner authority. -/
def scopeSources : List ScopeSource := [.verifiedCredential, .singleOwnerBoot]

/-- How a System-path context got the writer it would write as. -/
inductive SystemWriterSource where
  /-- The host gave a writer to the runtime witness, or to a context sealer it issued, which sealed the context with it. -/
  | witnessAttested
  /-- The runtime witness, or a context sealer it issued, sealed the context without a writer. -/
  | witnessSubject
  /-- A writer attested on a System-path context the runtime witness did not seal. -/
  | callerShaped
  deriving DecidableEq

/-- What a System write records as its writer. -/
inductive SystemWriteRecord where
  /-- The writer the host gave the witness, caller included. -/
  | attestedWriter
  /-- The context's subject, with no caller. -/
  | subject
  /-- Nothing: the write is refused. -/
  | refused
  deriving DecidableEq

/-- A System write keeps the writer the host attested when the runtime witness sealed the context, records the subject when the witness was given none, and commits nothing from a System-path context the witness did not seal. -/
def systemWriteWriter : SystemWriterSource → SystemWriteRecord
  | .witnessAttested => .attestedWriter
  | .witnessSubject => .subject
  | .callerShaped => .refused

/-- Only the runtime witness's seal attests a System write's writer. -/
theorem only_the_witness_attests_a_system_writer (source : SystemWriterSource) :
    systemWriteWriter source = .attestedWriter → source = .witnessAttested := by
  cases source <;> simp [systemWriteWriter]

/-- Where a holder could take an engine's runtime witnesses from. -/
inductive WitnessSource where
  /-- The engine's constructor, which returns the engine and its witnesses to the host that builds it. -/
  | construction
  /-- A shared engine handle, as tool and worker contexts hold one. -/
  | sharedEngine
  /-- An engine value held outright, such as a shared handle unwrapped once the host dropped its own. -/
  | ownedEngine
  deriving DecidableEq

/-- The runtime witnesses are issued with the engine they bind, and an engine value yields none afterwards, shared or owned. -/
def issuesWitness : WitnessSource → Bool
  | .construction => true
  | .sharedEngine | .ownedEngine => false

/-- Only the engine's constructor issues the runtime witness: holding the engine, even outright, mints none. -/
theorem only_construction_issues_the_witness (source : WitnessSource) :
    issuesWitness source = true → source = .construction := by
  cases source <;> simp [issuesWitness]

/-- The form in which host code holds an engine's system authority after boot. -/
inductive SystemHold where
  /-- The runtime witness, borrowed from the boot handle. It is neither cloned nor moved out. -/
  | witness
  /-- The owned, cloneable context sealer the witness issues, which a writer keeps past a borrow of the boot handle. -/
  | contextSealer
  deriving DecidableEq

/-- What a hold on system authority lets its holder do. -/
inductive SystemPower where
  /-- Seal a System context that passes the System write gate, with or without a writer the host attested. A write that names committed state needs `cite` as well. -/
  | systemWrite
  /-- Seal a System context that passes the engine's read gates: an owner's memories and Goals at the roles it was sealed with. -/
  | read
  /-- Seal a System context whose write names committed state: an entry, a series, a natural key, a cited object or blob, or the owner's sidecar rows, cursors and host state. That is a Fact's handle, references, pins, citation or blob, and every Fact of a schema that declares a natural key, whatever its value (core's `AgentNoteV1` included); a derived memory's series or revision prior and its sources; a Goal's motivations, dependencies, evidence or author Perspective that the same unit did not write; any edit of a Goal, by its roles or a grant on it, and any Goal-work host state; a read set bound on the context; a forget, restore or embedding backfill; a sidecar or series-head read; a source cursor or host state. Without it the write is refused before storage is asked, so an absent id answers as a present one. A context sealer's context therefore creates new entries and nothing else; it holds no `sharedKeys`. -/
  | cite
  /-- Seal a System context that passes the owner-admin gate: membership, transfers, group moves and Goal sharing. -/
  | administer
  /-- Seal a System context that owner export, import and erase, group-admin bootstrap and operator maintenance grant: `Proxiima.ErasureExport.inverseAuthority`'s sealed System route. -/
  | ownerInverse
  /-- Act through a lane whose signature takes the witness itself. -/
  | operate
  /-- Judge a keyed write's replay keys (a request key, a Fact receipt key, a Goal create's request id) among every writer's: the witness's and a bearer's alike. Without it they are judged among the keys of contexts sealed without it alone, those of every context sealer this engine's witness issues and of every clone of one, across boots: such a write replays only such an entry, and a conflict it meets names only such an entry. No writer's own key takes the shape of a context sealer's derived key, so none claims one beforehand, and a schema evolution claims a migrated entry's new replay key in the space its stored key was written in (a Fact's new receipt key, a request's remapped fingerprint row). -/
  | sharedKeys
  deriving DecidableEq

/-- The witness holds every power. A context sealer's contexts create new entries and nothing else, and the sealer operates nothing. -/
def systemHoldGrants : SystemHold → SystemPower → Bool
  | .witness, .systemWrite => true
  | .witness, .read => true
  | .witness, .cite => true
  | .witness, .administer => true
  | .witness, .ownerInverse => true
  | .witness, .operate => true
  | .witness, .sharedKeys => true
  | .contextSealer, .systemWrite => true
  | .contextSealer, .read => false
  | .contextSealer, .cite => false
  | .contextSealer, .administer => false
  | .contextSealer, .ownerInverse => false
  | .contextSealer, .operate => false
  | .contextSealer, .sharedKeys => false

/-- A context sealer reaches the System write and nothing else: a context it seals reads nothing through the engine's gates and its writes name no committed state; it replays no key another writer wrote, administers no owner and is granted no owner-inverse lane, and the sealer reaches no lane that takes the witness itself. -/
theorem the_context_sealer_only_writes (power : SystemPower) :
    systemHoldGrants .contextSealer power = true ↔ power = .systemWrite := by
  cases power <;> simp [systemHoldGrants]

/-- Only engine gates construct read and write permits from their checked authority. -/
inductive EnginePermit where
  | entryRead | write

/-- The engine permit families an expired grant does not authorize. -/
def enginePermits : List EnginePermit := [.entryRead, .write]

/-- The Unicode character limit for credential-attested and caller-supplied model labels and for the retained portion of an echoed label. -/
def maxTrustedModelChars : Nat := 120

/-- The caller's normalized model label relative to any attestation. -/
inductive ModelClaim where
  | absent | matching | supplied

/-- The effective provenance label or a refusal. -/
inductive ModelLabelSource where
  | credential | caller | unknown | conflict

/-- A verified model attestation supplies the label and conflicts with a different explicit label. -/
def modelLabelSource : (attested : Bool) → ModelClaim → ModelLabelSource
  | true, .absent | true, .matching => .credential
  | true, .supplied => .conflict
  | false, .absent => .unknown
  | false, .matching | false, .supplied => .caller

/-- Maximum validated host run attributes carried with Fact capture. -/
def maxHostRunExtensions : Nat := 8

/-- Default seconds before the lifetime limit starts the final drain of an authenticated stream. -/
def defaultStreamLifetimeSeconds : Nat := 3600

/-- Maximum frames delivered without waiting after the first authorization deadline. -/
def finalReadyFrames : Nat := 16

/-- Observations of the first deadline and source polls, with a ready item counting toward the closing budget if its poll reaches the deadline. -/
inductive StreamObservation where
  | firstDeadline | ready | finalReady | sourcePending | sourceEnded

/-- Stream states before the first deadline, while draining up to finalReadyFrames, and after termination. -/
inductive StreamState where
  | open | closing | ended

/-- The first deadline starts closing, every pulled item is delivered, and closing ends at the budget, a pending poll or source EOF. -/
def streamLifetime : StreamState → StreamObservation → StreamState
  | .open, .ready | .open, .finalReady | .open, .sourcePending => .open
  | .open, .firstDeadline | .closing, .firstDeadline | .closing, .ready => .closing
  | .open, .sourceEnded | .closing, .finalReady | .closing, .sourcePending | .closing, .sourceEnded
  | .ended, .firstDeadline | .ended, .ready | .ended, .finalReady | .ended, .sourcePending | .ended, .sourceEnded => .ended

/-- The OAuth metadata selected by a request path, with the resource URL independent of token audience. -/
inductive ProtectedResource where
  | origin | mcp

/-- The resource metadata URL used by an origin or MCP authentication challenge. -/
def metadataPath : ProtectedResource → String
  | .origin => "/.well-known/oauth-protected-resource"
  | .mcp => "/.well-known/oauth-protected-resource/mcp"

/-- Inclusive ASCII byte bounds for each byte of a nonempty OAuth scope token. -/
def scopeTokenByteBounds : List Nat := [33, 126]

/-- The quote and backslash bytes excluded from an OAuth scope token. -/
def scopeTokenExcludedBytes : List Nat := [34, 92]

/-- The built-in sign-in and refresh scopes, in advertisement order. -/
def defaultScopes : List String := ["openid", "offline_access"]

/-- Flows advertised for the stateless public client, which uses the upstream sign-in and token endpoints. -/
def publicGrantTypes : List String := ["authorization_code", "refresh_token"]

/-- Requests published only in public-client facade deployments. -/
inductive FacadeRoute where
  | authorizationMetadata | registration

/-- Facade metadata and registration return the same configured public client; other deployments publish neither. -/
def publicClientRoutes : List FacadeRoute := [.authorizationMetadata, .registration]

/-- Registration takes at least one absolute redirect URL and public token endpoint authentication. -/
inductive RegistrationCheck where
  | nonemptyAbsoluteRedirects | publicAuthentication

/-- The redirect and token endpoint authentication checks on public-client registration. -/
def registrationChecks : List RegistrationCheck := [.nonemptyAbsoluteRedirects, .publicAuthentication]

/-- The public token endpoint authentication method. -/
def publicRegistrationAuthMethod : String := "none"

/-- A registered delegated command is a flat tool or a dispatcher leaf, with serialized scope derived from the typed command. -/
inductive DelegatedCommand where
  | flat | dispatcherLeaf

/-- The two command kinds admitted for delegation, excluding resources and bare dispatchers. -/
def delegatedCommands : List DelegatedCommand := [.flat, .dispatcherLeaf]

/-- Maximum delegated tool identifier length in characters. -/
def maxDelegatedCommandChars : Nat := 200

/-- Issuance checks recorded before minting a grant for a finite verified host bearer. -/
inductive GrantIssueCheck where
  | finiteVerifiedBearer | currentMembership | sourceRole | nonManagingCeiling | registeredCommand
  | callerScope | deployment | sourceExpiry | attestedWriter

/-- The credential, membership, command and policy checks before issuing a delegation grant. -/
def grantIssueChecks : List GrantIssueCheck :=
  [.finiteVerifiedBearer, .sourceRole, .sourceExpiry, .nonManagingCeiling, .currentMembership,
   .registeredCommand, .callerScope, .deployment, .attestedWriter]

/-- Admission checks performed anew at each delegated phase. -/
inductive GrantRedemptionCheck where
  | exactOwnerAndCommand | expiry | revocation | callerProfile | currentMembership

/-- The owner, command, validity and membership checks before admitting each delegated phase. -/
def grantRedemptionChecks : List GrantRedemptionCheck :=
  [.exactOwnerAndCommand, .revocation, .expiry, .callerProfile, .currentMembership]

/-- Who may revoke a grant after proving current bearer membership in its owner. -/
inductive GrantRevoker where
  | issuer | ownerManager

/-- The issuer and current owner managers who may revoke a grant. -/
def grantRevokers : List GrantRevoker := [.issuer, .ownerManager]

/-- A noncloneable phase is checked at the engine against its originating runtime, finite expiry, exact purpose and target. -/
inductive PhaseCheck where
  | runtime | expiry | purpose | target

/-- Checks on each use of sealed delegated authority before a backend operation. -/
def phaseChecks : List PhaseCheck := [.runtime, .expiry, .purpose, .target]

/-- Admission of a cited-blob maintenance operation under delegation. -/
inductive BlobOperation where
  | delivery | verifiedCollection | ownerReconciliation

/-- Owner reconciliation requires owner authority. -/
def delegateBlobOperation : BlobOperation → Bool
  | .delivery | .verifiedCollection => true
  | .ownerReconciliation => false

end Proxiima.Authentication
