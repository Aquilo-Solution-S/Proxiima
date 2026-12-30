# The ledger

## Admission

**Transaction outcome**: Outcomes considered by the storage transaction retry loop.

- transient
- identityCollision
- other

**Retry action**: The next action after a complete transaction attempt.

- retry
- returnOutcome
- refuseCollision
- retryLater

**Request record**: A retained request record is compared against the incoming fingerprint.

- absent
- sameFingerprint
- differentFingerprint

**Request verdict**: A request either admits, returns the retained identity, or conflicts with that identity.

- admit
- replay
- conflict

**Memory request scope**: The independent request-key namespaces of Memory writes.

- note
- decision
- utterance
- abstraction
- perspective
- goalAbstraction
- goalPerspective

**Fingerprint set step**: The normalization applied to unordered request fingerprint fields.

- sort
- deduplicate

**Fingerprint payload part**: The ordered field encoding of a present fingerprint payload.

- schemaIdLength
- schemaId
- schemaVersion
- canonicalJson

**Series selection**: Candidate series identities for a Fact write.

- explicitHandle
- naturalKeyMatch
- mint

**Replay authority**: A claim uses the explicit request ledger, the source receipt, or no replay key.

- requestKey
- sourceReceipt
- none

**Observation status**: The most recent observation's admission status within its series.

- head
- displacedLive
- forgotten

**Episode step**: The order of the episode's writes followed by their shared commit.

- writeAct
- remember
- derive
- stance
- goal
- commit

**Episode slot**: The produced slots an episode may name in its bind list.

- remember
- derive
- stance
- goal

**Sidecar precondition step**: The session steps of a sidecar precondition read.

- takeExclusiveLock
- readOwnerRows

**Cursor operation**: A projector cursor's owner-scoped operation.

- load
- store
- age

**Source cursor key**: The owner and source fields of an opaque projector cursor.

- owner
- source

**Detached step**: Ordered phases of deadline-bound detached ingestion.

- spawnOnFirstPoll
- runWithOriginalAuthority
- settleWithinDeadline

**Unit disposition**: How write-session changes are finalized when the unit terminates.

- commit
- drop
- poisonedCommit

**Typed fact commit member**: Data admitted together by one typed Fact write.

- fact
- registeredSidecars
- admittedCitation

**Fact owner step**: Steps that turn an ownerless Fact request into an owner-stamped write.

- resolveSingleWritableOwner
- authorizeFactWrite
- stampResolvedOwner

**Ingress validation**: The verification performed at a Fact write's typed and external ingress boundaries.

- factSchemaRegistration
- externalCitationContract

**Memory write step**: The phases shared by governed Fact and derived Memory writes.

- prepare
- lock
- claim
- materialize

**Memory lock**: The target locks taken for a prepared Memory admission.

- seriesHandles
- lifecycleVersions

**Ingest key part**: The durable identity of a sourced receipt lookup or replay.

- owner
- source
- ingestKey

**Write destination**: Whether the authoring request named an owner space or a working Goal.

- ownerSpace
- workingGoal

**Destination refusal**: Refusal of more than one destination in an authoring request.

- bothDestinations

**Natural series probe**: Inputs to the decision to preserve or reselect a natural-key series.

- liveMatch
- forgottenMatch
- noMatch

**request key max** = 180: Maximum characters in a trimmed explicit request key.

**utterance batch max** = 100: Maximum conversation turns in one atomic import into a single space.

**utterance batch bytes** = 1048576: Maximum combined UTF-8 bytes of decoded string values, including space and per-turn metadata, before trimming.

**episode remember max** = 16: Maximum remembered Facts in one episode.

**episode stance max** = 16: Maximum stances in one episode.

**episode goal max** = 16: Maximum Goals in one episode.

**episode bind max** = 32: Maximum bind keys in one episode.

**sidecar read max** = 512: Default and maximum row limit for a sidecar precondition read.

**request fingerprint domain** = "proxiima-request-v1": The domain prefix of a length-framed request fingerprint.

**transaction attempts** = 3: Total begin-body-commit attempts in the storage retry loop.

**fingerprint set order** = \[sort, deduplicate]: Request fingerprint UUID sets and normalized tags are sorted and deduplicated.

**fingerprint payload** = \[schemaIdLength, schemaId, schemaVersion, canonicalJson]: A payload's schema and version precede its canonical JSON in a fingerprint field.

**episode order** = \[writeAct, remember, derive, stance, goal, commit]: An episode writes the act and all declared items in one owner unit.

**sidecar precondition order** = \[takeExclusiveLock, readOwnerRows]: The sidecar precondition read takes the exclusive lock on its own transaction before reading.

**source cursor key** = \[owner, source]: Cursor reads, writes and erasure key the stored bytes by the resolved owner and exact source.

**detached ingest order** = \[spawnOnFirstPoll, runWithOriginalAuthority, settleWithinDeadline]: The spawned Fact ingest can finish after request cancellation, within its own deadline.

**typed fact commit** = \[fact, registeredSidecars, admittedCitation]: A typed Fact and its supplied sidecars and citation persist in one transaction.

**fact owner order** = \[resolveSingleWritableOwner, authorizeFactWrite, stampResolvedOwner]: Fact authorization resolves one writable owner and storage stamps the permit's owner.

**memory write order** = \[prepare, lock, claim, materialize]: Governed Memory writes prepare the candidate, lock its targets, arbitrate its claim and materialize on one transaction.

**memory lock order** = \[seriesHandles, lifecycleVersions]: A Memory admission locks its series handle before its lifecycle targets.

**ingest key parts** = \[owner, source, ingestKey]: A sourced receipt keys its original admission by owner, source and ingest key.

**request row prefix** = "r:": The index prefix for the request identity digest.

**fingerprint row prefix** = "f:": The index prefix for the digest of the length-framed key and fingerprint.

**request source prefix** = "core/key/": The source prefix of every request ledger scope.

**utterance source** = "core/conversation": The direct observation source family for a recorded conversation turn.

**remembered note source** = "core/agent": The distilled Fact source for remembered notes and episode notes.

| count in range | bytes in range | distinct keys | admit utterance batch |
| --- | --- | --- | --- |
| yes | yes | yes | yes |
| yes | yes | no | no |
| yes | no | yes | no |
| yes | no | no | no |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | no |

- admit utterance batch: Require one to utteranceBatchMax turns within utteranceBatchBytes with distinct trimmed keys.

| transaction outcome | attempt left | collision retried | retry transaction |
| --- | --- | --- | --- |
| transient | yes | yes | retry |
| transient | yes | no | retry |
| transient | no | yes | returnOutcome |
| transient | no | no | returnOutcome |
| identityCollision | yes | yes | refuseCollision |
| identityCollision | yes | no | retry |
| identityCollision | no | yes | refuseCollision |
| identityCollision | no | no | retryLater |
| other | yes | yes | returnOutcome |
| other | yes | no | returnOutcome |
| other | no | yes | returnOutcome |
| other | no | no | returnOutcome |

- retry transaction: A collision can use one remaining attempt and every retry consumes the total budget.

| request record | request verdict |
| --- | --- |
| absent | admit |
| sameFingerprint | replay |
| differentFingerprint | conflict |

- request verdict: Keyed writes arbitrate by fingerprint under the owner and request namespace.

| memory request scope | request scope uses goal and subject |
| --- | --- |
| note | no |
| decision | no |
| utterance | no |
| abstraction | no |
| perspective | no |
| goalAbstraction | yes |
| goalPerspective | yes |

- request scope uses goal and subject: The request ledger uses Goal and subject qualifiers only for Goal-work writes.

| explicit handle | natural match | fact series |
| --- | --- | --- |
| yes | yes | explicitHandle |
| yes | no | explicitHandle |
| no | yes | naturalKeyMatch |
| no | no | mint |

- fact series: Explicit handle wins over a natural-key match, otherwise the write mints.

| keyed | sourced | replay authority |
| --- | --- | --- |
| yes | yes | requestKey |
| yes | no | requestKey |
| no | yes | sourceReceipt |
| no | no | none |

- replay authority: Explicit request claims take priority over the source receipt.

| observation status | enabled | append observation |
| --- | --- | --- |
| head | yes | no |
| head | no | no |
| displacedLive | yes | yes |
| displacedLive | no | no |
| forgotten | yes | no |
| forgotten | no | no |

- append observation: Re-observation can append only a displaced live observation and only when enabled.

| episode slot | written | local memory slot |
| --- | --- | --- |
| remember | yes | yes |
| remember | no | no |
| derive | yes | yes |
| derive | no | no |
| stance | yes | yes |
| stance | no | no |
| goal | yes | no |
| goal | no | no |

- local memory slot: Only an already produced Memory slot can serve as a local Memory reference.

| bound | replayed | accept episode item |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | yes |
| no | no | yes |

- accept episode item: A bound item requires a fresh admission that can reference the episode's write-act.

| cursor operation | cursor requires fact write |
| --- | --- |
| load | yes |
| store | yes |
| age | no |

- cursor requires fact write: Load and store require Fact write authority, while age only requires Fact read authority.

| unit disposition | commits unit |
| --- | --- |
| commit | yes |
| drop | no |
| poisonedCommit | no |

- commits unit: Only an explicit commit of a healthy unit makes its transaction durable.

| inline citation | fact ingress validation |
| --- | --- |
| yes | \[factSchemaRegistration, externalCitationContract] |
| no | \[factSchemaRegistration] |

- fact ingress validation: A typed Fact requires registration and an inline external citation also requires payload validation.

| space | goal | select destination |
| --- | --- | --- |
| yes | yes | refused: bothDestinations |
| yes | no | ownerSpace |
| no | yes | workingGoal |
| no | no | ownerSpace |

- select destination: Default to the owner space and refuse simultaneous space and working-Goal selectors.

| natural series probe | reuse natural series |
| --- | --- |
| liveMatch | yes |
| forgottenMatch | yes |
| noMatch | no |

- reuse natural series: An existing natural-key series can take a new version even if its predecessor is forgotten.

✓ **duplicate turn refused**: A repeated request key cannot enter the transaction, even for equal text.

`∀ (countInRange bytesInRange : Bool), Proxiima.Admission.admitUtteranceBatch countInRange bytesInRange false = false`

## Authentication

**Token check**: The required checks before returning claims from an OIDC token.

- keyFamilySignature
- exactIssuer
- audienceMembership
- expiry
- subjectString
- presentNotBefore

**Key family**: Verification key families considered by the JWT validator.

- rsa
- p256
- ed25519
- sharedSecret

**Token type**: The token type classified before key resolution.

- absentOrGeneric
- access
- other

**Transport**: URL classes used to validate issuer and key endpoints.

- https
- loopbackHttp
- other

**Bootstrap url**: The URL boundary checked before opening storage.

- publicUrl
- issuer
- explicitKeyEndpoint

**Issuer companion**: The setting categories an operator may supply with an issuer.

- audience
- publicUrl
- admission
- keyUri
- inlineKeys
- timeout
- strictType

**Key source**: The source of the public verification keys.

- discovery
- endpoint
- inlineDocument
- conflict

**Cached key**: A resolver's view of a requested key before a refresh attempt.

- fresh
- aging
- absent

**Cache action**: What a lookup does at the refresh gate.

- returnCached
- tryRefresh
- waitForRefresh

**Subject admission**: The possible admission results for a verified subject.

- allow
- refuse

**Subject allowlist setting**: The configured subject allowlist at settings intake.

- omitted: Not set.
- empty: Set, and naming no login.
- populated: Naming single logins.
- everyone: The mark for everyone the issuer signs in, on its own.
- everyoneBesideOthers: That mark beside single logins.

**Party check**: The presented authorized party after reading the validated token's audience and exact nonempty route allowset.

- missingSingleAudience
- missingMultipleAudiences
- listed
- unlisted
- malformed

**Shaper action**: What a policy may do to a credential-bound authorization field.

- preserve
- narrow

**Shaped field**: Fields a host role shaper receives after verification and initial resolution.

- identity
- writer
- path
- runner
- requiredOwner
- roles
- tools
- expiry

**Claims carry**: When optional verified payload context is preserved.

- clone
- narrowToOwner

**Session authority check**: Each transport request verifies its own credential and any session must agree with the current principal and owner.

- authenticateRequest
- agreeWithPrincipal
- agreeWithOwner

**Owner resolver consumer**: The consumers that resolve roles through the runtime's once-bound owner access port.

- mcpEdge
- environmentOidc
- delegation
- platformFactory

**Authenticator forms**: A layer may set neither, either or both authenticator forms.

- neither
- direct
- factory
- both

**Authenticator slot**: Resolution keeps each layer's supplied form, rejects a selected layer with both forms.

- inherit
- useDirect
- buildWithPlatform
- conflict

**Forwarding role**: The non-managing role names admitted by forwarding policy.

- viewer
- ingest
- editor

**Forwarding check**: A forwarded request keeps its subject, verifies owner agreement and resolves only the claim's registered personal or group owner at the configured capped role, read no higher than its claimed ceiling and its claimed Goal access. A call for an owner the registry does not hold registers them first where the credential says what they are (`Proxiima.OwnerAuthority.forwardedRegistration`). The owner erase and content routes register nobody, and they alone also take an owner the registry does not hold, at no role: `ownerEraseForwardingChecks`.

- verifiedIdentityAndWriter
- exactOwner
- liveCredential
- configuredCeiling
- claimedReadCeiling
- claimedGoalAccess
- registeredOwner

**Scope source**: The sources that may seal owner authority.

- verifiedCredential
- singleOwnerBoot

**System writer source**: How a System-path context got the writer it would write as.

- witnessAttested: The host gave a writer to the runtime witness, or to a context sealer it issued, which sealed the context with it.
- witnessSubject: The runtime witness, or a context sealer it issued, sealed the context without a writer.
- callerShaped: A writer attested on a System-path context the runtime witness did not seal.

**System write record**: What a System write records as its writer.

- attestedWriter: The writer the host gave the witness, caller included.
- subject: The context's subject, with no caller.
- refused: Nothing: the write is refused.

**Witness source**: Where a holder could take an engine's runtime witnesses from.

- construction: The engine's constructor, which returns the engine and its witnesses to the host that builds it.
- sharedEngine: A shared engine handle, as tool and worker contexts hold one.
- ownedEngine: An engine value held outright, such as a shared handle unwrapped once the host dropped its own.

**System hold**: The form in which host code holds an engine's system authority after boot.

- witness: The runtime witness, borrowed from the boot handle. It is neither cloned nor moved out.
- contextSealer: The owned, cloneable context sealer the witness issues, which a writer keeps past a borrow of the boot handle.

**System power**: What a hold on system authority lets its holder do.

- systemWrite: Seal a System context that passes the System write gate, with or without a writer the host attested. A write that names committed state needs `cite` as well.
- read: Seal a System context that passes the engine's read gates: an owner's memories and Goals at the roles it was sealed with.
- cite: Seal a System context whose write names committed state: an entry, a series, a natural key, a cited object or blob, or the owner's sidecar rows, cursors and host state. That is a Fact's handle, references, pins, citation or blob, and every Fact of a schema that declares a natural key, whatever its value (core's `AgentNoteV1` included); a derived memory's series or revision prior and its sources; a Goal's motivations, dependencies, evidence or author Perspective that the same unit did not write; any edit of a Goal, by its roles or a grant on it, and any Goal-work host state; a read set bound on the context; a forget, restore or embedding backfill; a sidecar or series-head read; a source cursor or host state. Without it the write is refused before storage is asked, so an absent id answers as a present one. A context sealer's context therefore creates new entries and nothing else; it holds no `sharedKeys`.
- administer: Seal a System context that passes the owner-admin gate: membership, transfers, group moves and Goal sharing.
- ownerInverse: Seal a System context that owner export, import and erase, group-admin bootstrap and operator maintenance grant: `Proxiima.ErasureExport.inverseAuthority`'s sealed System route.
- operate: Act through a lane whose signature takes the witness itself.
- sharedKeys: Judge a keyed write's replay keys (a request key, a Fact receipt key, a Goal create's request id) among every writer's: the witness's and a bearer's alike. Without it they are judged among the keys of contexts sealed without it alone, those of every context sealer this engine's witness issues and of every clone of one, across boots: such a write replays only such an entry, and a conflict it meets names only such an entry. No writer's own key takes the shape of a context sealer's derived key, so none claims one beforehand, and a schema evolution claims a migrated entry's new replay key in the space its stored key was written in (a Fact's new receipt key, a request's remapped fingerprint row).

**Engine permit**: Only engine gates construct read and write permits from their checked authority.

- entryRead
- write

**Model claim**: The caller's normalized model label relative to any attestation.

- absent
- matching
- supplied

**Model label source**: The effective provenance label or a refusal.

- credential
- caller
- unknown
- conflict

**Stream observation**: Observations of the first deadline and source polls, with a ready item counting toward the closing budget if its poll reaches the deadline.

- firstDeadline
- ready
- finalReady
- sourcePending
- sourceEnded

**Stream state**: Stream states before the first deadline, while draining up to finalReadyFrames, and after termination.

- open
- closing
- ended

**Protected resource**: The OAuth metadata selected by a request path, with the resource URL independent of token audience.

- origin
- mcp

**Facade route**: Requests published only in public-client facade deployments.

- authorizationMetadata
- registration

**Registration check**: Registration takes at least one absolute redirect URL and public token endpoint authentication.

- nonemptyAbsoluteRedirects
- publicAuthentication

**Delegated command**: A registered delegated command is a flat tool or a dispatcher leaf, with serialized scope derived from the typed command.

- flat
- dispatcherLeaf

**Grant issue check**: Issuance checks recorded before minting a grant for a finite verified host bearer.

- finiteVerifiedBearer
- currentMembership
- sourceRole
- nonManagingCeiling
- registeredCommand
- callerScope
- deployment
- sourceExpiry
- attestedWriter

**Grant redemption check**: Admission checks performed anew at each delegated phase.

- exactOwnerAndCommand
- expiry
- revocation
- callerProfile
- currentMembership

**Grant revoker**: Who may revoke a grant after proving current bearer membership in its owner.

- issuer
- ownerManager

**Phase check**: A noncloneable phase is checked at the engine against its originating runtime, finite expiry, exact purpose and target.

- runtime
- expiry
- purpose
- target

**Blob operation**: Admission of a cited-blob maintenance operation under delegation.

- delivery
- verifiedCollection
- ownerReconciliation

**token checks** = \[keyFamilySignature, exactIssuer, audienceMembership, expiry, subjectString, presentNotBefore]: The OIDC checks required before verified claims are returned.

**short access token type** = "at+jwt": The short RFC 9068 access-token media type.

**full access token type** = "application/at+jwt": The full RFC 9068 access-token media type.

**access token types** = \["at+jwt", "application/at+jwt"]: Access-token media types, matched without ASCII case distinctions.

**generic token type** = "JWT": The generic JWT media type, matched without ASCII case distinctions.

**require access token type** = no: Whether strict access-token type checking is enabled by default.

**issuer url excluded delimiters** = \["?", "\#"]: Raw query and fragment delimiters excluded from issuer URLs.

**bootstrap url checks** = \[publicUrl, issuer, explicitKeyEndpoint]: The URL checks performed before storage intake.

**required issuer companions** = \[audience, publicUrl, admission]: An environment issuer requires a resource audience, a public URL and who may sign in, through a subject allowlist, a named forwarder or both.

**optional issuer companions** = \[keyUri, inlineKeys, timeout, strictType]: The remaining issuer settings may be omitted.

**refresh cooldown seconds** = 60: Minimum seconds between JWKS fetch attempts, including failed attempts.

**fresh key seconds** = 3600: Age in seconds of a successful JWKS fetch at which cached keys become refreshable.

**trusted key seconds** = 14400: Age in seconds of a successful JWKS fetch beyond which cached keys are no longer trusted.

**default key request seconds** = 10: Default complete-request timeout in seconds for each discovery or JWKS request.

**max key request seconds** = 300: Maximum complete-request timeout in seconds for each discovery or JWKS request.

**max key response bytes** = 1048576: Maximum bytes read from each discovery or JWKS response.

**key coordinate bytes** = 32: Byte width of P-256 coordinates and Ed25519 public keys.

**clock skew seconds** = 60: The stock validator's JWT clock tolerance in seconds.

**verified context** = \[clone, narrowToOwner]: The context operations that preserve the optional verified payload.

**session checks** = \[authenticateRequest, agreeWithPrincipal, agreeWithOwner]: The credential and session agreement checks on each request.

**owner resolver consumers** = \[mcpEdge, environmentOidc, delegation, platformFactory]: The consumers of the owner access port bound during serving.

**forwarding cap** = read: perspective, write: perspective, goals: reads, administers: no, manages: no: Forwarded roles may read Goals and have neither Goal work, owner administration nor group management.

**forwarding checks** = \[verifiedIdentityAndWriter, exactOwner, liveCredential, configuredCeiling, claimedReadCeiling, claimedGoalAccess, registeredOwner]: The identity, owner, time, role, read, Goal and registry checks for a forwarded request.

**owner erase forwarding checks** = \[verifiedIdentityAndWriter, exactOwner, liveCredential, configuredCeiling, claimedReadCeiling, claimedGoalAccess]: The checks for a forwarded request to the owner erase and content routes: every forwarding check except the registered owner, so a store that never held a person still marks a removed person removed, reads zero content counts and completes a content erase as a no-op.

**scope sources** = \[verifiedCredential, singleOwnerBoot]: The verified-credential and personal-owner boot paths that seal owner authority.

**engine permits** = \[entryRead, write]: The engine permit families an expired grant does not authorize.

**max trusted model chars** = 120: The Unicode character limit for credential-attested and caller-supplied model labels and for the retained portion of an echoed label.

**max host run extensions** = 8: Maximum validated host run attributes carried with Fact capture.

**default stream lifetime seconds** = 3600: Default seconds before the lifetime limit starts the final drain of an authenticated stream.

**final ready frames** = 16: Maximum frames delivered without waiting after the first authorization deadline.

**scope token byte bounds** = \[33, 126]: Inclusive ASCII byte bounds for each byte of a nonempty OAuth scope token.

**scope token excluded bytes** = \[34, 92]: The quote and backslash bytes excluded from an OAuth scope token.

**default scopes** = \["openid", "offline\_access"]: The built-in sign-in and refresh scopes, in advertisement order.

**public grant types** = \["authorization\_code", "refresh\_token"]: Flows advertised for the stateless public client, which uses the upstream sign-in and token endpoints.

**public client routes** = \[authorizationMetadata, registration]: Facade metadata and registration return the same configured public client; other deployments publish neither.

**registration checks** = \[nonemptyAbsoluteRedirects, publicAuthentication]: The redirect and token endpoint authentication checks on public-client registration.

**public registration auth method** = "none": The public token endpoint authentication method.

**delegated commands** = \[flat, dispatcherLeaf]: The two command kinds admitted for delegation, excluding resources and bare dispatchers.

**max delegated command chars** = 200: Maximum delegated tool identifier length in characters.

**grant issue checks** = \[finiteVerifiedBearer, sourceRole, sourceExpiry, nonManagingCeiling, currentMembership, registeredCommand, callerScope, deployment, attestedWriter]: The credential, membership, command and policy checks before issuing a delegation grant.

**grant redemption checks** = \[exactOwnerAndCommand, revocation, expiry, callerProfile, currentMembership]: The owner, command, validity and membership checks before admitting each delegated phase.

**grant revokers** = \[issuer, ownerManager]: The issuer and current owner managers who may revoke a grant.

**phase checks** = \[runtime, expiry, purpose, target]: Checks on each use of sealed delegated authority before a backend operation.

| key family | signature algorithms |
| --- | --- |
| rsa | \["RS256", "RS384", "RS512"] |
| p256 | \["ES256"] |
| ed25519 | \["EdDSA"] |
| sharedSecret | \[] |

- signature algorithms: The resolved key family determines the accepted signature algorithms.

**admit token type**: Strict mode accepts access-token types alone, while compatibility mode also accepts absent and generic types.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s1 : absentOrGeneric
  s0 --> s0 : access
  s0 --> s1 : other
  s1 --> s0 : absentOrGeneric
  s1 --> s0 : access
  s1 --> s1 : other
```

| transport | issuer transport |
| --- | --- |
| https | yes |
| loopbackHttp | yes |
| other | no |

- issuer transport: Issuer transport admits HTTPS and loopback HTTP.

**key transport**: Configured, discovered and redirected key endpoints use HTTPS, or loopback HTTP when their issuer is also loopback.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s0 : https
  s0 --> s0 : loopbackHttp
  s0 --> s1 : other
  s1 --> s0 : https
  s1 --> s1 : loopbackHttp
  s1 --> s1 : other
```

| uri | document | key source |
| --- | --- | --- |
| yes | yes | conflict |
| yes | no | endpoint |
| no | yes | inlineDocument |
| no | no | discovery |

- key source: A pinned document requires no fetch; explicit endpoints skip discovery, and the two overrides exclude each other.

| cached key | cached key lookup |
| --- | --- |
| fresh | returnCached |
| aging | tryRefresh |
| absent | waitForRefresh |

- cached key lookup: Aging hits may use an incumbent during refresh; absent or untrusted keys wait for the gate.

| allowlisted | forwarder | subject admission |
| --- | --- | --- |
| yes | yes | allow |
| yes | no | allow |
| no | yes | allow |
| no | no | refuse |

- subject admission: A verified subject comes in when the allowlist admits it or the host names it as a forwarder.

| subject allowlist setting | forwarder named | admit subject allowlist |
| --- | --- | --- |
| omitted | yes | yes |
| omitted | no | no |
| empty | yes | no |
| empty | no | no |
| populated | yes | yes |
| populated | no | yes |
| everyone | yes | yes |
| everyone | no | yes |
| everyoneBesideOthers | yes | no |
| everyoneBesideOthers | no | no |

- admit subject allowlist: Who may sign in is stated: single logins or everyone, and left out only where a forwarder is named, who then is the only one to come in.

| party check | admit authorized party |
| --- | --- |
| missingSingleAudience | yes |
| missingMultipleAudiences | no |
| listed | yes |
| unlisted | no |
| malformed | no |

- admit authorized party: A set route policy accepts a listed party or an omitted party with a single distinct audience.

| shaped field | host shape |
| --- | --- |
| identity | preserve |
| writer | preserve |
| path | preserve |
| runner | preserve |
| requiredOwner | preserve |
| roles | narrow |
| tools | narrow |
| expiry | narrow |

- host shape: Host shaping preserves attribution and owner confinement, and can only reduce rights, tool scope and time.

| authenticator forms | authenticator slot |
| --- | --- |
| neither | inherit |
| direct | useDirect |
| factory | buildWithPlatform |
| both | conflict |

- authenticator slot: How the selected layer supplies authentication.

| access ceiling | forwarded read limit |
| --- | --- |
| none | read: none, write: none, goals: works, administers: yes, manages: yes |
| fact | read: fact, write: fact, goals: works, administers: yes, manages: yes |
| abstraction | read: abstraction, write: abstraction, goals: works, administers: yes, manages: yes |
| perspective | read: perspective, write: perspective, goals: works, administers: yes, manages: yes |

- forwarded read limit: The limit a forwarded credential's required read claim sets: the role that reads and writes memory no higher than `read` and limits nothing else. The edge meets the configured capped role with it, so the forwarder states the reach of the party it acts for.

| goal access | forwarded goal limit |
| --- | --- |
| none | read: perspective, write: perspective, goals: none, administers: yes, manages: yes |
| reads | read: perspective, write: perspective, goals: reads, administers: yes, manages: yes |
| works | read: perspective, write: perspective, goals: works, administers: yes, manages: yes |

- forwarded goal limit: The limit a forwarded credential's required Goal claim sets: the role whose Goal access is `goals` and that limits nothing else. The edge meets the configured capped role with it beside the read limit, so a forwarded request names no Goal the party it acts for does not read.

| system writer source | system write writer |
| --- | --- |
| witnessAttested | attestedWriter |
| witnessSubject | subject |
| callerShaped | refused |

- system write writer: A System write keeps the writer the host attested when the runtime witness sealed the context, records the subject when the witness was given none, and commits nothing from a System-path context the witness did not seal.

| witness source | issues witness |
| --- | --- |
| construction | yes |
| sharedEngine | no |
| ownedEngine | no |

- issues witness: The runtime witnesses are issued with the engine they bind, and an engine value yields none afterwards, shared or owned.

| system hold | system power | system hold grants |
| --- | --- | --- |
| witness | systemWrite | yes |
| witness | read | yes |
| witness | cite | yes |
| witness | administer | yes |
| witness | ownerInverse | yes |
| witness | operate | yes |
| witness | sharedKeys | yes |
| contextSealer | systemWrite | yes |
| contextSealer | read | no |
| contextSealer | cite | no |
| contextSealer | administer | no |
| contextSealer | ownerInverse | no |
| contextSealer | operate | no |
| contextSealer | sharedKeys | no |

- system hold grants: The witness holds every power. A context sealer's contexts create new entries and nothing else, and the sealer operates nothing.

| attested | model claim | model label source |
| --- | --- | --- |
| yes | absent | credential |
| yes | matching | credential |
| yes | supplied | conflict |
| no | absent | unknown |
| no | matching | caller |
| no | supplied | caller |

- model label source: A verified model attestation supplies the label and conflicts with a different explicit label.

**stream lifetime**: The first deadline starts closing, every pulled item is delivered, and closing ends at the budget, a pending poll or source EOF.

```mermaid
stateDiagram-v2
  state "open" as s0
  state "closing" as s1
  state "ended" as s2
  s0 --> s1 : firstDeadline
  s0 --> s0 : ready
  s0 --> s0 : finalReady
  s0 --> s0 : sourcePending
  s0 --> s2 : sourceEnded
  s1 --> s1 : firstDeadline
  s1 --> s1 : ready
  s1 --> s2 : finalReady
  s1 --> s2 : sourcePending
  s1 --> s2 : sourceEnded
  s2 --> s2 : firstDeadline
  s2 --> s2 : ready
  s2 --> s2 : finalReady
  s2 --> s2 : sourcePending
  s2 --> s2 : sourceEnded
```

| protected resource | metadata path |
| --- | --- |
| origin | "/.well-known/oauth-protected-resource" |
| mcp | "/.well-known/oauth-protected-resource/mcp" |

- metadata path: The resource metadata URL used by an origin or MCP authentication challenge.

| blob operation | delegate blob operation |
| --- | --- |
| delivery | yes |
| verifiedCollection | yes |
| ownerReconciliation | no |

- delegate blob operation: Owner reconciliation requires owner authority.

✓ **only the witness attests a system writer**: Only the runtime witness's seal attests a System write's writer.

`∀ (source : Proxiima.Authentication.SystemWriterSource), Proxiima.Authentication.systemWriteWriter source = Proxiima.Authentication.SystemWriteRecord.attestedWriter → source = Proxiima.Authentication.SystemWriterSource.witnessAttested`

✓ **only construction issues the witness**: Only the engine's constructor issues the runtime witness: holding the engine, even outright, mints none.

`∀ (source : Proxiima.Authentication.WitnessSource), Proxiima.Authentication.issuesWitness source = true → source = Proxiima.Authentication.WitnessSource.construction`

✓ **the context sealer only writes**: A context sealer reaches the System write and nothing else: a context it seals reads nothing through the engine's gates and its writes name no committed state; it replays no key another writer wrote, administers no owner and is granted no owner-inverse lane, and the sealer reaches no lane that takes the witness itself.

`∀ (power : Proxiima.Authentication.SystemPower), Proxiima.Authentication.systemHoldGrants Proxiima.Authentication.SystemHold.contextSealer power = true ↔ power = Proxiima.Authentication.SystemPower.systemWrite`

## Citations

**Citation source**: The two ways a supplied citation resolves an object.

- reference
- inlineObject

**Inline fields**: Completeness of the inline schema, version and payload triple.

- absent
- incomplete
- complete

**Reference resolution**: How a referenced object relates to the owner of the writing version.

- sameOwner
- otherOwner
- missing

**Inline key field**: The fields that identify an inline cited object.

- owner
- schema
- contentHash

**Citing fact sort key**: The descending keyset order of the visible Facts citing an object.

- createdAtDescending
- memoryIdDescending

**Upload status**: Storage status of a transfer row.

- pending
- completed
- aborted
- expired

**Upload lookup**: Whether the content-identity lookup found an upload and its current status.

- found
- missing

**Upload citation outcome**: Outcomes of looking up an upload by the cited content identity.

- supported
- terminalConflict
- missing

**Publication set**: What a transfer finds in the completed source upload set.

- missing
- allExact
- containsInvalid

**Expectation field**: The metadata fixed for a prepared upload.

- contentHash
- byteLength
- mediaType
- filename

**Upload step**: Steps of upload publication from signing to transfer-copy retirement.

- prepareSignedLength
- stageVerifiedCanonicalBytes
- commitCorpusAndUpload
- attemptPendingCleanup

**Changed rows**: Row count returned by a write guarded by exact upload identity.

- none
- one
- many

**Abort outcome**: Outcomes of classifying a guarded abort.

- wonPending
- completed
- alreadyAborted
- alreadyExpired
- invalid

**Completion outcome**: Outcomes of classifying a guarded completion.

- wonPending
- sameObjectReplay
- aborted
- expired
- invalid

**Stage outcome**: Outcomes of classifying a guarded canonical locator write.

- staged
- replay
- repairAborted
- repairExpired
- invalid

**Upload lock**: Locks acquired to settle an upload.

- owner
- canonicalKey
- uploadRow

**Binding outcome**: Delivery binds exactly one registered read operation to its runtime.

- runtimeMismatch
- operationNotRegisteredRead
- bound

**Read route**: The common authority routes of verified collection and host delivery.

- owner
- goalPublication

**Read selection**: The selected upload identity for one authorized read.

- latestCompleted
- exactCaptured

**Completed upload sort key**: Ordering keys for completed uploads on the owner route.

- bytesHeldFirst
- completionDescendingNullsLast
- uploadIdDescending

**Metadata check**: The integrity checks for stored read and staged metadata.

- nonnegativeLength
- fullDigests
- storedTimestampWhenRequired

**Verified read step**: Byte disclosure steps for an in-process read.

- authorizeAndResolveExactRecord
- checkDeclaredLengthAgainstCeiling
- streamWithinDeclaredLength
- verifyLengthAndDigests
- endOnVerdict

**Locator field**: Exact locator checks required before honoring a stored record.

- store
- bucket
- canonicalMintingKey

**Reuse field**: What two receipts must share for one to mount the other's bytes.

- owner
- citedBlob
- objectStore
- bucket
- sha256
- byteLength

**Reuse action**: What a completing upload does with one earlier receipt.

- mount
- keepOwn
- refuseIntegrity

**Proposal kind**: What the object store proposed before the completing transaction. `keepOwn` keeps the upload's own object whatever the locks show: a store that does not reuse proposes it, and so does a completion whose refreshes ran out.

- mount
- own
- keepOwn

**Proposal settlement**: How the completing transaction settles a proposal.

- mount
- own
- refresh

**Publication lock**: Locks a completing upload takes.

- owner
- canonicalKeys
- uploadRow
- citedBlob

**inline key** = \[owner, schema, contentHash]: The owner, schema and content hash deduplicate an inline cited object.

**citing fact order** = \[createdAtDescending, memoryIdDescending]: Citing Facts page strictly beyond the last row in this order.

**upload receipt field** = "content\_hash": The upload Fact's receipt payload key, within its owner and schema scope.

**expectation order** = \[contentHash, byteLength, mediaType, filename]: Completion compares these fields to the staged metadata in order before admitting the Fact.

**max filename bytes** = 255: Largest prepared filename in bytes.

**max media type bytes** = 127: Largest prepared media type in bytes.

**max initial stage reserve** = 8388608: Largest initial reservation for a retained upload body in bytes.

**max held digests** = 1000: Largest digest batch for a held-object lookup.

**canonical prefix** = "objects/": Prefix of the canonical key derived from a server-issued upload ID.

**transfer prefix** = "pending/": Prefix of the transfer key a prepared upload signs.

**upload publication order** = \[prepareSignedLength, stageVerifiedCanonicalBytes, commitCorpusAndUpload, attemptPendingCleanup]: Publication stages verified bytes before the atomic corpus commit and treats cleanup as best effort.

**stage source** = \[canonical, transfer]: Staging uses the recorded canonical key when present and otherwise uses the transfer key.

**settlement lock order** = \[owner, canonicalKey, uploadRow]: Upload settlements take the owner fence, canonical key fence and any needed upload row lock in that order.

**signed link seconds** = 300: Seconds a signed read link lives: a bearer for its one object, unlike per-request host delivery.

**read url tool** = "core\_read\_url": The tool the stock host answers with a signed read link.

**read url operation** = "core\_fact:citation\_of\_fact": The registered read the stock host binds delivery to: a link needs the Fact's citation, which names the file.

**completed upload order** = \[bytesHeldFirst, completionDescendingNullsLast, uploadIdDescending]: Reads prefer a receipt holding bytes, then the latest completion, then the highest upload id.

**stored metadata checks** = \[nonnegativeLength, fullDigests, storedTimestampWhenRequired]: Reads require stored length, full digests and the timestamp required by the row's state.

**verified read order** = \[authorizeAndResolveExactRecord, checkDeclaredLengthAgainstCeiling, streamWithinDeclaredLength, verifyLengthAndDigests, endOnVerdict]: Verified reads admit before provider access, stream no byte past the declared length, and end only on the length and digest verdict: a chunk is unverified until the stream ends, and a collecting read returns bytes only then.

**locator fields** = \[store, bucket, canonicalMintingKey]: Require the configured store and bucket and the canonical key of the upload that minted the bytes.

**reuse fields** = \[owner, citedBlob, objectStore, bucket, sha256, byteLength]: An upload mounts an earlier receipt's bytes only within one owner, one cited file (owner, schema and BLAKE3), one object store and bucket, and equal SHA-256 and length. Filename, media type and writer never select bytes.

**reuse refresh max** = 3: How many times one completion proposes again after finding its proposal stale. After the last it proposes `keepOwn`, which settles (`keeping_the_own_object_never_refreshes`).

**publication lock order** = \[owner, canonicalKeys, uploadRow, citedBlob]: Completion takes the owner fence, then the sorted canonical keys of its own upload and of the payload it mounts, then its upload row, then its cited file's row, which serializes completions of one file. Abort and expiry keep `settlementLockOrder`.

| kind | citation allowed |
| --- | --- |
| Fact | yes |
| Abstraction | yes |
| Perspective | no |

- citation allowed: Which Memory kinds can carry their one optional cited object.

| has reference | inline fields | citation input |
| --- | --- | --- |
| yes | absent | reference |
| yes | incomplete | — |
| yes | complete | — |
| no | absent | — |
| no | incomplete | — |
| no | complete | inlineObject |

- citation input: Accept an existing object or a complete inline triple, with neither overlap nor incomplete input.

| reference resolution | reference admitted |
| --- | --- |
| sameOwner | yes |
| otherOwner | no |
| missing | no |

- reference admitted: Only the owner's existing cited object satisfies a reference at commit.

| upload lookup | upload supports citation |
| --- | --- |
| found (pending) | supported |
| found (completed) | supported |
| found (aborted) | terminalConflict |
| found (expired) | terminalConflict |
| missing | missing |

- upload supports citation: A live match supports citation, a terminal match conflicts, and an absent match is missing.

| publication set | transferable publication |
| --- | --- |
| missing | no |
| allExact | yes |
| containsInvalid | no |

- transferable publication: Transfer requires at least one completed upload and refuses any mixed invalid set.

| upload status | changed rows | abort outcome |
| --- | --- | --- |
| pending | none | invalid |
| pending | one | wonPending |
| pending | many | invalid |
| completed | none | completed |
| completed | one | wonPending |
| completed | many | invalid |
| aborted | none | alreadyAborted |
| aborted | one | wonPending |
| aborted | many | invalid |
| expired | none | alreadyExpired |
| expired | one | wonPending |
| expired | many | invalid |

- abort outcome: Abort preserves completed bytes and classifies a missed update against the locked status.

| upload status | changed rows | same object | completion outcome |
| --- | --- | --- | --- |
| pending | none | yes | invalid |
| pending | none | no | invalid |
| pending | one | yes | wonPending |
| pending | one | no | wonPending |
| pending | many | yes | invalid |
| pending | many | no | invalid |
| completed | none | yes | sameObjectReplay |
| completed | none | no | invalid |
| completed | one | yes | invalid |
| completed | one | no | invalid |
| completed | many | yes | invalid |
| completed | many | no | invalid |
| aborted | none | yes | aborted |
| aborted | none | no | aborted |
| aborted | one | yes | invalid |
| aborted | one | no | invalid |
| aborted | many | yes | invalid |
| aborted | many | no | invalid |
| expired | none | yes | expired |
| expired | none | no | expired |
| expired | one | yes | invalid |
| expired | one | no | invalid |
| expired | many | yes | invalid |
| expired | many | no | invalid |

- completion outcome: Completion replays the same finished object and refuses terminal failure or a contradictory write.

| upload status | changed rows | has object | stage outcome |
| --- | --- | --- | --- |
| pending | none | yes | invalid |
| pending | none | no | invalid |
| pending | one | yes | staged |
| pending | one | no | staged |
| pending | many | yes | invalid |
| pending | many | no | invalid |
| completed | none | yes | replay |
| completed | none | no | invalid |
| completed | one | yes | invalid |
| completed | one | no | invalid |
| completed | many | yes | invalid |
| completed | many | no | invalid |
| aborted | none | yes | repairAborted |
| aborted | none | no | repairAborted |
| aborted | one | yes | invalid |
| aborted | one | no | invalid |
| aborted | many | yes | invalid |
| aborted | many | no | invalid |
| expired | none | yes | repairExpired |
| expired | none | no | repairExpired |
| expired | one | yes | invalid |
| expired | one | no | invalid |
| expired | many | yes | invalid |
| expired | many | no | invalid |

- stage outcome: A lost stage replays a completed upload with an object or repairs the terminal canonical copy.

| runtime matches | registered read | bind delivery |
| --- | --- | --- |
| yes | yes | bound |
| yes | no | operationNotRegisteredRead |
| no | yes | runtimeMismatch |
| no | no | runtimeMismatch |

- bind delivery: A foreign runtime is refused first; the bound operation must be an exact registered read.

| read route | upload status | select upload |
| --- | --- | --- |
| owner | pending | — |
| owner | completed | latestCompleted |
| owner | aborted | — |
| owner | expired | — |
| goalPublication | pending | — |
| goalPublication | completed | exactCaptured |
| goalPublication | aborted | — |
| goalPublication | expired | — |

- select upload: Owner reads choose the latest completed upload; Goal reads use the captured upload.

| owner | cited blob | object store | bucket | sha256 | byte length | held | verified | reuse action |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| yes | yes | yes | yes | yes | yes | yes | yes | mount |
| yes | yes | yes | yes | yes | yes | yes | no | keepOwn |
| yes | yes | yes | yes | yes | yes | no | yes | keepOwn |
| yes | yes | yes | yes | yes | yes | no | no | keepOwn |
| yes | yes | yes | yes | yes | no | yes | yes | refuseIntegrity |
| yes | yes | yes | yes | yes | no | yes | no | refuseIntegrity |
| yes | yes | yes | yes | yes | no | no | yes | keepOwn |
| yes | yes | yes | yes | yes | no | no | no | keepOwn |
| yes | yes | yes | yes | no | yes | yes | yes | refuseIntegrity |
| yes | yes | yes | yes | no | yes | yes | no | refuseIntegrity |
| yes | yes | yes | yes | no | yes | no | yes | keepOwn |
| yes | yes | yes | yes | no | yes | no | no | keepOwn |
| yes | yes | yes | yes | no | no | yes | yes | refuseIntegrity |
| yes | yes | yes | yes | no | no | yes | no | refuseIntegrity |
| yes | yes | yes | yes | no | no | no | yes | keepOwn |
| yes | yes | yes | yes | no | no | no | no | keepOwn |
| yes | yes | yes | no | yes | yes | yes | yes | keepOwn |
| yes | yes | yes | no | yes | yes | yes | no | keepOwn |
| yes | yes | yes | no | yes | yes | no | yes | keepOwn |
| yes | yes | yes | no | yes | yes | no | no | keepOwn |
| yes | yes | yes | no | yes | no | yes | yes | refuseIntegrity |
| yes | yes | yes | no | yes | no | yes | no | refuseIntegrity |
| yes | yes | yes | no | yes | no | no | yes | keepOwn |
| yes | yes | yes | no | yes | no | no | no | keepOwn |
| yes | yes | yes | no | no | yes | yes | yes | refuseIntegrity |
| yes | yes | yes | no | no | yes | yes | no | refuseIntegrity |
| yes | yes | yes | no | no | yes | no | yes | keepOwn |
| yes | yes | yes | no | no | yes | no | no | keepOwn |
| yes | yes | yes | no | no | no | yes | yes | refuseIntegrity |
| yes | yes | yes | no | no | no | yes | no | refuseIntegrity |
| yes | yes | yes | no | no | no | no | yes | keepOwn |
| yes | yes | yes | no | no | no | no | no | keepOwn |
| yes | yes | no | yes | yes | yes | yes | yes | keepOwn |
| yes | yes | no | yes | yes | yes | yes | no | keepOwn |
| yes | yes | no | yes | yes | yes | no | yes | keepOwn |
| yes | yes | no | yes | yes | yes | no | no | keepOwn |
| yes | yes | no | yes | yes | no | yes | yes | refuseIntegrity |
| yes | yes | no | yes | yes | no | yes | no | refuseIntegrity |
| yes | yes | no | yes | yes | no | no | yes | keepOwn |
| yes | yes | no | yes | yes | no | no | no | keepOwn |
| yes | yes | no | yes | no | yes | yes | yes | refuseIntegrity |
| yes | yes | no | yes | no | yes | yes | no | refuseIntegrity |
| yes | yes | no | yes | no | yes | no | yes | keepOwn |
| yes | yes | no | yes | no | yes | no | no | keepOwn |
| yes | yes | no | yes | no | no | yes | yes | refuseIntegrity |
| yes | yes | no | yes | no | no | yes | no | refuseIntegrity |
| yes | yes | no | yes | no | no | no | yes | keepOwn |
| yes | yes | no | yes | no | no | no | no | keepOwn |
| yes | yes | no | no | yes | yes | yes | yes | keepOwn |
| yes | yes | no | no | yes | yes | yes | no | keepOwn |
| yes | yes | no | no | yes | yes | no | yes | keepOwn |
| yes | yes | no | no | yes | yes | no | no | keepOwn |
| yes | yes | no | no | yes | no | yes | yes | refuseIntegrity |
| yes | yes | no | no | yes | no | yes | no | refuseIntegrity |
| yes | yes | no | no | yes | no | no | yes | keepOwn |
| yes | yes | no | no | yes | no | no | no | keepOwn |
| yes | yes | no | no | no | yes | yes | yes | refuseIntegrity |
| yes | yes | no | no | no | yes | yes | no | refuseIntegrity |
| yes | yes | no | no | no | yes | no | yes | keepOwn |
| yes | yes | no | no | no | yes | no | no | keepOwn |
| yes | yes | no | no | no | no | yes | yes | refuseIntegrity |
| yes | yes | no | no | no | no | yes | no | refuseIntegrity |
| yes | yes | no | no | no | no | no | yes | keepOwn |
| yes | yes | no | no | no | no | no | no | keepOwn |
| yes | no | yes | yes | yes | yes | yes | yes | keepOwn |
| yes | no | yes | yes | yes | yes | yes | no | keepOwn |
| yes | no | yes | yes | yes | yes | no | yes | keepOwn |
| yes | no | yes | yes | yes | yes | no | no | keepOwn |
| yes | no | yes | yes | yes | no | yes | yes | keepOwn |
| yes | no | yes | yes | yes | no | yes | no | keepOwn |
| yes | no | yes | yes | yes | no | no | yes | keepOwn |
| yes | no | yes | yes | yes | no | no | no | keepOwn |
| yes | no | yes | yes | no | yes | yes | yes | keepOwn |
| yes | no | yes | yes | no | yes | yes | no | keepOwn |
| yes | no | yes | yes | no | yes | no | yes | keepOwn |
| yes | no | yes | yes | no | yes | no | no | keepOwn |
| yes | no | yes | yes | no | no | yes | yes | keepOwn |
| yes | no | yes | yes | no | no | yes | no | keepOwn |
| yes | no | yes | yes | no | no | no | yes | keepOwn |
| yes | no | yes | yes | no | no | no | no | keepOwn |
| yes | no | yes | no | yes | yes | yes | yes | keepOwn |
| yes | no | yes | no | yes | yes | yes | no | keepOwn |
| yes | no | yes | no | yes | yes | no | yes | keepOwn |
| yes | no | yes | no | yes | yes | no | no | keepOwn |
| yes | no | yes | no | yes | no | yes | yes | keepOwn |
| yes | no | yes | no | yes | no | yes | no | keepOwn |
| yes | no | yes | no | yes | no | no | yes | keepOwn |
| yes | no | yes | no | yes | no | no | no | keepOwn |
| yes | no | yes | no | no | yes | yes | yes | keepOwn |
| yes | no | yes | no | no | yes | yes | no | keepOwn |
| yes | no | yes | no | no | yes | no | yes | keepOwn |
| yes | no | yes | no | no | yes | no | no | keepOwn |
| yes | no | yes | no | no | no | yes | yes | keepOwn |
| yes | no | yes | no | no | no | yes | no | keepOwn |
| yes | no | yes | no | no | no | no | yes | keepOwn |
| yes | no | yes | no | no | no | no | no | keepOwn |
| yes | no | no | yes | yes | yes | yes | yes | keepOwn |
| yes | no | no | yes | yes | yes | yes | no | keepOwn |
| yes | no | no | yes | yes | yes | no | yes | keepOwn |
| yes | no | no | yes | yes | yes | no | no | keepOwn |
| yes | no | no | yes | yes | no | yes | yes | keepOwn |
| yes | no | no | yes | yes | no | yes | no | keepOwn |
| yes | no | no | yes | yes | no | no | yes | keepOwn |
| yes | no | no | yes | yes | no | no | no | keepOwn |
| yes | no | no | yes | no | yes | yes | yes | keepOwn |
| yes | no | no | yes | no | yes | yes | no | keepOwn |
| yes | no | no | yes | no | yes | no | yes | keepOwn |
| yes | no | no | yes | no | yes | no | no | keepOwn |
| yes | no | no | yes | no | no | yes | yes | keepOwn |
| yes | no | no | yes | no | no | yes | no | keepOwn |
| yes | no | no | yes | no | no | no | yes | keepOwn |
| yes | no | no | yes | no | no | no | no | keepOwn |
| yes | no | no | no | yes | yes | yes | yes | keepOwn |
| yes | no | no | no | yes | yes | yes | no | keepOwn |
| yes | no | no | no | yes | yes | no | yes | keepOwn |
| yes | no | no | no | yes | yes | no | no | keepOwn |
| yes | no | no | no | yes | no | yes | yes | keepOwn |
| yes | no | no | no | yes | no | yes | no | keepOwn |
| yes | no | no | no | yes | no | no | yes | keepOwn |
| yes | no | no | no | yes | no | no | no | keepOwn |
| yes | no | no | no | no | yes | yes | yes | keepOwn |
| yes | no | no | no | no | yes | yes | no | keepOwn |
| yes | no | no | no | no | yes | no | yes | keepOwn |
| yes | no | no | no | no | yes | no | no | keepOwn |
| yes | no | no | no | no | no | yes | yes | keepOwn |
| yes | no | no | no | no | no | yes | no | keepOwn |
| yes | no | no | no | no | no | no | yes | keepOwn |
| yes | no | no | no | no | no | no | no | keepOwn |
| no | yes | yes | yes | yes | yes | yes | yes | keepOwn |
| no | yes | yes | yes | yes | yes | yes | no | keepOwn |
| no | yes | yes | yes | yes | yes | no | yes | keepOwn |
| no | yes | yes | yes | yes | yes | no | no | keepOwn |
| no | yes | yes | yes | yes | no | yes | yes | keepOwn |
| no | yes | yes | yes | yes | no | yes | no | keepOwn |
| no | yes | yes | yes | yes | no | no | yes | keepOwn |
| no | yes | yes | yes | yes | no | no | no | keepOwn |
| no | yes | yes | yes | no | yes | yes | yes | keepOwn |
| no | yes | yes | yes | no | yes | yes | no | keepOwn |
| no | yes | yes | yes | no | yes | no | yes | keepOwn |
| no | yes | yes | yes | no | yes | no | no | keepOwn |
| no | yes | yes | yes | no | no | yes | yes | keepOwn |
| no | yes | yes | yes | no | no | yes | no | keepOwn |
| no | yes | yes | yes | no | no | no | yes | keepOwn |
| no | yes | yes | yes | no | no | no | no | keepOwn |
| no | yes | yes | no | yes | yes | yes | yes | keepOwn |
| no | yes | yes | no | yes | yes | yes | no | keepOwn |
| no | yes | yes | no | yes | yes | no | yes | keepOwn |
| no | yes | yes | no | yes | yes | no | no | keepOwn |
| no | yes | yes | no | yes | no | yes | yes | keepOwn |
| no | yes | yes | no | yes | no | yes | no | keepOwn |
| no | yes | yes | no | yes | no | no | yes | keepOwn |
| no | yes | yes | no | yes | no | no | no | keepOwn |
| no | yes | yes | no | no | yes | yes | yes | keepOwn |
| no | yes | yes | no | no | yes | yes | no | keepOwn |
| no | yes | yes | no | no | yes | no | yes | keepOwn |
| no | yes | yes | no | no | yes | no | no | keepOwn |
| no | yes | yes | no | no | no | yes | yes | keepOwn |
| no | yes | yes | no | no | no | yes | no | keepOwn |
| no | yes | yes | no | no | no | no | yes | keepOwn |
| no | yes | yes | no | no | no | no | no | keepOwn |
| no | yes | no | yes | yes | yes | yes | yes | keepOwn |
| no | yes | no | yes | yes | yes | yes | no | keepOwn |
| no | yes | no | yes | yes | yes | no | yes | keepOwn |
| no | yes | no | yes | yes | yes | no | no | keepOwn |
| no | yes | no | yes | yes | no | yes | yes | keepOwn |
| no | yes | no | yes | yes | no | yes | no | keepOwn |
| no | yes | no | yes | yes | no | no | yes | keepOwn |
| no | yes | no | yes | yes | no | no | no | keepOwn |
| no | yes | no | yes | no | yes | yes | yes | keepOwn |
| no | yes | no | yes | no | yes | yes | no | keepOwn |
| no | yes | no | yes | no | yes | no | yes | keepOwn |
| no | yes | no | yes | no | yes | no | no | keepOwn |
| no | yes | no | yes | no | no | yes | yes | keepOwn |
| no | yes | no | yes | no | no | yes | no | keepOwn |
| no | yes | no | yes | no | no | no | yes | keepOwn |
| no | yes | no | yes | no | no | no | no | keepOwn |
| no | yes | no | no | yes | yes | yes | yes | keepOwn |
| no | yes | no | no | yes | yes | yes | no | keepOwn |
| no | yes | no | no | yes | yes | no | yes | keepOwn |
| no | yes | no | no | yes | yes | no | no | keepOwn |
| no | yes | no | no | yes | no | yes | yes | keepOwn |
| no | yes | no | no | yes | no | yes | no | keepOwn |
| no | yes | no | no | yes | no | no | yes | keepOwn |
| no | yes | no | no | yes | no | no | no | keepOwn |
| no | yes | no | no | no | yes | yes | yes | keepOwn |
| no | yes | no | no | no | yes | yes | no | keepOwn |
| no | yes | no | no | no | yes | no | yes | keepOwn |
| no | yes | no | no | no | yes | no | no | keepOwn |
| no | yes | no | no | no | no | yes | yes | keepOwn |
| no | yes | no | no | no | no | yes | no | keepOwn |
| no | yes | no | no | no | no | no | yes | keepOwn |
| no | yes | no | no | no | no | no | no | keepOwn |
| no | no | yes | yes | yes | yes | yes | yes | keepOwn |
| no | no | yes | yes | yes | yes | yes | no | keepOwn |
| no | no | yes | yes | yes | yes | no | yes | keepOwn |
| no | no | yes | yes | yes | yes | no | no | keepOwn |
| no | no | yes | yes | yes | no | yes | yes | keepOwn |
| no | no | yes | yes | yes | no | yes | no | keepOwn |
| no | no | yes | yes | yes | no | no | yes | keepOwn |
| no | no | yes | yes | yes | no | no | no | keepOwn |
| no | no | yes | yes | no | yes | yes | yes | keepOwn |
| no | no | yes | yes | no | yes | yes | no | keepOwn |
| no | no | yes | yes | no | yes | no | yes | keepOwn |
| no | no | yes | yes | no | yes | no | no | keepOwn |
| no | no | yes | yes | no | no | yes | yes | keepOwn |
| no | no | yes | yes | no | no | yes | no | keepOwn |
| no | no | yes | yes | no | no | no | yes | keepOwn |
| no | no | yes | yes | no | no | no | no | keepOwn |
| no | no | yes | no | yes | yes | yes | yes | keepOwn |
| no | no | yes | no | yes | yes | yes | no | keepOwn |
| no | no | yes | no | yes | yes | no | yes | keepOwn |
| no | no | yes | no | yes | yes | no | no | keepOwn |
| no | no | yes | no | yes | no | yes | yes | keepOwn |
| no | no | yes | no | yes | no | yes | no | keepOwn |
| no | no | yes | no | yes | no | no | yes | keepOwn |
| no | no | yes | no | yes | no | no | no | keepOwn |
| no | no | yes | no | no | yes | yes | yes | keepOwn |
| no | no | yes | no | no | yes | yes | no | keepOwn |
| no | no | yes | no | no | yes | no | yes | keepOwn |
| no | no | yes | no | no | yes | no | no | keepOwn |
| no | no | yes | no | no | no | yes | yes | keepOwn |
| no | no | yes | no | no | no | yes | no | keepOwn |
| no | no | yes | no | no | no | no | yes | keepOwn |
| no | no | yes | no | no | no | no | no | keepOwn |
| no | no | no | yes | yes | yes | yes | yes | keepOwn |
| no | no | no | yes | yes | yes | yes | no | keepOwn |
| no | no | no | yes | yes | yes | no | yes | keepOwn |
| no | no | no | yes | yes | yes | no | no | keepOwn |
| no | no | no | yes | yes | no | yes | yes | keepOwn |
| no | no | no | yes | yes | no | yes | no | keepOwn |
| no | no | no | yes | yes | no | no | yes | keepOwn |
| no | no | no | yes | yes | no | no | no | keepOwn |
| no | no | no | yes | no | yes | yes | yes | keepOwn |
| no | no | no | yes | no | yes | yes | no | keepOwn |
| no | no | no | yes | no | yes | no | yes | keepOwn |
| no | no | no | yes | no | yes | no | no | keepOwn |
| no | no | no | yes | no | no | yes | yes | keepOwn |
| no | no | no | yes | no | no | yes | no | keepOwn |
| no | no | no | yes | no | no | no | yes | keepOwn |
| no | no | no | yes | no | no | no | no | keepOwn |
| no | no | no | no | yes | yes | yes | yes | keepOwn |
| no | no | no | no | yes | yes | yes | no | keepOwn |
| no | no | no | no | yes | yes | no | yes | keepOwn |
| no | no | no | no | yes | yes | no | no | keepOwn |
| no | no | no | no | yes | no | yes | yes | keepOwn |
| no | no | no | no | yes | no | yes | no | keepOwn |
| no | no | no | no | yes | no | no | yes | keepOwn |
| no | no | no | no | yes | no | no | no | keepOwn |
| no | no | no | no | no | yes | yes | yes | keepOwn |
| no | no | no | no | no | yes | yes | no | keepOwn |
| no | no | no | no | no | yes | no | yes | keepOwn |
| no | no | no | no | no | yes | no | no | keepOwn |
| no | no | no | no | no | no | yes | yes | keepOwn |
| no | no | no | no | no | no | yes | no | keepOwn |
| no | no | no | no | no | no | no | yes | keepOwn |
| no | no | no | no | no | no | no | no | keepOwn |

- reuse action: Mount an earlier receipt's bytes exactly when it is this owner's, of this cited file, in this object store and bucket, records the same SHA-256 and length, holds its bytes, and those bytes were read and hashed equal. A receipt of the same cited file, and so the same BLAKE3, holding bytes under another SHA-256 or length is a contradiction the completion refuses.

| proposal kind | witness holds | unseen payload | settle proposal |
| --- | --- | --- | --- |
| mount | yes | yes | mount |
| mount | yes | no | mount |
| mount | no | yes | refresh |
| mount | no | no | refresh |
| own | yes | yes | refresh |
| own | yes | no | own |
| own | no | yes | refresh |
| own | no | no | own |
| keepOwn | yes | yes | own |
| keepOwn | yes | no | own |
| keepOwn | no | yes | own |
| keepOwn | no | no | own |

- settle proposal: Under its locks the completion re-reads what the proposal rested on. A mount needs its witness receipt still holding the proposed bytes. Keeping its own object needs every earlier payload it now finds to be one the proposal saw fail. Otherwise nothing is written and a new proposal is made.

✓ **reuse iff verified local match**: An upload mounts an earlier receipt only on a verified match of every field of `reuseFields` that holds its bytes.

`∀ (owner citedBlob objectStore bucket sha256 byteLength held verified : Bool), Proxiima.Citations.reuseAction owner citedBlob objectStore bucket sha256 byteLength held verified = Proxiima.Citations.ReuseAction.mount ↔ owner = true ∧ citedBlob = true ∧ objectStore = true ∧ bucket = true ∧ sha256 = true ∧ byteLength = true ∧ held = true ∧ verified = true`

✓ **reuse stays in one owner store and file**: Reuse never crosses an owner, a cited file or an object store.

`∀ (bucket sha256 byteLength held verified : Bool), Proxiima.Citations.reuseAction false true true bucket sha256 byteLength held verified ≠ Proxiima.Citations.ReuseAction.mount ∧ Proxiima.Citations.reuseAction true false true bucket sha256 byteLength held verified ≠ Proxiima.Citations.ReuseAction.mount ∧ Proxiima.Citations.reuseAction true true false bucket sha256 byteLength held verified ≠ Proxiima.Citations.ReuseAction.mount`

✓ **a changed observation refreshes**: A payload committed since the proposal, or a witness gone since, refreshes: two uploads that both proposed their own object cannot both keep it unless one gives up on reuse.

`∀ (witnessHolds unseenPayload : Bool), Proxiima.Citations.settleProposal Proxiima.Citations.ProposalKind.own witnessHolds true = Proxiima.Citations.ProposalSettlement.refresh ∧ Proxiima.Citations.settleProposal Proxiima.Citations.ProposalKind.mount false unseenPayload = Proxiima.Citations.ProposalSettlement.refresh`

✓ **keeping the own object never refreshes**: A completion that keeps its own object never refreshes: an extra copy of the bytes, never a failed upload.

`∀ (witnessHolds unseenPayload : Bool), Proxiima.Citations.settleProposal Proxiima.Citations.ProposalKind.keepOwn witnessHolds unseenPayload = Proxiima.Citations.ProposalSettlement.own`

## Composition

**Header supplier**: The supplier of a request header service.

- boot
- requestExtension
- allowlistProjection

**Header use**: Operations on the request header service.

- storeName
- lookupName
- debug

**Header name**: Which form of a header name a request header operation uses.

- lowercase
- namesOnly

**Registered name**: The macro registration inputs that name a schema or tool.

- typedSchema
- opaqueCitation
- tool

**Prefix syntax**: What a registration accepts after the spiice prefix.

- slash
- underscore

**Prefix check**: Where registration checks a declared name's prefix.

- compileTime
- registration

**Schema identity part**: Which identity components distinguish registered schemas and persisted Memory selectors.

- id
- version
- kind

**Schema identity use**: Which use of a schema identity freeze checks for uniqueness.

- registration
- persistedMemory

**Contract check**: Contract checks whose relative order determines the first refusal.

- registrationAgreement
- projectionUniformity
- projectionReachability
- bespokeLegAuthority
- surfaceReachability
- lifecycleLegs

**Core declaration refusal**: Refusals for substrate-only declarations.

- resources
- kernelSurfaces

**Tag position**: The two character positions of a capability tag.

- first
- subsequent

**Tag character**: Character classes distinguished by the capability tag grammar.

- asciiLowercase
- asciiDigit
- hyphen
- other

**Agreement check**: The agreement checks between a linked registry and a declared contract.

- declaredSchemaHasRegistration
- registeredSchemaHasDeclaration
- declaredToolHasRegistration

**Natural key check**: Conditions that match a natural key declaration to its registration.

- matchingSchemaIdWhenPresent
- uniqueColumns
- matchesTypedRegistration

**Bundle schema**: Schema declarations the bundle macro may carry.

- entity
- factWithoutTable
- typedCitation
- opaqueCitation

**contract check order** = \[registrationAgreement, projectionUniformity, projectionReachability, bespokeLegAuthority, surfaceReachability, lifecycleLegs]: Check registration before projection and bespoke-leg authority before lifecycle coverage.

**contract agreement** = \[declaredSchemaHasRegistration, registeredSchemaHasDeclaration, declaredToolHasRegistration]: Each contract covers its schema registrations in both directions and every declared tool is registered.

**natural key agreement** = \[matchingSchemaIdWhenPresent, uniqueColumns, matchesTypedRegistration]: Natural key agreement requires unique columns and the registered typed declaration.

| header supplier | may supply request headers |
| --- | --- |
| boot | no |
| requestExtension | no |
| allowlistProjection | yes |

- may supply request headers: Only the transport's per-request allowlist projection may supply request headers.

| header use | request header names |
| --- | --- |
| storeName | lowercase |
| lookupName | lowercase |
| debug | namesOnly |

- request header names: Header storage and lookup normalize names and debug shows only names.

| registered | matching name | host tool eligible |
| --- | --- | --- |
| yes | yes | no |
| yes | no | no |
| no | yes | yes |
| no | no | no |

- host tool eligible: Whether the host declaration can supply the requested tool's behavior.

| registered name | prefix syntax | prefix check |
| --- | --- | --- |
| typedSchema | slash | compileTime |
| opaqueCitation | slash | registration |
| tool | underscore | compileTime |

- prefix syntax: Schema IDs continue the spiice name with a slash, tool names with an underscore.
- prefix check: Typed schemas and tool names are checked at compile time, and opaque IDs at registration.

| schema identity use | schema identity |
| --- | --- |
| registration | \[id, version, kind] |
| persistedMemory | \[kind, id] |

- schema identity: Registrations are unique by full identity and persisted Memory selectors omit version.

| core | resources | kernel surfaces | core declarations |
| --- | --- | --- | --- |
| yes | yes | yes | yes |
| yes | yes | no | yes |
| yes | no | yes | yes |
| yes | no | no | yes |
| no | yes | yes | refused: resources |
| no | yes | no | refused: resources |
| no | no | yes | refused: kernelSurfaces |
| no | no | no | yes |

- core declarations: Only core admits resource and kernel-surface declarations, with resource refusal taking precedence.

| tag position | tag character | capability tag character |
| --- | --- | --- |
| first | asciiLowercase | yes |
| first | asciiDigit | no |
| first | hyphen | no |
| first | other | no |
| subsequent | asciiLowercase | yes |
| subsequent | asciiDigit | yes |
| subsequent | hyphen | yes |
| subsequent | other | no |

- capability tag character: A tag starts with a lowercase ASCII letter and may continue with those letters, digits or hyphens.

| registered | mandatory | profile denial |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- profile denial: The caller may deny a registered command while mandatory reads and unknown keys are refused.

| ingress shape | ingress parser count |
| --- | --- |
| typed | 1 |
| opaqueCitedObject | 0 |

- ingress parser count: A typed schema has one matching protocol parser and an opaque citation has none.

| bundle schema | registers bundle sidecar |
| --- | --- |
| entity (Fact) | yes |
| entity (Abstraction) | yes |
| entity (Perspective) | yes |
| entity (Goal) | yes |
| factWithoutTable | no |
| typedCitation | no |
| opaqueCitation | no |

- registers bundle sidecar: The bundle macro generates sidecar registrations from the entity schema lists; a Fact listed without a table has none.

## Configuration

**Presence**: Whether a configuration layer supplies the slot being resolved.

- omitted
- supplied

**Layer**: Which layer provides a resolved configuration slot.

- builtIn
- application
- environment
- host

**Lookup profile**: The available configuration lookup profiles.

- serving
- storageOnly

**Setting group**: The groups of settings used by the facade's lookup.

- storage
- embeddingRuntime
- serving
- objectStore

**Lookup text**: The lexical outcomes of trimming a setting's lookup result.

- missing
- blank
- nonblank

**Environment name**: Configured names distinguished by the unknown-name diagnostic.

- declared
- unknownProductName
- unrelated

**Pair position**: The two positions of repeated entries in an injected environment.

- earlier
- later

**Setting source**: The registered sources that supply operator documentation and host help.

- facade
- core
- postgres
- objectStore
- host

**Default input**: The inputs compared against each declared default's effective reader.

- omitted
- statedDefault
- differentValue

**true words** = \["1", "true", "yes", "on"]: The case-insensitive boolean words that read as true after trimming.

**false words** = \["0", "false", "no", "off"]: The case-insensitive boolean words that read as false after trimming.

**documentation sources** = \[facade, core, postgres, objectStore, host]: The composition order for settings documentation and help.

| presence | presence | presence | layer precedence |
| --- | --- | --- | --- |
| omitted | omitted | omitted | builtIn |
| omitted | omitted | supplied | application |
| omitted | supplied | omitted | environment |
| omitted | supplied | supplied | environment |
| supplied | omitted | omitted | host |
| supplied | omitted | supplied | host |
| supplied | supplied | omitted | host |
| supplied | supplied | supplied | host |

- layer precedence: In host, environment, application order, the first supplied value wins, then built-in defaults.

| lookup profile | setting group | reads group |
| --- | --- | --- |
| serving | storage | yes |
| serving | embeddingRuntime | yes |
| serving | serving | yes |
| serving | objectStore | yes |
| storageOnly | storage | yes |
| storageOnly | embeddingRuntime | yes |
| storageOnly | serving | no |
| storageOnly | objectStore | no |

- reads group: Storage commands read only storage and its embedding runtime policy.

| lookup text | lookup presence |
| --- | --- |
| missing | omitted |
| blank | omitted |
| nonblank | supplied |

- lookup presence: A missing or blank setting is omitted.

| environment name | warn for name |
| --- | --- |
| declared | no |
| unknownProductName | yes |
| unrelated | no |

- warn for name: Warn for an unknown product name.

| presence | presence | last configured slot |
| --- | --- | --- |
| omitted | omitted | — |
| omitted | supplied | later |
| supplied | omitted | earlier |
| supplied | supplied | later |

- last configured slot: Given the earlier and later values in that order, tuple entries and repeated host configuration calls retain the last supplied slot value.

| default input | matches omission |
| --- | --- |
| omitted | yes |
| statedDefault | yes |
| differentValue | no |

- matches omission: The stated default must behave like omission, and the different value must reach the reader.

## Conversations

**Tool**: How a command of the conversations processor stands to an agent app whose session files it could read.

- notChosen: The person did not choose it, or this command was asked for others only.
- notStarted: Chosen, but the stream has recorded no start for it.
- ready: Chosen, and what it wrote since its start may be read.

**Moment**: When a turn was written, against the start asked for and any pauses in the settings: the day a person names, or the moment the stream started the turn's tool.

- since: Its own time says so, outside every pause. A turn without one is shown to be new only by its place in a file whose content before it is still what was read.
- earlier
- paused: Its own time falls inside a pause named in the settings.
- unknown: Its file gives no time, or one that was still to come when the file was looked at, and nothing shows that it was written since.

**Excluded**: What the `no` rules of the settings say of a turn. Where a rule by text and one by folder both leave it out, a message counts as `byText`, since it stays without the other too, and an answer as `byFolder`, since only that holds its question back.

- byNoRule
- byText: The first rule that matches it, those that leave out a folder set aside, is a `no` rule.
- byFolder: Of the rules that match it and name a folder, the first is a `no` rule, which matches any folder its session was in since its exchange opened, or started in.

**Unknown folders**: What becomes of a turn whose folder is unknown.

- send
- hold: What holds where the settings do not say and a rule names a folder.

**Verdict**: What holds a turn back, or that nothing does.

- leaves
- toolNotChosen
- toolNotStarted
- earlier
- paused
- excludedByText
- undated
- excludedByFolder
- folderUnknown

**Writer**: Who wrote the messages of an exchange.

- person: The person wrote at least one of them.
- program: The person wrote none, and the session file says that another program wrote in the person's place.
- other: The person wrote none: other agents, tools or the app wrote them.

**Ending**: How the agent's work on an exchange stands.

- atWork: The session file does not show that it ended.
- answered
- withoutAnswer: It was stopped or failed.

**Exchange**: What becomes of an exchange.

- leaves: Its person's messages and the answer leave, and nothing else in it.
- leavesWithoutAnswer: Its person's messages leave alone: there is no answer, or a `no` rule by speaker or text leaves the answer out, or it was written before the start or during a pause.
- toolNotChosen
- toolNotStarted
- earlier
- paused
- anotherProgramWrote
- personDidNotWrite
- stillAtWork
- excludedByText
- undated
- excludedByFolder
- folderUnknown

**File change**: How two files stand to each other by when they last changed.

- firstNewer: The first file changed more recently than the second.
- sameTime: Both files changed at the same time.
- secondNewer: The second file changed more recently than the first.

**Turn pair**: How two turns stand to each other in a send since a day: in one file, or in two files of the same or different tools.

- sameFileEarlierFirst: Both turns stand in one file, the first before the second.
- sameFileLaterFirst: Both turns stand in one file, the second before the first.
- sameTool: The turns stand in two files of the same tool.
- otherTool: The turns stand in two files of different tools.

**First turn**: Which of two turns goes first in a send since a day.

- first
- second
- byPath: Their files changed at the same time, so their paths break the tie.

**Send record**: Whether a turn has already been posted under the record of a send since a day.

- unposted
- posted

**Send run**: Whether a run continues the one send with its one record, or starts a second send with another record.

- sameRecord
- newRecord

**Send action**: Whether a run posts a turn or passes it as already sent.

- post
- pass

| tool | moment | excluded | folder known | unknown | takes undated | turn stays |
| --- | --- | --- | --- | --- | --- | --- |
| notChosen | since | byNoRule | yes | send | yes | toolNotChosen |
| notChosen | since | byNoRule | yes | send | no | toolNotChosen |
| notChosen | since | byNoRule | yes | hold | yes | toolNotChosen |
| notChosen | since | byNoRule | yes | hold | no | toolNotChosen |
| notChosen | since | byNoRule | no | send | yes | toolNotChosen |
| notChosen | since | byNoRule | no | send | no | toolNotChosen |
| notChosen | since | byNoRule | no | hold | yes | toolNotChosen |
| notChosen | since | byNoRule | no | hold | no | toolNotChosen |
| notChosen | since | byText | yes | send | yes | toolNotChosen |
| notChosen | since | byText | yes | send | no | toolNotChosen |
| notChosen | since | byText | yes | hold | yes | toolNotChosen |
| notChosen | since | byText | yes | hold | no | toolNotChosen |
| notChosen | since | byText | no | send | yes | toolNotChosen |
| notChosen | since | byText | no | send | no | toolNotChosen |
| notChosen | since | byText | no | hold | yes | toolNotChosen |
| notChosen | since | byText | no | hold | no | toolNotChosen |
| notChosen | since | byFolder | yes | send | yes | toolNotChosen |
| notChosen | since | byFolder | yes | send | no | toolNotChosen |
| notChosen | since | byFolder | yes | hold | yes | toolNotChosen |
| notChosen | since | byFolder | yes | hold | no | toolNotChosen |
| notChosen | since | byFolder | no | send | yes | toolNotChosen |
| notChosen | since | byFolder | no | send | no | toolNotChosen |
| notChosen | since | byFolder | no | hold | yes | toolNotChosen |
| notChosen | since | byFolder | no | hold | no | toolNotChosen |
| notChosen | earlier | byNoRule | yes | send | yes | toolNotChosen |
| notChosen | earlier | byNoRule | yes | send | no | toolNotChosen |
| notChosen | earlier | byNoRule | yes | hold | yes | toolNotChosen |
| notChosen | earlier | byNoRule | yes | hold | no | toolNotChosen |
| notChosen | earlier | byNoRule | no | send | yes | toolNotChosen |
| notChosen | earlier | byNoRule | no | send | no | toolNotChosen |
| notChosen | earlier | byNoRule | no | hold | yes | toolNotChosen |
| notChosen | earlier | byNoRule | no | hold | no | toolNotChosen |
| notChosen | earlier | byText | yes | send | yes | toolNotChosen |
| notChosen | earlier | byText | yes | send | no | toolNotChosen |
| notChosen | earlier | byText | yes | hold | yes | toolNotChosen |
| notChosen | earlier | byText | yes | hold | no | toolNotChosen |
| notChosen | earlier | byText | no | send | yes | toolNotChosen |
| notChosen | earlier | byText | no | send | no | toolNotChosen |
| notChosen | earlier | byText | no | hold | yes | toolNotChosen |
| notChosen | earlier | byText | no | hold | no | toolNotChosen |
| notChosen | earlier | byFolder | yes | send | yes | toolNotChosen |
| notChosen | earlier | byFolder | yes | send | no | toolNotChosen |
| notChosen | earlier | byFolder | yes | hold | yes | toolNotChosen |
| notChosen | earlier | byFolder | yes | hold | no | toolNotChosen |
| notChosen | earlier | byFolder | no | send | yes | toolNotChosen |
| notChosen | earlier | byFolder | no | send | no | toolNotChosen |
| notChosen | earlier | byFolder | no | hold | yes | toolNotChosen |
| notChosen | earlier | byFolder | no | hold | no | toolNotChosen |
| notChosen | paused | byNoRule | yes | send | yes | toolNotChosen |
| notChosen | paused | byNoRule | yes | send | no | toolNotChosen |
| notChosen | paused | byNoRule | yes | hold | yes | toolNotChosen |
| notChosen | paused | byNoRule | yes | hold | no | toolNotChosen |
| notChosen | paused | byNoRule | no | send | yes | toolNotChosen |
| notChosen | paused | byNoRule | no | send | no | toolNotChosen |
| notChosen | paused | byNoRule | no | hold | yes | toolNotChosen |
| notChosen | paused | byNoRule | no | hold | no | toolNotChosen |
| notChosen | paused | byText | yes | send | yes | toolNotChosen |
| notChosen | paused | byText | yes | send | no | toolNotChosen |
| notChosen | paused | byText | yes | hold | yes | toolNotChosen |
| notChosen | paused | byText | yes | hold | no | toolNotChosen |
| notChosen | paused | byText | no | send | yes | toolNotChosen |
| notChosen | paused | byText | no | send | no | toolNotChosen |
| notChosen | paused | byText | no | hold | yes | toolNotChosen |
| notChosen | paused | byText | no | hold | no | toolNotChosen |
| notChosen | paused | byFolder | yes | send | yes | toolNotChosen |
| notChosen | paused | byFolder | yes | send | no | toolNotChosen |
| notChosen | paused | byFolder | yes | hold | yes | toolNotChosen |
| notChosen | paused | byFolder | yes | hold | no | toolNotChosen |
| notChosen | paused | byFolder | no | send | yes | toolNotChosen |
| notChosen | paused | byFolder | no | send | no | toolNotChosen |
| notChosen | paused | byFolder | no | hold | yes | toolNotChosen |
| notChosen | paused | byFolder | no | hold | no | toolNotChosen |
| notChosen | unknown | byNoRule | yes | send | yes | toolNotChosen |
| notChosen | unknown | byNoRule | yes | send | no | toolNotChosen |
| notChosen | unknown | byNoRule | yes | hold | yes | toolNotChosen |
| notChosen | unknown | byNoRule | yes | hold | no | toolNotChosen |
| notChosen | unknown | byNoRule | no | send | yes | toolNotChosen |
| notChosen | unknown | byNoRule | no | send | no | toolNotChosen |
| notChosen | unknown | byNoRule | no | hold | yes | toolNotChosen |
| notChosen | unknown | byNoRule | no | hold | no | toolNotChosen |
| notChosen | unknown | byText | yes | send | yes | toolNotChosen |
| notChosen | unknown | byText | yes | send | no | toolNotChosen |
| notChosen | unknown | byText | yes | hold | yes | toolNotChosen |
| notChosen | unknown | byText | yes | hold | no | toolNotChosen |
| notChosen | unknown | byText | no | send | yes | toolNotChosen |
| notChosen | unknown | byText | no | send | no | toolNotChosen |
| notChosen | unknown | byText | no | hold | yes | toolNotChosen |
| notChosen | unknown | byText | no | hold | no | toolNotChosen |
| notChosen | unknown | byFolder | yes | send | yes | toolNotChosen |
| notChosen | unknown | byFolder | yes | send | no | toolNotChosen |
| notChosen | unknown | byFolder | yes | hold | yes | toolNotChosen |
| notChosen | unknown | byFolder | yes | hold | no | toolNotChosen |
| notChosen | unknown | byFolder | no | send | yes | toolNotChosen |
| notChosen | unknown | byFolder | no | send | no | toolNotChosen |
| notChosen | unknown | byFolder | no | hold | yes | toolNotChosen |
| notChosen | unknown | byFolder | no | hold | no | toolNotChosen |
| notStarted | since | byNoRule | yes | send | yes | toolNotStarted |
| notStarted | since | byNoRule | yes | send | no | toolNotStarted |
| notStarted | since | byNoRule | yes | hold | yes | toolNotStarted |
| notStarted | since | byNoRule | yes | hold | no | toolNotStarted |
| notStarted | since | byNoRule | no | send | yes | toolNotStarted |
| notStarted | since | byNoRule | no | send | no | toolNotStarted |
| notStarted | since | byNoRule | no | hold | yes | toolNotStarted |
| notStarted | since | byNoRule | no | hold | no | toolNotStarted |
| notStarted | since | byText | yes | send | yes | toolNotStarted |
| notStarted | since | byText | yes | send | no | toolNotStarted |
| notStarted | since | byText | yes | hold | yes | toolNotStarted |
| notStarted | since | byText | yes | hold | no | toolNotStarted |
| notStarted | since | byText | no | send | yes | toolNotStarted |
| notStarted | since | byText | no | send | no | toolNotStarted |
| notStarted | since | byText | no | hold | yes | toolNotStarted |
| notStarted | since | byText | no | hold | no | toolNotStarted |
| notStarted | since | byFolder | yes | send | yes | toolNotStarted |
| notStarted | since | byFolder | yes | send | no | toolNotStarted |
| notStarted | since | byFolder | yes | hold | yes | toolNotStarted |
| notStarted | since | byFolder | yes | hold | no | toolNotStarted |
| notStarted | since | byFolder | no | send | yes | toolNotStarted |
| notStarted | since | byFolder | no | send | no | toolNotStarted |
| notStarted | since | byFolder | no | hold | yes | toolNotStarted |
| notStarted | since | byFolder | no | hold | no | toolNotStarted |
| notStarted | earlier | byNoRule | yes | send | yes | toolNotStarted |
| notStarted | earlier | byNoRule | yes | send | no | toolNotStarted |
| notStarted | earlier | byNoRule | yes | hold | yes | toolNotStarted |
| notStarted | earlier | byNoRule | yes | hold | no | toolNotStarted |
| notStarted | earlier | byNoRule | no | send | yes | toolNotStarted |
| notStarted | earlier | byNoRule | no | send | no | toolNotStarted |
| notStarted | earlier | byNoRule | no | hold | yes | toolNotStarted |
| notStarted | earlier | byNoRule | no | hold | no | toolNotStarted |
| notStarted | earlier | byText | yes | send | yes | toolNotStarted |
| notStarted | earlier | byText | yes | send | no | toolNotStarted |
| notStarted | earlier | byText | yes | hold | yes | toolNotStarted |
| notStarted | earlier | byText | yes | hold | no | toolNotStarted |
| notStarted | earlier | byText | no | send | yes | toolNotStarted |
| notStarted | earlier | byText | no | send | no | toolNotStarted |
| notStarted | earlier | byText | no | hold | yes | toolNotStarted |
| notStarted | earlier | byText | no | hold | no | toolNotStarted |
| notStarted | earlier | byFolder | yes | send | yes | toolNotStarted |
| notStarted | earlier | byFolder | yes | send | no | toolNotStarted |
| notStarted | earlier | byFolder | yes | hold | yes | toolNotStarted |
| notStarted | earlier | byFolder | yes | hold | no | toolNotStarted |
| notStarted | earlier | byFolder | no | send | yes | toolNotStarted |
| notStarted | earlier | byFolder | no | send | no | toolNotStarted |
| notStarted | earlier | byFolder | no | hold | yes | toolNotStarted |
| notStarted | earlier | byFolder | no | hold | no | toolNotStarted |
| notStarted | paused | byNoRule | yes | send | yes | toolNotStarted |
| notStarted | paused | byNoRule | yes | send | no | toolNotStarted |
| notStarted | paused | byNoRule | yes | hold | yes | toolNotStarted |
| notStarted | paused | byNoRule | yes | hold | no | toolNotStarted |
| notStarted | paused | byNoRule | no | send | yes | toolNotStarted |
| notStarted | paused | byNoRule | no | send | no | toolNotStarted |
| notStarted | paused | byNoRule | no | hold | yes | toolNotStarted |
| notStarted | paused | byNoRule | no | hold | no | toolNotStarted |
| notStarted | paused | byText | yes | send | yes | toolNotStarted |
| notStarted | paused | byText | yes | send | no | toolNotStarted |
| notStarted | paused | byText | yes | hold | yes | toolNotStarted |
| notStarted | paused | byText | yes | hold | no | toolNotStarted |
| notStarted | paused | byText | no | send | yes | toolNotStarted |
| notStarted | paused | byText | no | send | no | toolNotStarted |
| notStarted | paused | byText | no | hold | yes | toolNotStarted |
| notStarted | paused | byText | no | hold | no | toolNotStarted |
| notStarted | paused | byFolder | yes | send | yes | toolNotStarted |
| notStarted | paused | byFolder | yes | send | no | toolNotStarted |
| notStarted | paused | byFolder | yes | hold | yes | toolNotStarted |
| notStarted | paused | byFolder | yes | hold | no | toolNotStarted |
| notStarted | paused | byFolder | no | send | yes | toolNotStarted |
| notStarted | paused | byFolder | no | send | no | toolNotStarted |
| notStarted | paused | byFolder | no | hold | yes | toolNotStarted |
| notStarted | paused | byFolder | no | hold | no | toolNotStarted |
| notStarted | unknown | byNoRule | yes | send | yes | toolNotStarted |
| notStarted | unknown | byNoRule | yes | send | no | toolNotStarted |
| notStarted | unknown | byNoRule | yes | hold | yes | toolNotStarted |
| notStarted | unknown | byNoRule | yes | hold | no | toolNotStarted |
| notStarted | unknown | byNoRule | no | send | yes | toolNotStarted |
| notStarted | unknown | byNoRule | no | send | no | toolNotStarted |
| notStarted | unknown | byNoRule | no | hold | yes | toolNotStarted |
| notStarted | unknown | byNoRule | no | hold | no | toolNotStarted |
| notStarted | unknown | byText | yes | send | yes | toolNotStarted |
| notStarted | unknown | byText | yes | send | no | toolNotStarted |
| notStarted | unknown | byText | yes | hold | yes | toolNotStarted |
| notStarted | unknown | byText | yes | hold | no | toolNotStarted |
| notStarted | unknown | byText | no | send | yes | toolNotStarted |
| notStarted | unknown | byText | no | send | no | toolNotStarted |
| notStarted | unknown | byText | no | hold | yes | toolNotStarted |
| notStarted | unknown | byText | no | hold | no | toolNotStarted |
| notStarted | unknown | byFolder | yes | send | yes | toolNotStarted |
| notStarted | unknown | byFolder | yes | send | no | toolNotStarted |
| notStarted | unknown | byFolder | yes | hold | yes | toolNotStarted |
| notStarted | unknown | byFolder | yes | hold | no | toolNotStarted |
| notStarted | unknown | byFolder | no | send | yes | toolNotStarted |
| notStarted | unknown | byFolder | no | send | no | toolNotStarted |
| notStarted | unknown | byFolder | no | hold | yes | toolNotStarted |
| notStarted | unknown | byFolder | no | hold | no | toolNotStarted |
| ready | since | byNoRule | yes | send | yes | leaves |
| ready | since | byNoRule | yes | send | no | leaves |
| ready | since | byNoRule | yes | hold | yes | leaves |
| ready | since | byNoRule | yes | hold | no | leaves |
| ready | since | byNoRule | no | send | yes | leaves |
| ready | since | byNoRule | no | send | no | leaves |
| ready | since | byNoRule | no | hold | yes | folderUnknown |
| ready | since | byNoRule | no | hold | no | folderUnknown |
| ready | since | byText | yes | send | yes | excludedByText |
| ready | since | byText | yes | send | no | excludedByText |
| ready | since | byText | yes | hold | yes | excludedByText |
| ready | since | byText | yes | hold | no | excludedByText |
| ready | since | byText | no | send | yes | excludedByText |
| ready | since | byText | no | send | no | excludedByText |
| ready | since | byText | no | hold | yes | excludedByText |
| ready | since | byText | no | hold | no | excludedByText |
| ready | since | byFolder | yes | send | yes | excludedByFolder |
| ready | since | byFolder | yes | send | no | excludedByFolder |
| ready | since | byFolder | yes | hold | yes | excludedByFolder |
| ready | since | byFolder | yes | hold | no | excludedByFolder |
| ready | since | byFolder | no | send | yes | excludedByFolder |
| ready | since | byFolder | no | send | no | excludedByFolder |
| ready | since | byFolder | no | hold | yes | excludedByFolder |
| ready | since | byFolder | no | hold | no | excludedByFolder |
| ready | earlier | byNoRule | yes | send | yes | earlier |
| ready | earlier | byNoRule | yes | send | no | earlier |
| ready | earlier | byNoRule | yes | hold | yes | earlier |
| ready | earlier | byNoRule | yes | hold | no | earlier |
| ready | earlier | byNoRule | no | send | yes | earlier |
| ready | earlier | byNoRule | no | send | no | earlier |
| ready | earlier | byNoRule | no | hold | yes | earlier |
| ready | earlier | byNoRule | no | hold | no | earlier |
| ready | earlier | byText | yes | send | yes | earlier |
| ready | earlier | byText | yes | send | no | earlier |
| ready | earlier | byText | yes | hold | yes | earlier |
| ready | earlier | byText | yes | hold | no | earlier |
| ready | earlier | byText | no | send | yes | earlier |
| ready | earlier | byText | no | send | no | earlier |
| ready | earlier | byText | no | hold | yes | earlier |
| ready | earlier | byText | no | hold | no | earlier |
| ready | earlier | byFolder | yes | send | yes | earlier |
| ready | earlier | byFolder | yes | send | no | earlier |
| ready | earlier | byFolder | yes | hold | yes | earlier |
| ready | earlier | byFolder | yes | hold | no | earlier |
| ready | earlier | byFolder | no | send | yes | earlier |
| ready | earlier | byFolder | no | send | no | earlier |
| ready | earlier | byFolder | no | hold | yes | earlier |
| ready | earlier | byFolder | no | hold | no | earlier |
| ready | paused | byNoRule | yes | send | yes | paused |
| ready | paused | byNoRule | yes | send | no | paused |
| ready | paused | byNoRule | yes | hold | yes | paused |
| ready | paused | byNoRule | yes | hold | no | paused |
| ready | paused | byNoRule | no | send | yes | paused |
| ready | paused | byNoRule | no | send | no | paused |
| ready | paused | byNoRule | no | hold | yes | paused |
| ready | paused | byNoRule | no | hold | no | paused |
| ready | paused | byText | yes | send | yes | paused |
| ready | paused | byText | yes | send | no | paused |
| ready | paused | byText | yes | hold | yes | paused |
| ready | paused | byText | yes | hold | no | paused |
| ready | paused | byText | no | send | yes | paused |
| ready | paused | byText | no | send | no | paused |
| ready | paused | byText | no | hold | yes | paused |
| ready | paused | byText | no | hold | no | paused |
| ready | paused | byFolder | yes | send | yes | paused |
| ready | paused | byFolder | yes | send | no | paused |
| ready | paused | byFolder | yes | hold | yes | paused |
| ready | paused | byFolder | yes | hold | no | paused |
| ready | paused | byFolder | no | send | yes | paused |
| ready | paused | byFolder | no | send | no | paused |
| ready | paused | byFolder | no | hold | yes | paused |
| ready | paused | byFolder | no | hold | no | paused |
| ready | unknown | byNoRule | yes | send | yes | leaves |
| ready | unknown | byNoRule | yes | send | no | undated |
| ready | unknown | byNoRule | yes | hold | yes | leaves |
| ready | unknown | byNoRule | yes | hold | no | undated |
| ready | unknown | byNoRule | no | send | yes | leaves |
| ready | unknown | byNoRule | no | send | no | undated |
| ready | unknown | byNoRule | no | hold | yes | folderUnknown |
| ready | unknown | byNoRule | no | hold | no | undated |
| ready | unknown | byText | yes | send | yes | excludedByText |
| ready | unknown | byText | yes | send | no | excludedByText |
| ready | unknown | byText | yes | hold | yes | excludedByText |
| ready | unknown | byText | yes | hold | no | excludedByText |
| ready | unknown | byText | no | send | yes | excludedByText |
| ready | unknown | byText | no | send | no | excludedByText |
| ready | unknown | byText | no | hold | yes | excludedByText |
| ready | unknown | byText | no | hold | no | excludedByText |
| ready | unknown | byFolder | yes | send | yes | excludedByFolder |
| ready | unknown | byFolder | yes | send | no | undated |
| ready | unknown | byFolder | yes | hold | yes | excludedByFolder |
| ready | unknown | byFolder | yes | hold | no | undated |
| ready | unknown | byFolder | no | send | yes | excludedByFolder |
| ready | unknown | byFolder | no | send | no | undated |
| ready | unknown | byFolder | no | hold | yes | excludedByFolder |
| ready | unknown | byFolder | no | hold | no | undated |

- turn stays: What holds a turn back, by itself. The first reason that holds is the one a person is told: the tool and the moment, which are known before its text is looked at, then what no choice of folders changes, and its folder last. `takesUndated` is the person's word that turns without a time go too.

| one | other | held together | answer together |
| --- | --- | --- | --- |
| leaves | leaves | leaves | leaves |
| leaves | toolNotChosen | toolNotChosen | toolNotChosen |
| leaves | toolNotStarted | toolNotStarted | toolNotStarted |
| leaves | earlier | earlier | earlier |
| leaves | paused | paused | paused |
| leaves | excludedByText | excludedByText | excludedByText |
| leaves | undated | undated | undated |
| leaves | excludedByFolder | excludedByFolder | excludedByFolder |
| leaves | folderUnknown | folderUnknown | folderUnknown |
| toolNotChosen | leaves | toolNotChosen | toolNotChosen |
| toolNotChosen | toolNotChosen | toolNotChosen | toolNotChosen |
| toolNotChosen | toolNotStarted | toolNotChosen | toolNotChosen |
| toolNotChosen | earlier | toolNotChosen | toolNotChosen |
| toolNotChosen | paused | toolNotChosen | toolNotChosen |
| toolNotChosen | excludedByText | toolNotChosen | toolNotChosen |
| toolNotChosen | undated | toolNotChosen | toolNotChosen |
| toolNotChosen | excludedByFolder | toolNotChosen | toolNotChosen |
| toolNotChosen | folderUnknown | toolNotChosen | toolNotChosen |
| toolNotStarted | leaves | toolNotStarted | toolNotStarted |
| toolNotStarted | toolNotChosen | toolNotChosen | toolNotChosen |
| toolNotStarted | toolNotStarted | toolNotStarted | toolNotStarted |
| toolNotStarted | earlier | toolNotStarted | toolNotStarted |
| toolNotStarted | paused | toolNotStarted | toolNotStarted |
| toolNotStarted | excludedByText | toolNotStarted | toolNotStarted |
| toolNotStarted | undated | toolNotStarted | toolNotStarted |
| toolNotStarted | excludedByFolder | toolNotStarted | toolNotStarted |
| toolNotStarted | folderUnknown | toolNotStarted | toolNotStarted |
| earlier | leaves | earlier | earlier |
| earlier | toolNotChosen | toolNotChosen | toolNotChosen |
| earlier | toolNotStarted | toolNotStarted | toolNotStarted |
| earlier | earlier | earlier | earlier |
| earlier | paused | earlier | earlier |
| earlier | excludedByText | earlier | earlier |
| earlier | undated | earlier | undated |
| earlier | excludedByFolder | earlier | excludedByFolder |
| earlier | folderUnknown | earlier | folderUnknown |
| paused | leaves | paused | paused |
| paused | toolNotChosen | toolNotChosen | toolNotChosen |
| paused | toolNotStarted | toolNotStarted | toolNotStarted |
| paused | earlier | earlier | earlier |
| paused | paused | paused | paused |
| paused | excludedByText | paused | paused |
| paused | undated | paused | undated |
| paused | excludedByFolder | paused | excludedByFolder |
| paused | folderUnknown | paused | folderUnknown |
| excludedByText | leaves | excludedByText | excludedByText |
| excludedByText | toolNotChosen | toolNotChosen | toolNotChosen |
| excludedByText | toolNotStarted | toolNotStarted | toolNotStarted |
| excludedByText | earlier | earlier | earlier |
| excludedByText | paused | paused | paused |
| excludedByText | excludedByText | excludedByText | excludedByText |
| excludedByText | undated | excludedByText | undated |
| excludedByText | excludedByFolder | excludedByText | excludedByFolder |
| excludedByText | folderUnknown | excludedByText | folderUnknown |
| undated | leaves | undated | undated |
| undated | toolNotChosen | toolNotChosen | toolNotChosen |
| undated | toolNotStarted | toolNotStarted | toolNotStarted |
| undated | earlier | earlier | undated |
| undated | paused | paused | undated |
| undated | excludedByText | excludedByText | undated |
| undated | undated | undated | undated |
| undated | excludedByFolder | undated | undated |
| undated | folderUnknown | undated | undated |
| excludedByFolder | leaves | excludedByFolder | excludedByFolder |
| excludedByFolder | toolNotChosen | toolNotChosen | toolNotChosen |
| excludedByFolder | toolNotStarted | toolNotStarted | toolNotStarted |
| excludedByFolder | earlier | earlier | excludedByFolder |
| excludedByFolder | paused | paused | excludedByFolder |
| excludedByFolder | excludedByText | excludedByText | excludedByFolder |
| excludedByFolder | undated | undated | undated |
| excludedByFolder | excludedByFolder | excludedByFolder | excludedByFolder |
| excludedByFolder | folderUnknown | excludedByFolder | excludedByFolder |
| folderUnknown | leaves | folderUnknown | folderUnknown |
| folderUnknown | toolNotChosen | toolNotChosen | toolNotChosen |
| folderUnknown | toolNotStarted | toolNotStarted | toolNotStarted |
| folderUnknown | earlier | earlier | folderUnknown |
| folderUnknown | paused | paused | folderUnknown |
| folderUnknown | excludedByText | excludedByText | folderUnknown |
| folderUnknown | undated | undated | undated |
| folderUnknown | excludedByFolder | excludedByFolder | excludedByFolder |
| folderUnknown | folderUnknown | folderUnknown | folderUnknown |

- held together: What holds two turns of one exchange back together: the first of their reasons, in the order `Proxiima.Conversations.turnStays` tells them.
- answer together: What holds two parts of one answer back together, where an app writes it as several lines. An answer is one thing: what holds one part back holds the other too. The reasons that hold back the answer alone come last, since the others hold its question back as well.

| verdict | otherwise | held back |
| --- | --- | --- |
| leaves | leaves | leaves |
| leaves | leavesWithoutAnswer | leavesWithoutAnswer |
| leaves | toolNotChosen | toolNotChosen |
| leaves | toolNotStarted | toolNotStarted |
| leaves | earlier | earlier |
| leaves | paused | paused |
| leaves | anotherProgramWrote | anotherProgramWrote |
| leaves | personDidNotWrite | personDidNotWrite |
| leaves | stillAtWork | stillAtWork |
| leaves | excludedByText | excludedByText |
| leaves | undated | undated |
| leaves | excludedByFolder | excludedByFolder |
| leaves | folderUnknown | folderUnknown |
| toolNotChosen | leaves | toolNotChosen |
| toolNotChosen | leavesWithoutAnswer | toolNotChosen |
| toolNotChosen | toolNotChosen | toolNotChosen |
| toolNotChosen | toolNotStarted | toolNotChosen |
| toolNotChosen | earlier | toolNotChosen |
| toolNotChosen | paused | toolNotChosen |
| toolNotChosen | anotherProgramWrote | toolNotChosen |
| toolNotChosen | personDidNotWrite | toolNotChosen |
| toolNotChosen | stillAtWork | toolNotChosen |
| toolNotChosen | excludedByText | toolNotChosen |
| toolNotChosen | undated | toolNotChosen |
| toolNotChosen | excludedByFolder | toolNotChosen |
| toolNotChosen | folderUnknown | toolNotChosen |
| toolNotStarted | leaves | toolNotStarted |
| toolNotStarted | leavesWithoutAnswer | toolNotStarted |
| toolNotStarted | toolNotChosen | toolNotStarted |
| toolNotStarted | toolNotStarted | toolNotStarted |
| toolNotStarted | earlier | toolNotStarted |
| toolNotStarted | paused | toolNotStarted |
| toolNotStarted | anotherProgramWrote | toolNotStarted |
| toolNotStarted | personDidNotWrite | toolNotStarted |
| toolNotStarted | stillAtWork | toolNotStarted |
| toolNotStarted | excludedByText | toolNotStarted |
| toolNotStarted | undated | toolNotStarted |
| toolNotStarted | excludedByFolder | toolNotStarted |
| toolNotStarted | folderUnknown | toolNotStarted |
| earlier | leaves | earlier |
| earlier | leavesWithoutAnswer | earlier |
| earlier | toolNotChosen | earlier |
| earlier | toolNotStarted | earlier |
| earlier | earlier | earlier |
| earlier | paused | earlier |
| earlier | anotherProgramWrote | earlier |
| earlier | personDidNotWrite | earlier |
| earlier | stillAtWork | earlier |
| earlier | excludedByText | earlier |
| earlier | undated | earlier |
| earlier | excludedByFolder | earlier |
| earlier | folderUnknown | earlier |
| paused | leaves | paused |
| paused | leavesWithoutAnswer | paused |
| paused | toolNotChosen | paused |
| paused | toolNotStarted | paused |
| paused | earlier | paused |
| paused | paused | paused |
| paused | anotherProgramWrote | paused |
| paused | personDidNotWrite | paused |
| paused | stillAtWork | paused |
| paused | excludedByText | paused |
| paused | undated | paused |
| paused | excludedByFolder | paused |
| paused | folderUnknown | paused |
| excludedByText | leaves | excludedByText |
| excludedByText | leavesWithoutAnswer | excludedByText |
| excludedByText | toolNotChosen | excludedByText |
| excludedByText | toolNotStarted | excludedByText |
| excludedByText | earlier | excludedByText |
| excludedByText | paused | excludedByText |
| excludedByText | anotherProgramWrote | excludedByText |
| excludedByText | personDidNotWrite | excludedByText |
| excludedByText | stillAtWork | excludedByText |
| excludedByText | excludedByText | excludedByText |
| excludedByText | undated | excludedByText |
| excludedByText | excludedByFolder | excludedByText |
| excludedByText | folderUnknown | excludedByText |
| undated | leaves | undated |
| undated | leavesWithoutAnswer | undated |
| undated | toolNotChosen | undated |
| undated | toolNotStarted | undated |
| undated | earlier | undated |
| undated | paused | undated |
| undated | anotherProgramWrote | undated |
| undated | personDidNotWrite | undated |
| undated | stillAtWork | undated |
| undated | excludedByText | undated |
| undated | undated | undated |
| undated | excludedByFolder | undated |
| undated | folderUnknown | undated |
| excludedByFolder | leaves | excludedByFolder |
| excludedByFolder | leavesWithoutAnswer | excludedByFolder |
| excludedByFolder | toolNotChosen | excludedByFolder |
| excludedByFolder | toolNotStarted | excludedByFolder |
| excludedByFolder | earlier | excludedByFolder |
| excludedByFolder | paused | excludedByFolder |
| excludedByFolder | anotherProgramWrote | excludedByFolder |
| excludedByFolder | personDidNotWrite | excludedByFolder |
| excludedByFolder | stillAtWork | excludedByFolder |
| excludedByFolder | excludedByText | excludedByFolder |
| excludedByFolder | undated | excludedByFolder |
| excludedByFolder | excludedByFolder | excludedByFolder |
| excludedByFolder | folderUnknown | excludedByFolder |
| folderUnknown | leaves | folderUnknown |
| folderUnknown | leavesWithoutAnswer | folderUnknown |
| folderUnknown | toolNotChosen | folderUnknown |
| folderUnknown | toolNotStarted | folderUnknown |
| folderUnknown | earlier | folderUnknown |
| folderUnknown | paused | folderUnknown |
| folderUnknown | anotherProgramWrote | folderUnknown |
| folderUnknown | personDidNotWrite | folderUnknown |
| folderUnknown | stillAtWork | folderUnknown |
| folderUnknown | excludedByText | folderUnknown |
| folderUnknown | undated | folderUnknown |
| folderUnknown | excludedByFolder | folderUnknown |
| folderUnknown | folderUnknown | folderUnknown |

- held back: What a verdict on its turns makes of an exchange that would otherwise become `otherwise`.

| writer | ending | messages | answer | exchange stays |
| --- | --- | --- | --- | --- |
| person | atWork | leaves | leaves | stillAtWork |
| person | atWork | leaves | toolNotChosen | stillAtWork |
| person | atWork | leaves | toolNotStarted | stillAtWork |
| person | atWork | leaves | earlier | stillAtWork |
| person | atWork | leaves | paused | stillAtWork |
| person | atWork | leaves | excludedByText | stillAtWork |
| person | atWork | leaves | undated | stillAtWork |
| person | atWork | leaves | excludedByFolder | stillAtWork |
| person | atWork | leaves | folderUnknown | stillAtWork |
| person | atWork | toolNotChosen | leaves | toolNotChosen |
| person | atWork | toolNotChosen | toolNotChosen | toolNotChosen |
| person | atWork | toolNotChosen | toolNotStarted | toolNotChosen |
| person | atWork | toolNotChosen | earlier | toolNotChosen |
| person | atWork | toolNotChosen | paused | toolNotChosen |
| person | atWork | toolNotChosen | excludedByText | toolNotChosen |
| person | atWork | toolNotChosen | undated | toolNotChosen |
| person | atWork | toolNotChosen | excludedByFolder | toolNotChosen |
| person | atWork | toolNotChosen | folderUnknown | toolNotChosen |
| person | atWork | toolNotStarted | leaves | toolNotStarted |
| person | atWork | toolNotStarted | toolNotChosen | toolNotStarted |
| person | atWork | toolNotStarted | toolNotStarted | toolNotStarted |
| person | atWork | toolNotStarted | earlier | toolNotStarted |
| person | atWork | toolNotStarted | paused | toolNotStarted |
| person | atWork | toolNotStarted | excludedByText | toolNotStarted |
| person | atWork | toolNotStarted | undated | toolNotStarted |
| person | atWork | toolNotStarted | excludedByFolder | toolNotStarted |
| person | atWork | toolNotStarted | folderUnknown | toolNotStarted |
| person | atWork | earlier | leaves | earlier |
| person | atWork | earlier | toolNotChosen | earlier |
| person | atWork | earlier | toolNotStarted | earlier |
| person | atWork | earlier | earlier | earlier |
| person | atWork | earlier | paused | earlier |
| person | atWork | earlier | excludedByText | earlier |
| person | atWork | earlier | undated | earlier |
| person | atWork | earlier | excludedByFolder | earlier |
| person | atWork | earlier | folderUnknown | earlier |
| person | atWork | paused | leaves | paused |
| person | atWork | paused | toolNotChosen | paused |
| person | atWork | paused | toolNotStarted | paused |
| person | atWork | paused | earlier | paused |
| person | atWork | paused | paused | paused |
| person | atWork | paused | excludedByText | paused |
| person | atWork | paused | undated | paused |
| person | atWork | paused | excludedByFolder | paused |
| person | atWork | paused | folderUnknown | paused |
| person | atWork | excludedByText | leaves | stillAtWork |
| person | atWork | excludedByText | toolNotChosen | stillAtWork |
| person | atWork | excludedByText | toolNotStarted | stillAtWork |
| person | atWork | excludedByText | earlier | stillAtWork |
| person | atWork | excludedByText | paused | stillAtWork |
| person | atWork | excludedByText | excludedByText | stillAtWork |
| person | atWork | excludedByText | undated | stillAtWork |
| person | atWork | excludedByText | excludedByFolder | stillAtWork |
| person | atWork | excludedByText | folderUnknown | stillAtWork |
| person | atWork | undated | leaves | stillAtWork |
| person | atWork | undated | toolNotChosen | stillAtWork |
| person | atWork | undated | toolNotStarted | stillAtWork |
| person | atWork | undated | earlier | stillAtWork |
| person | atWork | undated | paused | stillAtWork |
| person | atWork | undated | excludedByText | stillAtWork |
| person | atWork | undated | undated | stillAtWork |
| person | atWork | undated | excludedByFolder | stillAtWork |
| person | atWork | undated | folderUnknown | stillAtWork |
| person | atWork | excludedByFolder | leaves | stillAtWork |
| person | atWork | excludedByFolder | toolNotChosen | stillAtWork |
| person | atWork | excludedByFolder | toolNotStarted | stillAtWork |
| person | atWork | excludedByFolder | earlier | stillAtWork |
| person | atWork | excludedByFolder | paused | stillAtWork |
| person | atWork | excludedByFolder | excludedByText | stillAtWork |
| person | atWork | excludedByFolder | undated | stillAtWork |
| person | atWork | excludedByFolder | excludedByFolder | stillAtWork |
| person | atWork | excludedByFolder | folderUnknown | stillAtWork |
| person | atWork | folderUnknown | leaves | stillAtWork |
| person | atWork | folderUnknown | toolNotChosen | stillAtWork |
| person | atWork | folderUnknown | toolNotStarted | stillAtWork |
| person | atWork | folderUnknown | earlier | stillAtWork |
| person | atWork | folderUnknown | paused | stillAtWork |
| person | atWork | folderUnknown | excludedByText | stillAtWork |
| person | atWork | folderUnknown | undated | stillAtWork |
| person | atWork | folderUnknown | excludedByFolder | stillAtWork |
| person | atWork | folderUnknown | folderUnknown | stillAtWork |
| person | answered | leaves | leaves | leaves |
| person | answered | leaves | toolNotChosen | toolNotChosen |
| person | answered | leaves | toolNotStarted | toolNotStarted |
| person | answered | leaves | earlier | leavesWithoutAnswer |
| person | answered | leaves | paused | leavesWithoutAnswer |
| person | answered | leaves | excludedByText | leavesWithoutAnswer |
| person | answered | leaves | undated | undated |
| person | answered | leaves | excludedByFolder | excludedByFolder |
| person | answered | leaves | folderUnknown | folderUnknown |
| person | answered | toolNotChosen | leaves | toolNotChosen |
| person | answered | toolNotChosen | toolNotChosen | toolNotChosen |
| person | answered | toolNotChosen | toolNotStarted | toolNotChosen |
| person | answered | toolNotChosen | earlier | toolNotChosen |
| person | answered | toolNotChosen | paused | toolNotChosen |
| person | answered | toolNotChosen | excludedByText | toolNotChosen |
| person | answered | toolNotChosen | undated | toolNotChosen |
| person | answered | toolNotChosen | excludedByFolder | toolNotChosen |
| person | answered | toolNotChosen | folderUnknown | toolNotChosen |
| person | answered | toolNotStarted | leaves | toolNotStarted |
| person | answered | toolNotStarted | toolNotChosen | toolNotStarted |
| person | answered | toolNotStarted | toolNotStarted | toolNotStarted |
| person | answered | toolNotStarted | earlier | toolNotStarted |
| person | answered | toolNotStarted | paused | toolNotStarted |
| person | answered | toolNotStarted | excludedByText | toolNotStarted |
| person | answered | toolNotStarted | undated | toolNotStarted |
| person | answered | toolNotStarted | excludedByFolder | toolNotStarted |
| person | answered | toolNotStarted | folderUnknown | toolNotStarted |
| person | answered | earlier | leaves | earlier |
| person | answered | earlier | toolNotChosen | earlier |
| person | answered | earlier | toolNotStarted | earlier |
| person | answered | earlier | earlier | earlier |
| person | answered | earlier | paused | earlier |
| person | answered | earlier | excludedByText | earlier |
| person | answered | earlier | undated | earlier |
| person | answered | earlier | excludedByFolder | earlier |
| person | answered | earlier | folderUnknown | earlier |
| person | answered | paused | leaves | paused |
| person | answered | paused | toolNotChosen | paused |
| person | answered | paused | toolNotStarted | paused |
| person | answered | paused | earlier | paused |
| person | answered | paused | paused | paused |
| person | answered | paused | excludedByText | paused |
| person | answered | paused | undated | paused |
| person | answered | paused | excludedByFolder | paused |
| person | answered | paused | folderUnknown | paused |
| person | answered | excludedByText | leaves | excludedByText |
| person | answered | excludedByText | toolNotChosen | toolNotChosen |
| person | answered | excludedByText | toolNotStarted | toolNotStarted |
| person | answered | excludedByText | earlier | excludedByText |
| person | answered | excludedByText | paused | excludedByText |
| person | answered | excludedByText | excludedByText | excludedByText |
| person | answered | excludedByText | undated | excludedByText |
| person | answered | excludedByText | excludedByFolder | excludedByText |
| person | answered | excludedByText | folderUnknown | excludedByText |
| person | answered | undated | leaves | undated |
| person | answered | undated | toolNotChosen | toolNotChosen |
| person | answered | undated | toolNotStarted | toolNotStarted |
| person | answered | undated | earlier | undated |
| person | answered | undated | paused | undated |
| person | answered | undated | excludedByText | undated |
| person | answered | undated | undated | undated |
| person | answered | undated | excludedByFolder | undated |
| person | answered | undated | folderUnknown | undated |
| person | answered | excludedByFolder | leaves | excludedByFolder |
| person | answered | excludedByFolder | toolNotChosen | toolNotChosen |
| person | answered | excludedByFolder | toolNotStarted | toolNotStarted |
| person | answered | excludedByFolder | earlier | excludedByFolder |
| person | answered | excludedByFolder | paused | excludedByFolder |
| person | answered | excludedByFolder | excludedByText | excludedByFolder |
| person | answered | excludedByFolder | undated | undated |
| person | answered | excludedByFolder | excludedByFolder | excludedByFolder |
| person | answered | excludedByFolder | folderUnknown | excludedByFolder |
| person | answered | folderUnknown | leaves | folderUnknown |
| person | answered | folderUnknown | toolNotChosen | toolNotChosen |
| person | answered | folderUnknown | toolNotStarted | toolNotStarted |
| person | answered | folderUnknown | earlier | folderUnknown |
| person | answered | folderUnknown | paused | folderUnknown |
| person | answered | folderUnknown | excludedByText | folderUnknown |
| person | answered | folderUnknown | undated | undated |
| person | answered | folderUnknown | excludedByFolder | excludedByFolder |
| person | answered | folderUnknown | folderUnknown | folderUnknown |
| person | withoutAnswer | leaves | leaves | leavesWithoutAnswer |
| person | withoutAnswer | leaves | toolNotChosen | leavesWithoutAnswer |
| person | withoutAnswer | leaves | toolNotStarted | leavesWithoutAnswer |
| person | withoutAnswer | leaves | earlier | leavesWithoutAnswer |
| person | withoutAnswer | leaves | paused | leavesWithoutAnswer |
| person | withoutAnswer | leaves | excludedByText | leavesWithoutAnswer |
| person | withoutAnswer | leaves | undated | leavesWithoutAnswer |
| person | withoutAnswer | leaves | excludedByFolder | leavesWithoutAnswer |
| person | withoutAnswer | leaves | folderUnknown | leavesWithoutAnswer |
| person | withoutAnswer | toolNotChosen | leaves | toolNotChosen |
| person | withoutAnswer | toolNotChosen | toolNotChosen | toolNotChosen |
| person | withoutAnswer | toolNotChosen | toolNotStarted | toolNotChosen |
| person | withoutAnswer | toolNotChosen | earlier | toolNotChosen |
| person | withoutAnswer | toolNotChosen | paused | toolNotChosen |
| person | withoutAnswer | toolNotChosen | excludedByText | toolNotChosen |
| person | withoutAnswer | toolNotChosen | undated | toolNotChosen |
| person | withoutAnswer | toolNotChosen | excludedByFolder | toolNotChosen |
| person | withoutAnswer | toolNotChosen | folderUnknown | toolNotChosen |
| person | withoutAnswer | toolNotStarted | leaves | toolNotStarted |
| person | withoutAnswer | toolNotStarted | toolNotChosen | toolNotStarted |
| person | withoutAnswer | toolNotStarted | toolNotStarted | toolNotStarted |
| person | withoutAnswer | toolNotStarted | earlier | toolNotStarted |
| person | withoutAnswer | toolNotStarted | paused | toolNotStarted |
| person | withoutAnswer | toolNotStarted | excludedByText | toolNotStarted |
| person | withoutAnswer | toolNotStarted | undated | toolNotStarted |
| person | withoutAnswer | toolNotStarted | excludedByFolder | toolNotStarted |
| person | withoutAnswer | toolNotStarted | folderUnknown | toolNotStarted |
| person | withoutAnswer | earlier | leaves | earlier |
| person | withoutAnswer | earlier | toolNotChosen | earlier |
| person | withoutAnswer | earlier | toolNotStarted | earlier |
| person | withoutAnswer | earlier | earlier | earlier |
| person | withoutAnswer | earlier | paused | earlier |
| person | withoutAnswer | earlier | excludedByText | earlier |
| person | withoutAnswer | earlier | undated | earlier |
| person | withoutAnswer | earlier | excludedByFolder | earlier |
| person | withoutAnswer | earlier | folderUnknown | earlier |
| person | withoutAnswer | paused | leaves | paused |
| person | withoutAnswer | paused | toolNotChosen | paused |
| person | withoutAnswer | paused | toolNotStarted | paused |
| person | withoutAnswer | paused | earlier | paused |
| person | withoutAnswer | paused | paused | paused |
| person | withoutAnswer | paused | excludedByText | paused |
| person | withoutAnswer | paused | undated | paused |
| person | withoutAnswer | paused | excludedByFolder | paused |
| person | withoutAnswer | paused | folderUnknown | paused |
| person | withoutAnswer | excludedByText | leaves | excludedByText |
| person | withoutAnswer | excludedByText | toolNotChosen | excludedByText |
| person | withoutAnswer | excludedByText | toolNotStarted | excludedByText |
| person | withoutAnswer | excludedByText | earlier | excludedByText |
| person | withoutAnswer | excludedByText | paused | excludedByText |
| person | withoutAnswer | excludedByText | excludedByText | excludedByText |
| person | withoutAnswer | excludedByText | undated | excludedByText |
| person | withoutAnswer | excludedByText | excludedByFolder | excludedByText |
| person | withoutAnswer | excludedByText | folderUnknown | excludedByText |
| person | withoutAnswer | undated | leaves | undated |
| person | withoutAnswer | undated | toolNotChosen | undated |
| person | withoutAnswer | undated | toolNotStarted | undated |
| person | withoutAnswer | undated | earlier | undated |
| person | withoutAnswer | undated | paused | undated |
| person | withoutAnswer | undated | excludedByText | undated |
| person | withoutAnswer | undated | undated | undated |
| person | withoutAnswer | undated | excludedByFolder | undated |
| person | withoutAnswer | undated | folderUnknown | undated |
| person | withoutAnswer | excludedByFolder | leaves | excludedByFolder |
| person | withoutAnswer | excludedByFolder | toolNotChosen | excludedByFolder |
| person | withoutAnswer | excludedByFolder | toolNotStarted | excludedByFolder |
| person | withoutAnswer | excludedByFolder | earlier | excludedByFolder |
| person | withoutAnswer | excludedByFolder | paused | excludedByFolder |
| person | withoutAnswer | excludedByFolder | excludedByText | excludedByFolder |
| person | withoutAnswer | excludedByFolder | undated | excludedByFolder |
| person | withoutAnswer | excludedByFolder | excludedByFolder | excludedByFolder |
| person | withoutAnswer | excludedByFolder | folderUnknown | excludedByFolder |
| person | withoutAnswer | folderUnknown | leaves | folderUnknown |
| person | withoutAnswer | folderUnknown | toolNotChosen | folderUnknown |
| person | withoutAnswer | folderUnknown | toolNotStarted | folderUnknown |
| person | withoutAnswer | folderUnknown | earlier | folderUnknown |
| person | withoutAnswer | folderUnknown | paused | folderUnknown |
| person | withoutAnswer | folderUnknown | excludedByText | folderUnknown |
| person | withoutAnswer | folderUnknown | undated | folderUnknown |
| person | withoutAnswer | folderUnknown | excludedByFolder | folderUnknown |
| person | withoutAnswer | folderUnknown | folderUnknown | folderUnknown |
| program | atWork | leaves | leaves | anotherProgramWrote |
| program | atWork | leaves | toolNotChosen | anotherProgramWrote |
| program | atWork | leaves | toolNotStarted | anotherProgramWrote |
| program | atWork | leaves | earlier | anotherProgramWrote |
| program | atWork | leaves | paused | anotherProgramWrote |
| program | atWork | leaves | excludedByText | anotherProgramWrote |
| program | atWork | leaves | undated | anotherProgramWrote |
| program | atWork | leaves | excludedByFolder | anotherProgramWrote |
| program | atWork | leaves | folderUnknown | anotherProgramWrote |
| program | atWork | toolNotChosen | leaves | toolNotChosen |
| program | atWork | toolNotChosen | toolNotChosen | toolNotChosen |
| program | atWork | toolNotChosen | toolNotStarted | toolNotChosen |
| program | atWork | toolNotChosen | earlier | toolNotChosen |
| program | atWork | toolNotChosen | paused | toolNotChosen |
| program | atWork | toolNotChosen | excludedByText | toolNotChosen |
| program | atWork | toolNotChosen | undated | toolNotChosen |
| program | atWork | toolNotChosen | excludedByFolder | toolNotChosen |
| program | atWork | toolNotChosen | folderUnknown | toolNotChosen |
| program | atWork | toolNotStarted | leaves | toolNotStarted |
| program | atWork | toolNotStarted | toolNotChosen | toolNotStarted |
| program | atWork | toolNotStarted | toolNotStarted | toolNotStarted |
| program | atWork | toolNotStarted | earlier | toolNotStarted |
| program | atWork | toolNotStarted | paused | toolNotStarted |
| program | atWork | toolNotStarted | excludedByText | toolNotStarted |
| program | atWork | toolNotStarted | undated | toolNotStarted |
| program | atWork | toolNotStarted | excludedByFolder | toolNotStarted |
| program | atWork | toolNotStarted | folderUnknown | toolNotStarted |
| program | atWork | earlier | leaves | earlier |
| program | atWork | earlier | toolNotChosen | earlier |
| program | atWork | earlier | toolNotStarted | earlier |
| program | atWork | earlier | earlier | earlier |
| program | atWork | earlier | paused | earlier |
| program | atWork | earlier | excludedByText | earlier |
| program | atWork | earlier | undated | earlier |
| program | atWork | earlier | excludedByFolder | earlier |
| program | atWork | earlier | folderUnknown | earlier |
| program | atWork | paused | leaves | paused |
| program | atWork | paused | toolNotChosen | paused |
| program | atWork | paused | toolNotStarted | paused |
| program | atWork | paused | earlier | paused |
| program | atWork | paused | paused | paused |
| program | atWork | paused | excludedByText | paused |
| program | atWork | paused | undated | paused |
| program | atWork | paused | excludedByFolder | paused |
| program | atWork | paused | folderUnknown | paused |
| program | atWork | excludedByText | leaves | anotherProgramWrote |
| program | atWork | excludedByText | toolNotChosen | anotherProgramWrote |
| program | atWork | excludedByText | toolNotStarted | anotherProgramWrote |
| program | atWork | excludedByText | earlier | anotherProgramWrote |
| program | atWork | excludedByText | paused | anotherProgramWrote |
| program | atWork | excludedByText | excludedByText | anotherProgramWrote |
| program | atWork | excludedByText | undated | anotherProgramWrote |
| program | atWork | excludedByText | excludedByFolder | anotherProgramWrote |
| program | atWork | excludedByText | folderUnknown | anotherProgramWrote |
| program | atWork | undated | leaves | anotherProgramWrote |
| program | atWork | undated | toolNotChosen | anotherProgramWrote |
| program | atWork | undated | toolNotStarted | anotherProgramWrote |
| program | atWork | undated | earlier | anotherProgramWrote |
| program | atWork | undated | paused | anotherProgramWrote |
| program | atWork | undated | excludedByText | anotherProgramWrote |
| program | atWork | undated | undated | anotherProgramWrote |
| program | atWork | undated | excludedByFolder | anotherProgramWrote |
| program | atWork | undated | folderUnknown | anotherProgramWrote |
| program | atWork | excludedByFolder | leaves | anotherProgramWrote |
| program | atWork | excludedByFolder | toolNotChosen | anotherProgramWrote |
| program | atWork | excludedByFolder | toolNotStarted | anotherProgramWrote |
| program | atWork | excludedByFolder | earlier | anotherProgramWrote |
| program | atWork | excludedByFolder | paused | anotherProgramWrote |
| program | atWork | excludedByFolder | excludedByText | anotherProgramWrote |
| program | atWork | excludedByFolder | undated | anotherProgramWrote |
| program | atWork | excludedByFolder | excludedByFolder | anotherProgramWrote |
| program | atWork | excludedByFolder | folderUnknown | anotherProgramWrote |
| program | atWork | folderUnknown | leaves | anotherProgramWrote |
| program | atWork | folderUnknown | toolNotChosen | anotherProgramWrote |
| program | atWork | folderUnknown | toolNotStarted | anotherProgramWrote |
| program | atWork | folderUnknown | earlier | anotherProgramWrote |
| program | atWork | folderUnknown | paused | anotherProgramWrote |
| program | atWork | folderUnknown | excludedByText | anotherProgramWrote |
| program | atWork | folderUnknown | undated | anotherProgramWrote |
| program | atWork | folderUnknown | excludedByFolder | anotherProgramWrote |
| program | atWork | folderUnknown | folderUnknown | anotherProgramWrote |
| program | answered | leaves | leaves | anotherProgramWrote |
| program | answered | leaves | toolNotChosen | anotherProgramWrote |
| program | answered | leaves | toolNotStarted | anotherProgramWrote |
| program | answered | leaves | earlier | anotherProgramWrote |
| program | answered | leaves | paused | anotherProgramWrote |
| program | answered | leaves | excludedByText | anotherProgramWrote |
| program | answered | leaves | undated | anotherProgramWrote |
| program | answered | leaves | excludedByFolder | anotherProgramWrote |
| program | answered | leaves | folderUnknown | anotherProgramWrote |
| program | answered | toolNotChosen | leaves | toolNotChosen |
| program | answered | toolNotChosen | toolNotChosen | toolNotChosen |
| program | answered | toolNotChosen | toolNotStarted | toolNotChosen |
| program | answered | toolNotChosen | earlier | toolNotChosen |
| program | answered | toolNotChosen | paused | toolNotChosen |
| program | answered | toolNotChosen | excludedByText | toolNotChosen |
| program | answered | toolNotChosen | undated | toolNotChosen |
| program | answered | toolNotChosen | excludedByFolder | toolNotChosen |
| program | answered | toolNotChosen | folderUnknown | toolNotChosen |
| program | answered | toolNotStarted | leaves | toolNotStarted |
| program | answered | toolNotStarted | toolNotChosen | toolNotStarted |
| program | answered | toolNotStarted | toolNotStarted | toolNotStarted |
| program | answered | toolNotStarted | earlier | toolNotStarted |
| program | answered | toolNotStarted | paused | toolNotStarted |
| program | answered | toolNotStarted | excludedByText | toolNotStarted |
| program | answered | toolNotStarted | undated | toolNotStarted |
| program | answered | toolNotStarted | excludedByFolder | toolNotStarted |
| program | answered | toolNotStarted | folderUnknown | toolNotStarted |
| program | answered | earlier | leaves | earlier |
| program | answered | earlier | toolNotChosen | earlier |
| program | answered | earlier | toolNotStarted | earlier |
| program | answered | earlier | earlier | earlier |
| program | answered | earlier | paused | earlier |
| program | answered | earlier | excludedByText | earlier |
| program | answered | earlier | undated | earlier |
| program | answered | earlier | excludedByFolder | earlier |
| program | answered | earlier | folderUnknown | earlier |
| program | answered | paused | leaves | paused |
| program | answered | paused | toolNotChosen | paused |
| program | answered | paused | toolNotStarted | paused |
| program | answered | paused | earlier | paused |
| program | answered | paused | paused | paused |
| program | answered | paused | excludedByText | paused |
| program | answered | paused | undated | paused |
| program | answered | paused | excludedByFolder | paused |
| program | answered | paused | folderUnknown | paused |
| program | answered | excludedByText | leaves | anotherProgramWrote |
| program | answered | excludedByText | toolNotChosen | anotherProgramWrote |
| program | answered | excludedByText | toolNotStarted | anotherProgramWrote |
| program | answered | excludedByText | earlier | anotherProgramWrote |
| program | answered | excludedByText | paused | anotherProgramWrote |
| program | answered | excludedByText | excludedByText | anotherProgramWrote |
| program | answered | excludedByText | undated | anotherProgramWrote |
| program | answered | excludedByText | excludedByFolder | anotherProgramWrote |
| program | answered | excludedByText | folderUnknown | anotherProgramWrote |
| program | answered | undated | leaves | anotherProgramWrote |
| program | answered | undated | toolNotChosen | anotherProgramWrote |
| program | answered | undated | toolNotStarted | anotherProgramWrote |
| program | answered | undated | earlier | anotherProgramWrote |
| program | answered | undated | paused | anotherProgramWrote |
| program | answered | undated | excludedByText | anotherProgramWrote |
| program | answered | undated | undated | anotherProgramWrote |
| program | answered | undated | excludedByFolder | anotherProgramWrote |
| program | answered | undated | folderUnknown | anotherProgramWrote |
| program | answered | excludedByFolder | leaves | anotherProgramWrote |
| program | answered | excludedByFolder | toolNotChosen | anotherProgramWrote |
| program | answered | excludedByFolder | toolNotStarted | anotherProgramWrote |
| program | answered | excludedByFolder | earlier | anotherProgramWrote |
| program | answered | excludedByFolder | paused | anotherProgramWrote |
| program | answered | excludedByFolder | excludedByText | anotherProgramWrote |
| program | answered | excludedByFolder | undated | anotherProgramWrote |
| program | answered | excludedByFolder | excludedByFolder | anotherProgramWrote |
| program | answered | excludedByFolder | folderUnknown | anotherProgramWrote |
| program | answered | folderUnknown | leaves | anotherProgramWrote |
| program | answered | folderUnknown | toolNotChosen | anotherProgramWrote |
| program | answered | folderUnknown | toolNotStarted | anotherProgramWrote |
| program | answered | folderUnknown | earlier | anotherProgramWrote |
| program | answered | folderUnknown | paused | anotherProgramWrote |
| program | answered | folderUnknown | excludedByText | anotherProgramWrote |
| program | answered | folderUnknown | undated | anotherProgramWrote |
| program | answered | folderUnknown | excludedByFolder | anotherProgramWrote |
| program | answered | folderUnknown | folderUnknown | anotherProgramWrote |
| program | withoutAnswer | leaves | leaves | anotherProgramWrote |
| program | withoutAnswer | leaves | toolNotChosen | anotherProgramWrote |
| program | withoutAnswer | leaves | toolNotStarted | anotherProgramWrote |
| program | withoutAnswer | leaves | earlier | anotherProgramWrote |
| program | withoutAnswer | leaves | paused | anotherProgramWrote |
| program | withoutAnswer | leaves | excludedByText | anotherProgramWrote |
| program | withoutAnswer | leaves | undated | anotherProgramWrote |
| program | withoutAnswer | leaves | excludedByFolder | anotherProgramWrote |
| program | withoutAnswer | leaves | folderUnknown | anotherProgramWrote |
| program | withoutAnswer | toolNotChosen | leaves | toolNotChosen |
| program | withoutAnswer | toolNotChosen | toolNotChosen | toolNotChosen |
| program | withoutAnswer | toolNotChosen | toolNotStarted | toolNotChosen |
| program | withoutAnswer | toolNotChosen | earlier | toolNotChosen |
| program | withoutAnswer | toolNotChosen | paused | toolNotChosen |
| program | withoutAnswer | toolNotChosen | excludedByText | toolNotChosen |
| program | withoutAnswer | toolNotChosen | undated | toolNotChosen |
| program | withoutAnswer | toolNotChosen | excludedByFolder | toolNotChosen |
| program | withoutAnswer | toolNotChosen | folderUnknown | toolNotChosen |
| program | withoutAnswer | toolNotStarted | leaves | toolNotStarted |
| program | withoutAnswer | toolNotStarted | toolNotChosen | toolNotStarted |
| program | withoutAnswer | toolNotStarted | toolNotStarted | toolNotStarted |
| program | withoutAnswer | toolNotStarted | earlier | toolNotStarted |
| program | withoutAnswer | toolNotStarted | paused | toolNotStarted |
| program | withoutAnswer | toolNotStarted | excludedByText | toolNotStarted |
| program | withoutAnswer | toolNotStarted | undated | toolNotStarted |
| program | withoutAnswer | toolNotStarted | excludedByFolder | toolNotStarted |
| program | withoutAnswer | toolNotStarted | folderUnknown | toolNotStarted |
| program | withoutAnswer | earlier | leaves | earlier |
| program | withoutAnswer | earlier | toolNotChosen | earlier |
| program | withoutAnswer | earlier | toolNotStarted | earlier |
| program | withoutAnswer | earlier | earlier | earlier |
| program | withoutAnswer | earlier | paused | earlier |
| program | withoutAnswer | earlier | excludedByText | earlier |
| program | withoutAnswer | earlier | undated | earlier |
| program | withoutAnswer | earlier | excludedByFolder | earlier |
| program | withoutAnswer | earlier | folderUnknown | earlier |
| program | withoutAnswer | paused | leaves | paused |
| program | withoutAnswer | paused | toolNotChosen | paused |
| program | withoutAnswer | paused | toolNotStarted | paused |
| program | withoutAnswer | paused | earlier | paused |
| program | withoutAnswer | paused | paused | paused |
| program | withoutAnswer | paused | excludedByText | paused |
| program | withoutAnswer | paused | undated | paused |
| program | withoutAnswer | paused | excludedByFolder | paused |
| program | withoutAnswer | paused | folderUnknown | paused |
| program | withoutAnswer | excludedByText | leaves | anotherProgramWrote |
| program | withoutAnswer | excludedByText | toolNotChosen | anotherProgramWrote |
| program | withoutAnswer | excludedByText | toolNotStarted | anotherProgramWrote |
| program | withoutAnswer | excludedByText | earlier | anotherProgramWrote |
| program | withoutAnswer | excludedByText | paused | anotherProgramWrote |
| program | withoutAnswer | excludedByText | excludedByText | anotherProgramWrote |
| program | withoutAnswer | excludedByText | undated | anotherProgramWrote |
| program | withoutAnswer | excludedByText | excludedByFolder | anotherProgramWrote |
| program | withoutAnswer | excludedByText | folderUnknown | anotherProgramWrote |
| program | withoutAnswer | undated | leaves | anotherProgramWrote |
| program | withoutAnswer | undated | toolNotChosen | anotherProgramWrote |
| program | withoutAnswer | undated | toolNotStarted | anotherProgramWrote |
| program | withoutAnswer | undated | earlier | anotherProgramWrote |
| program | withoutAnswer | undated | paused | anotherProgramWrote |
| program | withoutAnswer | undated | excludedByText | anotherProgramWrote |
| program | withoutAnswer | undated | undated | anotherProgramWrote |
| program | withoutAnswer | undated | excludedByFolder | anotherProgramWrote |
| program | withoutAnswer | undated | folderUnknown | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | leaves | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | toolNotChosen | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | toolNotStarted | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | earlier | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | paused | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | excludedByText | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | undated | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | excludedByFolder | anotherProgramWrote |
| program | withoutAnswer | excludedByFolder | folderUnknown | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | leaves | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | toolNotChosen | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | toolNotStarted | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | earlier | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | paused | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | excludedByText | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | undated | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | excludedByFolder | anotherProgramWrote |
| program | withoutAnswer | folderUnknown | folderUnknown | anotherProgramWrote |
| other | atWork | leaves | leaves | personDidNotWrite |
| other | atWork | leaves | toolNotChosen | personDidNotWrite |
| other | atWork | leaves | toolNotStarted | personDidNotWrite |
| other | atWork | leaves | earlier | personDidNotWrite |
| other | atWork | leaves | paused | personDidNotWrite |
| other | atWork | leaves | excludedByText | personDidNotWrite |
| other | atWork | leaves | undated | personDidNotWrite |
| other | atWork | leaves | excludedByFolder | personDidNotWrite |
| other | atWork | leaves | folderUnknown | personDidNotWrite |
| other | atWork | toolNotChosen | leaves | toolNotChosen |
| other | atWork | toolNotChosen | toolNotChosen | toolNotChosen |
| other | atWork | toolNotChosen | toolNotStarted | toolNotChosen |
| other | atWork | toolNotChosen | earlier | toolNotChosen |
| other | atWork | toolNotChosen | paused | toolNotChosen |
| other | atWork | toolNotChosen | excludedByText | toolNotChosen |
| other | atWork | toolNotChosen | undated | toolNotChosen |
| other | atWork | toolNotChosen | excludedByFolder | toolNotChosen |
| other | atWork | toolNotChosen | folderUnknown | toolNotChosen |
| other | atWork | toolNotStarted | leaves | toolNotStarted |
| other | atWork | toolNotStarted | toolNotChosen | toolNotStarted |
| other | atWork | toolNotStarted | toolNotStarted | toolNotStarted |
| other | atWork | toolNotStarted | earlier | toolNotStarted |
| other | atWork | toolNotStarted | paused | toolNotStarted |
| other | atWork | toolNotStarted | excludedByText | toolNotStarted |
| other | atWork | toolNotStarted | undated | toolNotStarted |
| other | atWork | toolNotStarted | excludedByFolder | toolNotStarted |
| other | atWork | toolNotStarted | folderUnknown | toolNotStarted |
| other | atWork | earlier | leaves | earlier |
| other | atWork | earlier | toolNotChosen | earlier |
| other | atWork | earlier | toolNotStarted | earlier |
| other | atWork | earlier | earlier | earlier |
| other | atWork | earlier | paused | earlier |
| other | atWork | earlier | excludedByText | earlier |
| other | atWork | earlier | undated | earlier |
| other | atWork | earlier | excludedByFolder | earlier |
| other | atWork | earlier | folderUnknown | earlier |
| other | atWork | paused | leaves | paused |
| other | atWork | paused | toolNotChosen | paused |
| other | atWork | paused | toolNotStarted | paused |
| other | atWork | paused | earlier | paused |
| other | atWork | paused | paused | paused |
| other | atWork | paused | excludedByText | paused |
| other | atWork | paused | undated | paused |
| other | atWork | paused | excludedByFolder | paused |
| other | atWork | paused | folderUnknown | paused |
| other | atWork | excludedByText | leaves | personDidNotWrite |
| other | atWork | excludedByText | toolNotChosen | personDidNotWrite |
| other | atWork | excludedByText | toolNotStarted | personDidNotWrite |
| other | atWork | excludedByText | earlier | personDidNotWrite |
| other | atWork | excludedByText | paused | personDidNotWrite |
| other | atWork | excludedByText | excludedByText | personDidNotWrite |
| other | atWork | excludedByText | undated | personDidNotWrite |
| other | atWork | excludedByText | excludedByFolder | personDidNotWrite |
| other | atWork | excludedByText | folderUnknown | personDidNotWrite |
| other | atWork | undated | leaves | personDidNotWrite |
| other | atWork | undated | toolNotChosen | personDidNotWrite |
| other | atWork | undated | toolNotStarted | personDidNotWrite |
| other | atWork | undated | earlier | personDidNotWrite |
| other | atWork | undated | paused | personDidNotWrite |
| other | atWork | undated | excludedByText | personDidNotWrite |
| other | atWork | undated | undated | personDidNotWrite |
| other | atWork | undated | excludedByFolder | personDidNotWrite |
| other | atWork | undated | folderUnknown | personDidNotWrite |
| other | atWork | excludedByFolder | leaves | personDidNotWrite |
| other | atWork | excludedByFolder | toolNotChosen | personDidNotWrite |
| other | atWork | excludedByFolder | toolNotStarted | personDidNotWrite |
| other | atWork | excludedByFolder | earlier | personDidNotWrite |
| other | atWork | excludedByFolder | paused | personDidNotWrite |
| other | atWork | excludedByFolder | excludedByText | personDidNotWrite |
| other | atWork | excludedByFolder | undated | personDidNotWrite |
| other | atWork | excludedByFolder | excludedByFolder | personDidNotWrite |
| other | atWork | excludedByFolder | folderUnknown | personDidNotWrite |
| other | atWork | folderUnknown | leaves | personDidNotWrite |
| other | atWork | folderUnknown | toolNotChosen | personDidNotWrite |
| other | atWork | folderUnknown | toolNotStarted | personDidNotWrite |
| other | atWork | folderUnknown | earlier | personDidNotWrite |
| other | atWork | folderUnknown | paused | personDidNotWrite |
| other | atWork | folderUnknown | excludedByText | personDidNotWrite |
| other | atWork | folderUnknown | undated | personDidNotWrite |
| other | atWork | folderUnknown | excludedByFolder | personDidNotWrite |
| other | atWork | folderUnknown | folderUnknown | personDidNotWrite |
| other | answered | leaves | leaves | personDidNotWrite |
| other | answered | leaves | toolNotChosen | personDidNotWrite |
| other | answered | leaves | toolNotStarted | personDidNotWrite |
| other | answered | leaves | earlier | personDidNotWrite |
| other | answered | leaves | paused | personDidNotWrite |
| other | answered | leaves | excludedByText | personDidNotWrite |
| other | answered | leaves | undated | personDidNotWrite |
| other | answered | leaves | excludedByFolder | personDidNotWrite |
| other | answered | leaves | folderUnknown | personDidNotWrite |
| other | answered | toolNotChosen | leaves | toolNotChosen |
| other | answered | toolNotChosen | toolNotChosen | toolNotChosen |
| other | answered | toolNotChosen | toolNotStarted | toolNotChosen |
| other | answered | toolNotChosen | earlier | toolNotChosen |
| other | answered | toolNotChosen | paused | toolNotChosen |
| other | answered | toolNotChosen | excludedByText | toolNotChosen |
| other | answered | toolNotChosen | undated | toolNotChosen |
| other | answered | toolNotChosen | excludedByFolder | toolNotChosen |
| other | answered | toolNotChosen | folderUnknown | toolNotChosen |
| other | answered | toolNotStarted | leaves | toolNotStarted |
| other | answered | toolNotStarted | toolNotChosen | toolNotStarted |
| other | answered | toolNotStarted | toolNotStarted | toolNotStarted |
| other | answered | toolNotStarted | earlier | toolNotStarted |
| other | answered | toolNotStarted | paused | toolNotStarted |
| other | answered | toolNotStarted | excludedByText | toolNotStarted |
| other | answered | toolNotStarted | undated | toolNotStarted |
| other | answered | toolNotStarted | excludedByFolder | toolNotStarted |
| other | answered | toolNotStarted | folderUnknown | toolNotStarted |
| other | answered | earlier | leaves | earlier |
| other | answered | earlier | toolNotChosen | earlier |
| other | answered | earlier | toolNotStarted | earlier |
| other | answered | earlier | earlier | earlier |
| other | answered | earlier | paused | earlier |
| other | answered | earlier | excludedByText | earlier |
| other | answered | earlier | undated | earlier |
| other | answered | earlier | excludedByFolder | earlier |
| other | answered | earlier | folderUnknown | earlier |
| other | answered | paused | leaves | paused |
| other | answered | paused | toolNotChosen | paused |
| other | answered | paused | toolNotStarted | paused |
| other | answered | paused | earlier | paused |
| other | answered | paused | paused | paused |
| other | answered | paused | excludedByText | paused |
| other | answered | paused | undated | paused |
| other | answered | paused | excludedByFolder | paused |
| other | answered | paused | folderUnknown | paused |
| other | answered | excludedByText | leaves | personDidNotWrite |
| other | answered | excludedByText | toolNotChosen | personDidNotWrite |
| other | answered | excludedByText | toolNotStarted | personDidNotWrite |
| other | answered | excludedByText | earlier | personDidNotWrite |
| other | answered | excludedByText | paused | personDidNotWrite |
| other | answered | excludedByText | excludedByText | personDidNotWrite |
| other | answered | excludedByText | undated | personDidNotWrite |
| other | answered | excludedByText | excludedByFolder | personDidNotWrite |
| other | answered | excludedByText | folderUnknown | personDidNotWrite |
| other | answered | undated | leaves | personDidNotWrite |
| other | answered | undated | toolNotChosen | personDidNotWrite |
| other | answered | undated | toolNotStarted | personDidNotWrite |
| other | answered | undated | earlier | personDidNotWrite |
| other | answered | undated | paused | personDidNotWrite |
| other | answered | undated | excludedByText | personDidNotWrite |
| other | answered | undated | undated | personDidNotWrite |
| other | answered | undated | excludedByFolder | personDidNotWrite |
| other | answered | undated | folderUnknown | personDidNotWrite |
| other | answered | excludedByFolder | leaves | personDidNotWrite |
| other | answered | excludedByFolder | toolNotChosen | personDidNotWrite |
| other | answered | excludedByFolder | toolNotStarted | personDidNotWrite |
| other | answered | excludedByFolder | earlier | personDidNotWrite |
| other | answered | excludedByFolder | paused | personDidNotWrite |
| other | answered | excludedByFolder | excludedByText | personDidNotWrite |
| other | answered | excludedByFolder | undated | personDidNotWrite |
| other | answered | excludedByFolder | excludedByFolder | personDidNotWrite |
| other | answered | excludedByFolder | folderUnknown | personDidNotWrite |
| other | answered | folderUnknown | leaves | personDidNotWrite |
| other | answered | folderUnknown | toolNotChosen | personDidNotWrite |
| other | answered | folderUnknown | toolNotStarted | personDidNotWrite |
| other | answered | folderUnknown | earlier | personDidNotWrite |
| other | answered | folderUnknown | paused | personDidNotWrite |
| other | answered | folderUnknown | excludedByText | personDidNotWrite |
| other | answered | folderUnknown | undated | personDidNotWrite |
| other | answered | folderUnknown | excludedByFolder | personDidNotWrite |
| other | answered | folderUnknown | folderUnknown | personDidNotWrite |
| other | withoutAnswer | leaves | leaves | personDidNotWrite |
| other | withoutAnswer | leaves | toolNotChosen | personDidNotWrite |
| other | withoutAnswer | leaves | toolNotStarted | personDidNotWrite |
| other | withoutAnswer | leaves | earlier | personDidNotWrite |
| other | withoutAnswer | leaves | paused | personDidNotWrite |
| other | withoutAnswer | leaves | excludedByText | personDidNotWrite |
| other | withoutAnswer | leaves | undated | personDidNotWrite |
| other | withoutAnswer | leaves | excludedByFolder | personDidNotWrite |
| other | withoutAnswer | leaves | folderUnknown | personDidNotWrite |
| other | withoutAnswer | toolNotChosen | leaves | toolNotChosen |
| other | withoutAnswer | toolNotChosen | toolNotChosen | toolNotChosen |
| other | withoutAnswer | toolNotChosen | toolNotStarted | toolNotChosen |
| other | withoutAnswer | toolNotChosen | earlier | toolNotChosen |
| other | withoutAnswer | toolNotChosen | paused | toolNotChosen |
| other | withoutAnswer | toolNotChosen | excludedByText | toolNotChosen |
| other | withoutAnswer | toolNotChosen | undated | toolNotChosen |
| other | withoutAnswer | toolNotChosen | excludedByFolder | toolNotChosen |
| other | withoutAnswer | toolNotChosen | folderUnknown | toolNotChosen |
| other | withoutAnswer | toolNotStarted | leaves | toolNotStarted |
| other | withoutAnswer | toolNotStarted | toolNotChosen | toolNotStarted |
| other | withoutAnswer | toolNotStarted | toolNotStarted | toolNotStarted |
| other | withoutAnswer | toolNotStarted | earlier | toolNotStarted |
| other | withoutAnswer | toolNotStarted | paused | toolNotStarted |
| other | withoutAnswer | toolNotStarted | excludedByText | toolNotStarted |
| other | withoutAnswer | toolNotStarted | undated | toolNotStarted |
| other | withoutAnswer | toolNotStarted | excludedByFolder | toolNotStarted |
| other | withoutAnswer | toolNotStarted | folderUnknown | toolNotStarted |
| other | withoutAnswer | earlier | leaves | earlier |
| other | withoutAnswer | earlier | toolNotChosen | earlier |
| other | withoutAnswer | earlier | toolNotStarted | earlier |
| other | withoutAnswer | earlier | earlier | earlier |
| other | withoutAnswer | earlier | paused | earlier |
| other | withoutAnswer | earlier | excludedByText | earlier |
| other | withoutAnswer | earlier | undated | earlier |
| other | withoutAnswer | earlier | excludedByFolder | earlier |
| other | withoutAnswer | earlier | folderUnknown | earlier |
| other | withoutAnswer | paused | leaves | paused |
| other | withoutAnswer | paused | toolNotChosen | paused |
| other | withoutAnswer | paused | toolNotStarted | paused |
| other | withoutAnswer | paused | earlier | paused |
| other | withoutAnswer | paused | paused | paused |
| other | withoutAnswer | paused | excludedByText | paused |
| other | withoutAnswer | paused | undated | paused |
| other | withoutAnswer | paused | excludedByFolder | paused |
| other | withoutAnswer | paused | folderUnknown | paused |
| other | withoutAnswer | excludedByText | leaves | personDidNotWrite |
| other | withoutAnswer | excludedByText | toolNotChosen | personDidNotWrite |
| other | withoutAnswer | excludedByText | toolNotStarted | personDidNotWrite |
| other | withoutAnswer | excludedByText | earlier | personDidNotWrite |
| other | withoutAnswer | excludedByText | paused | personDidNotWrite |
| other | withoutAnswer | excludedByText | excludedByText | personDidNotWrite |
| other | withoutAnswer | excludedByText | undated | personDidNotWrite |
| other | withoutAnswer | excludedByText | excludedByFolder | personDidNotWrite |
| other | withoutAnswer | excludedByText | folderUnknown | personDidNotWrite |
| other | withoutAnswer | undated | leaves | personDidNotWrite |
| other | withoutAnswer | undated | toolNotChosen | personDidNotWrite |
| other | withoutAnswer | undated | toolNotStarted | personDidNotWrite |
| other | withoutAnswer | undated | earlier | personDidNotWrite |
| other | withoutAnswer | undated | paused | personDidNotWrite |
| other | withoutAnswer | undated | excludedByText | personDidNotWrite |
| other | withoutAnswer | undated | undated | personDidNotWrite |
| other | withoutAnswer | undated | excludedByFolder | personDidNotWrite |
| other | withoutAnswer | undated | folderUnknown | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | leaves | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | toolNotChosen | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | toolNotStarted | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | earlier | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | paused | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | excludedByText | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | undated | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | excludedByFolder | personDidNotWrite |
| other | withoutAnswer | excludedByFolder | folderUnknown | personDidNotWrite |
| other | withoutAnswer | folderUnknown | leaves | personDidNotWrite |
| other | withoutAnswer | folderUnknown | toolNotChosen | personDidNotWrite |
| other | withoutAnswer | folderUnknown | toolNotStarted | personDidNotWrite |
| other | withoutAnswer | folderUnknown | earlier | personDidNotWrite |
| other | withoutAnswer | folderUnknown | paused | personDidNotWrite |
| other | withoutAnswer | folderUnknown | excludedByText | personDidNotWrite |
| other | withoutAnswer | folderUnknown | undated | personDidNotWrite |
| other | withoutAnswer | folderUnknown | excludedByFolder | personDidNotWrite |
| other | withoutAnswer | folderUnknown | folderUnknown | personDidNotWrite |

- exchange stays: An exchange is what a person wrote to an agent and the answer they got. It opens with the first message after the exchange before it, whoever wrote that message, and closes when the agent's work on it ends, with an answer or without one. It is sent only when its person wrote in it and nothing they chose holds it back. Then their messages and the answer go, and nothing else in it: what other agents, tools or the app wrote stays, and so does what the agent said before the switch was on or during a pause. An answer is never sent without its question. `messages` is what holds its messages back together, of which only the person's are asked when they were written, or, where the person wrote none, the one it opened with; `answer` is what holds the answer back, and counts only where there is one; written before the start or during a pause, it stays alone.

| turn pair | send order |
| --- | --- |
| sameFileEarlierFirst | first |
| sameFileLaterFirst | second |
| sameTool (firstNewer) | first |
| sameTool (sameTime) | byPath |
| sameTool (secondNewer) | second |
| otherTool (firstNewer) | first |
| otherTool (sameTime) | byPath |
| otherTool (secondNewer) | second |

- send order: Order of a send since a day: inside one file the earlier turn goes first, and between two files the file that changed last goes first, across all tools.

| send record | send run | send once |
| --- | --- | --- |
| unposted | sameRecord | post |
| unposted | newRecord | post |
| posted | sameRecord | pass |
| posted | newRecord | post |

- send once: One send since a day keeps one record over all chosen days: an unposted turn is posted once and then passed, whereas a second send with another record posts an already posted turn again.

✓ **only what was chosen leaves**: Nothing holds a turn back only when its tool is chosen and started, no rule excludes it, its folder is known or such turns may go, and it was written since the start or the person takes turns without a time.

`∀ (tool : Proxiima.Conversations.Tool) (moment : Proxiima.Conversations.Moment) (excluded : Proxiima.Conversations.Excluded) (folderKnown takesUndated : Bool) (unknown : Proxiima.Conversations.UnknownFolders), Proxiima.Conversations.turnStays tool moment excluded folderKnown unknown takesUndated = Proxiima.Conversations.Verdict.leaves ↔ tool = Proxiima.Conversations.Tool.ready ∧ excluded = Proxiima.Conversations.Excluded.byNoRule ∧ (folderKnown = true ∨ unknown = Proxiima.Conversations.UnknownFolders.send) ∧ (moment = Proxiima.Conversations.Moment.since ∨ moment = Proxiima.Conversations.Moment.unknown ∧ takesUndated = true)`

✓ **an answer leaves only with its question**: An answer leaves only with its question: the person wrote in its exchange, and nothing holds their messages back.

`∀ (writer : Proxiima.Conversations.Writer) (ending : Proxiima.Conversations.Ending) (messages answer : Proxiima.Conversations.Verdict), Proxiima.Conversations.exchangeStays writer ending messages answer = Proxiima.Conversations.Exchange.leaves ↔ writer = Proxiima.Conversations.Writer.person ∧ ending = Proxiima.Conversations.Ending.answered ∧ messages = Proxiima.Conversations.Verdict.leaves ∧ answer = Proxiima.Conversations.Verdict.leaves`

✓ **without the person nothing leaves**: An exchange in which the person did not write sends nothing.

`∀ (writer : Proxiima.Conversations.Writer) (ending : Proxiima.Conversations.Ending) (messages answer : Proxiima.Conversations.Verdict), Proxiima.Conversations.exchangeStays writer ending messages answer = Proxiima.Conversations.Exchange.leaves ∨ Proxiima.Conversations.exchangeStays writer ending messages answer = Proxiima.Conversations.Exchange.leavesWithoutAnswer → writer = Proxiima.Conversations.Writer.person`

✓ **one message held back keeps the exchange**: One message held back keeps the exchange, whatever holds for the others: `one` and `other` are any two parts of its messages.

`∀ (writer : Proxiima.Conversations.Writer) (ending : Proxiima.Conversations.Ending) (one other answer : Proxiima.Conversations.Verdict), Proxiima.Conversations.exchangeStays writer ending (Proxiima.Conversations.heldTogether one other) answer = Proxiima.Conversations.Exchange.leaves ∨ Proxiima.Conversations.exchangeStays writer ending (Proxiima.Conversations.heldTogether one other) answer = Proxiima.Conversations.Exchange.leavesWithoutAnswer → one = Proxiima.Conversations.Verdict.leaves ∧ other = Proxiima.Conversations.Verdict.leaves`

✓ **one part held back keeps the answer**: One part held back keeps the whole answer: `one` and `other` are any two parts of it.

`∀ (writer : Proxiima.Conversations.Writer) (ending : Proxiima.Conversations.Ending) (messages one other : Proxiima.Conversations.Verdict), Proxiima.Conversations.exchangeStays writer ending messages (Proxiima.Conversations.answerTogether one other) = Proxiima.Conversations.Exchange.leaves → one = Proxiima.Conversations.Verdict.leaves ∧ other = Proxiima.Conversations.Verdict.leaves`

✓ **an exchange waits for its end**: Nothing of an exchange leaves while the agent is at work on it.

`∀ (writer : Proxiima.Conversations.Writer) (messages answer : Proxiima.Conversations.Verdict), Proxiima.Conversations.exchangeStays writer Proxiima.Conversations.Ending.atWork messages answer ≠ Proxiima.Conversations.Exchange.leaves ∧ Proxiima.Conversations.exchangeStays writer Proxiima.Conversations.Ending.atWork messages answer ≠ Proxiima.Conversations.Exchange.leavesWithoutAnswer`

✓ **a paused question keeps its answer**: A question written during a pause never leaves, and neither does its answer.

`∀ (writer : Proxiima.Conversations.Writer) (ending : Proxiima.Conversations.Ending) (answer : Proxiima.Conversations.Verdict), Proxiima.Conversations.exchangeStays writer ending Proxiima.Conversations.Verdict.paused answer ≠ Proxiima.Conversations.Exchange.leaves ∧ Proxiima.Conversations.exchangeStays writer ending Proxiima.Conversations.Verdict.paused answer ≠ Proxiima.Conversations.Exchange.leavesWithoutAnswer`

✓ **a paused answer stays while its question leaves**: An answer written during a pause stays on the machine, while a question written before the pause leaves alone.

`Proxiima.Conversations.exchangeStays Proxiima.Conversations.Writer.person Proxiima.Conversations.Ending.answered Proxiima.Conversations.Verdict.leaves Proxiima.Conversations.Verdict.paused = Proxiima.Conversations.Exchange.leavesWithoutAnswer`

✓ **each turn is posted once and the newest file goes first**: Each turn is posted once in the one send and the newest file goes first, across tools, while turns inside one file keep their order.

`Proxiima.Conversations.sendOnce Proxiima.Conversations.SendRecord.unposted Proxiima.Conversations.SendRun.sameRecord = Proxiima.Conversations.SendAction.post ∧ Proxiima.Conversations.sendOnce Proxiima.Conversations.SendRecord.posted Proxiima.Conversations.SendRun.sameRecord = Proxiima.Conversations.SendAction.pass ∧ Proxiima.Conversations.sendOrder (Proxiima.Conversations.TurnPair.sameTool Proxiima.Conversations.FileChange.firstNewer) = Proxiima.Conversations.FirstTurn.first ∧ Proxiima.Conversations.sendOrder (Proxiima.Conversations.TurnPair.otherTool Proxiima.Conversations.FileChange.firstNewer) = Proxiima.Conversations.FirstTurn.first ∧ Proxiima.Conversations.sendOrder (Proxiima.Conversations.TurnPair.sameTool Proxiima.Conversations.FileChange.secondNewer) = Proxiima.Conversations.FirstTurn.second ∧ Proxiima.Conversations.sendOrder (Proxiima.Conversations.TurnPair.otherTool Proxiima.Conversations.FileChange.secondNewer) = Proxiima.Conversations.FirstTurn.second ∧ Proxiima.Conversations.sendOrder Proxiima.Conversations.TurnPair.sameFileEarlierFirst = Proxiima.Conversations.FirstTurn.first ∧ Proxiima.Conversations.sendOrder Proxiima.Conversations.TurnPair.sameFileLaterFirst = Proxiima.Conversations.FirstTurn.second`

✗ **two sends with separate records**, rejected: Two sends with separate records post an already posted turn again.

`Proxiima.Conversations.sendOnce Proxiima.Conversations.SendRecord.posted Proxiima.Conversations.SendRun.newRecord = Proxiima.Conversations.SendAction.post`

## Database authority

**Serving admission**: Serving admission checks the role split and the live relation and definer inventory after schema validation.

- validateSchema
- validatePlatform
- validateRuntime

**Database operation**: The connection chosen by the database operation.

- serve
- operateAsPlatform
- migrate
- validateSchema

**Connection purpose**: The runtime, platform and migration pools use their resolved per-pool settings at startup.

- runtime
- platform
- migration

**Storage overlay**: The storage block being overlaid.

- pool
- tuning

**Overlay input**: The source's contribution after parsing, relative to the shipped defaults.

- unset
- explicitDefault
- nonDefault

**Grant phase step**: The opt-in grant phase starts after schema migration and store-number initialization and applies grants in one locked platform transaction.

- migrateSchema
- initializeStore
- grantInLockedTransaction

**Scoped reader grant step**: Reader grants cover the composed schemas and switch to the function owner only for the grant before restoring the platform role.

- selectComposedReader
- assumeOwnerLocally
- grantExecution
- restorePlatformRole

**Bootstrap ownership step**: Bootstrap transfers table ownership before dependent sequence ownership.

- relations
- sequences

**Storage outcome**: The external storage outcomes whose protocol category differs by operation.

- conflictOrConstraint
- exhaustedTransient

**Storage verb**: A read or write returning a storage failure.

- read
- write

**Protocol failure**: Public categories for the classified storage failures.

- invalidArgument
- internal

**serving admission order** = \[validateSchema, validatePlatform, validateRuntime]: Validation precedes handing out the serving storage.

**max identifier bytes** = 63: The PostgreSQL byte limit for each identifier part.

**min pool connections** = 1: The lowest usable pool size.

**default pool connections** = 5: The default number of connections per pool.

**default statement timeout ms** = 300000: The default statement timeout in milliseconds.

**omit statement timeout ms** = 0: The statement timeout value that omits the pool's startup option.

**default acquire timeout secs** = 5: The default acquisition timeout in seconds.

**default idle timeout secs** = 600: The default idle timeout in seconds.

**default max lifetime secs** = 1800: The default connection lifetime in seconds.

**runtime grant lock key** = 8102661242515254900: The advisory lock key serializing the platform grant phase is ASCII `proxgrnt` interpreted as a big-endian integer.

**default runtime grants** = no: Runtime grants are opt-in on the migration path.

**grant phase order** = \[migrateSchema, initializeStore, grantInLockedTransaction]: The platform applies opt-in grants after both database preparation steps succeed.

**scoped reader grant order** = \[selectComposedReader, assumeOwnerLocally, grantExecution, restorePlatformRole]: The order of one isolated reader grant.

**bootstrap ownership order** = \[relations, sequences]: The PostgreSQL object-ownership replay order.

**rule sqlstate** = "PX001": A SQLSTATE reporting a caller-facing storage refusal with a rule in the constraint field.

**backstop sqlstate** = "PX002": A SQLSTATE reporting an internal storage backstop without a caller-facing rule.

**transient sqlstates** = \["40P01", "40001", "55P03"]: PostgreSQL SQLSTATEs that allow the transaction to be replayed after rollback.

| database operation | connection purpose |
| --- | --- |
| serve | runtime |
| operateAsPlatform | platform |
| migrate | migration |
| validateSchema | migration |

- connection purpose: Migration and schema validation share the direct or session-mode migration connection policy.

| storage overlay | overlay input | overlay supplied |
| --- | --- | --- |
| pool | unset | no |
| pool | explicitDefault | yes |
| pool | nonDefault | yes |
| tuning | unset | no |
| tuning | explicitDefault | no |
| tuning | nonDefault | yes |

- overlay supplied: Pool overrides use setting presence; tuning overrides use a resolved value different from the default.

| storage verb | storage outcome | storage error category |
| --- | --- | --- |
| read | conflictOrConstraint | internal |
| read | exhaustedTransient | internal |
| write | conflictOrConstraint | invalidArgument |
| write | exhaustedTransient | internal |

- storage error category: Reads collapse storage failures to internal; writes distinguish caller-fixable conflicts and constraints from exhausted retries.

## Decisions

**Kept sentence**: A sentence a version keeps, for the person who writes it.

- own
- ownDeleted: The writer said it and deleted its words since.
- anothers

**Word before**: What stands before a full stop, back to white space or an opening bracket.

- plain
- innerStop: It has a full stop inside, as "e.g".
- oneCharacter: One character, or none.
- shortNumber: A number of at most three digits, as in a date or a long list.
- shortForm: A word of `shortForms`.

**End mark**: The mark that may end a sentence.

- sure: An exclamation mark, a question mark or an ellipsis.
- fullStop

**Text after**: What follows the mark and its closing quotes and brackets.

- noSpace: No white space. The end of the text needs no mark.
- nothing: White space and nothing else.
- lowercase
- digit
- listItem: The start of a list item: a sign that opens no sentence, or a number or letter with a full stop, a colon or a bracket after it.
- other

**Same time**: Where two turns with the same time have it from.

- supplied: Somebody supplied it for at least one of them, as for the pieces of one long message.
- storing: Nobody supplied one, and the store filled in the moment it stored both, as for turns sent in one batch.

**Other turn**: When another turn of the conversation was said, seen from a stored turn.

- sameTime: At the same time, and not next to it if the time is that of storing.
- nextToItUntimed: Next to it in the order said, and one of the two has no supplied time.
- apart

**Proof**: What a reader is told about where a sentence comes from. It never says who said it.

- proven: The words stand in a stored turn.
- noted: An agent wrote the words down and no stored turn holds them.
- typed: The person typed the words into a card, attested by the host.

**Quoted**: How a sentence an agent quotes stands to the stored turns.

- standsInOwnTurn: Whole units inside one turn of the caller's own space, which the caller recorded.
- inNoTurn: No such turn holds the words as whole units.
- mayGoOnElsewhere: They touch an edge of their turn, and another turn may hold the rest (`mayHoldTheRest`).
- recordedByQuotingSession: The turn was recorded by the attested session that quotes it.
- notTheNextTurn: An answer from another turn than the person's directly after its question. Any other turn between them breaks the link, also an agent's turn with the same supplied time as the answer, a forgotten one and one the caller recorded that another space they read holds now.
- saidAfterTheDecision: A turn said later than the decision, by more than `Proxiima.Memory.futureOccurrenceMinutes`. A turn without a supplied time counts as said when it was stored.

**Stored with**: What is stored of a noted sentence, apart from its words.

- proof
- turn: The turn that proves it.
- saidAt
- tool
- recordedApart
- place: Its place among the sentences stays, so nobody reads them in another order (`Moment`).
- conversation: The conversation it was noted in. A deletion finds it by this.
- notedIn: The version it was noted in. A deletion with a bound asks it, and so does the limit of `Quoted.saidAfterTheDecision`.
- notedBy: Who noted it, and in which session. A proof that arrives compares its turn with both.

**Noted with**: Where a turn is looked for that proves a noted sentence.

- conversation: The agent named its conversation, or that of its question.
- writerUnknown: The conversation is named, and nobody knows any more who noted the sentence. Its version was erased before the original kept the writer.
- noConversation

**Proof lock**: The locks of the two writes that meet in a conversation: the one that records a decision and the one that stores a turn.

- admission: All that any write takes for its own memory: the request key, the fences and the series. An erase of a conversation holds the person's fence exclusively, so it meets neither write behind this lock.
- conversations: The conversations it touched, in the order of their IDs.
- listedRows: A decision alone: the rows in its own space whose words it copies into its search text.
- originals: The originals of the noted sentences, by version and slot.
- followingRows: The rows of those sentences that follow their decisions, by slot, as a decision holds the ones it lists.

**Proof step**: What both writes do in their one transaction, once their own turn or sentences are stored.

- holdConversations
- lookForNotedSentences
- prove
- commit

**Turn at commit**: What became of a stored turn between the moment a sentence was read in it and the commit of the decision.

- stands
- forgotten
- erased: The turn is erased, by its person or by age.

**Read sentence end**: What the write does with a sentence that was read in a stored turn, whether the turn proves it or not.

- writtenAsRead
- writtenAsNoted
- callRefused: The whole call is refused with `turn_not_usable` and stores nothing.

**Decide step**: The steps of `core_decide` that touch the turns it quotes.

- readTurns: Before the write transaction, without a lock.
- holdOwnerFence: The person's owner fence, shared. An erase of a conversation's turns holds it exclusively until it commits.
- holdTurns: Read again which of the turns stand, and hold those until the commit (`readSentenceEnd`). An erase by source holds the fence only shared, so this step waits for it.
- writeSentences

**Sessions**: The attested sessions of the call that recorded a turn and the call that quotes it.

- same
- different
- unattested: A host attested one of them or none.

**Moment**: The moment a sentence has its place by, from the proof it is written with. It is kept with the original from then on and never changes, also when a turn proves the sentence later.

- said: When its stored turn was said.
- noted: When it was written down. Nobody knows when it was said.

**Decision time**: When a version of a decision happened.

- daySaid: The day its last new sentence was said, without the time of day.
- noted: The moment it is written down.

**Superseded**: What `supersedes` names in a decision write.

- nothing
- ownHead
- ownOlder
- groupHead
- groupOlder

**Decision write**: What a decision write does. Every row it writes belongs to the caller's own space.

- startSeries
- appendToOwnSeries
- correctPrivately: Start a private series that names the group's version it corrects. The group's series stays as it is.
- refuseMovedHead

**Sentence**: One sentence of a decision, in the row that follows the decision's owner.

- filled: The row holds the words.
- blank: The row holds nothing. Only the original with its sayer has the words.

**Original**: The row of a sentence that stays with the person who said it.

- held
- deleted: The mark of a deleted sentence. The row holds nothing but its place, and that only while a group still has the words, so their order stays. The place still tells when the sentence was said and names the deleted turn. That of an answer put behind its question tells the time and the turn of the question too. It is in the person's own row, and no read, search or export shows it to a group.

**Reader**: Who reads a decision.

- sayer: The person whose space holds the original of the sentence.
- spaceReader: A reader of the space that holds the decision.
- goalAudience: A reader who sees the decision through a Goal it is published to.

**Shown**: What a reader learns of one sentence.

- words
- deleted: One of a number of sentences the reader deleted.
- countOnly: One of a bare number of sentences that cannot be read.

**Arrival**: Whose space a decision arrives in, for one of its sentences.

- atItsSayer: The person who said the sentence.
- elsewhere

**Listing**: A decision, seen from an act that changes who has the words of a sentence: a take back, a move, an erase.

- named: The act is about this decision, and it lists the sentence.
- besideIt: Another decision of the space that lists the sentence too, as a correction does once it is moved there.
- listsItNot

**Give case**: A sentence somebody gives to the group that holds the decision, or names in a share, as the store finds it.

- mine
- mineAsViewer: The caller said it, and their role in the group reads and does not write.
- mineAndUnreadable: The caller said it, and reads the decision no more.
- withAPerson: A person's space holds the decision, so nobody would get the words.
- heldElsewhere: The caller said it, and it belongs to a decision another space holds, as after an admin moved a correction. It is given there.
- hostVeto
- questionWithheld: It answers a question the group would not have (`keepsAnswer`).
- wordsDeleted: The caller deleted the words.
- namesOtherConversation: The words are a stored note that names another conversation.
- anothers

**Take back case**: A sentence somebody takes back, as the store finds it.

- given: The caller said it and gave it to the group that holds the decision.
- givenWithoutRole: Given, and the caller has no role in the group now, or never had one.
- givenAndMovedOn: Given, and an admin moved the decision into their own space since.
- givenAndForgotten
- givenAndDeleted: Given, and the caller deleted the words from their own space since.
- neverGiven
- erased: The decision is erased, and the original of the sentence with it.
- anothers

**Take back**: What a take back does.

- cleared: The words are gone from every version and from the search text.
- nothingToDo: The same answer with nothing changed. It does not say why.
- refused

**Withdrawn**: Which of a question and its answer is taken back.

- question
- answer

**Exchange**: What a group has of a question and its answer.

- both
- questionAlone
- answerAlone
- neither

**Join head**: The newest version of a group's decision, seen by the share of a private correction.

- corrected: The version the correction names.
- namedInOver: A newer one, which the share names in `over`.
- unseen: A newer one the person has not seen.
- none: The decision is gone, or the person no longer reads it.

**Join**: What the share of a private correction does to the group's decision.

- appendVersion
- refuseMovedHead
- refuseNothingToCorrect

**Join step**: The writes of a join, all in one transaction.

- appendVersion: Under a request key made from the private version, so that a repeated share finds what the first one wrote.
- rekeySentences: The new sentences and their originals belong to the new version from now on.
- setSentences
- erasePrivateSeries

**Sentence turn**: The stored turn of a sentence, seen from one page of an erase.

- onThisPage: The page erases the turn.
- stands: The turn still stands in the person's space after the page.
- gone: The turn that proved the words no longer stands there. It may have aged out before.
- noTurn: The sentence is noted: no stored turn holds it.

**Conversation named**: What the selection of an erase says about the conversation a sentence was said in. A bound is a memory id. It is compared with the id of the turn, or with the id of the version a noted sentence was first noted in.

- notNamed: The selection names turns or an age, and no conversation of this sentence.
- whole: All of the conversation.
- belowBound: The conversation up to a bound, and the id is below it.
- fromBoundOn: The conversation up to a bound, and the id is the bound or a later one.

**Sentence end**: What a page of an erase of turns does with one sentence of the person.

- keep
- clear: The original becomes the mark of a deleted sentence, and the row in the person's own space holds nothing.
- clearOriginalAlone: The original becomes the mark and keeps its place (`keepsPlace`). The row another space holds stays as that space was given it.
- refuseGivenWordsRemain: The whole page refuses with `given_words_remain` and names the decision.

**Words kept in**: Where the person's store holds the words of a sentence.

- original
- ownRow: The row that follows the decision, while the decision is in the person's space.
- searchedText: The text a search reads, which every version that lists the sentence has of its own.
- searchedTextOfForgottenVersion
- searchEntry

**Deletion step**: The steps of one page that carries out a person's deletion.

- holdOwnerFence: The person's owner fence, exclusive. A new decision and a move of one out of their space take it too, so neither runs beside the page. A take back holds the fence of the space that has the decision instead, and meets the page at the originals.
- lockOriginals: The originals, in the order of their ids. Whoever fills or blanks a group's row locks the original first, in the same order, so the two wait for each other and never cross.
- readGiven: Whether another space holds the words now, which refuses the page before anything is deleted.
- clearWords
- eraseTurns

**Words held by**: Who holds the words of one sentence that goes with the conversation, the person's own copies or a group's.

- both
- person
- group
- nobody

**Deletion call**: The two calls of a deletion that takes the words back, each repeated until nothing is left for it. Each page of either is a commit of its own, so the host can stop after any.

- takeBackGivenWords
- eraseTurns

**sentence max** = 8: The most sentences one person has in one version of a decision, the kept ones included.

**sentence max chars** = 1000: The longest sentence in characters.

**conversation window** = 500: The most stored turns of one conversation a quoted sentence is looked for in.

**came of max** = 20: The most later uses of a memory one why answer lists. A longer list is cut and says so.

**short forms** = "approx ca etc vs dr mr mrs ms prof st fr hr nr bzw evtl ggf inkl max min usw tel str": The words after which a full stop is no sure end, in lower case and with a space between two.

**proof lock order** = \[admission, conversations, listedRows, originals, followingRows]: Each lock is taken after the ones before it. Of two writes that meet in a conversation, one waits for it and holds nothing behind it.

**proof order** = \[holdConversations, lookForNotedSentences, prove, commit]: Both writes look only once they hold the conversation, and hold it until they commit. `Causa.Decisions.one_of_two_writers_sees_the_other` says what for.

**decide order** = \[readTurns, holdOwnerFence, holdTurns, writeSentences]: Steps of a decision's write, in order. All but the first are one transaction.

**join order** = \[appendVersion, rekeySentences, setSentences, erasePrivateSeries]: Join steps, in order.

**given words page** = 100: The most shared decisions one page of `given_words_of` names, and the most sentences one page of `take_back_given_words` starts from.

**cleared words** = \[original, ownRow, searchedText, searchedTextOfForgottenVersion, searchEntry]: What a deletion clears, all in the commit that erases the turn.

**deletion order** = \[holdOwnerFence, lockOriginals, readGiven, clearWords, eraseTurns]: Deletion steps, in order, all in one transaction.

| kept sentence | droppable | counts for writer |
| --- | --- | --- |
| own | yes | yes |
| ownDeleted | no | no |
| anothers | no | no |

- droppable: Whether the writer has its id, to leave it out of the next version.
- counts for writer: Whether a kept sentence counts against `sentenceMax`.

| end mark | text after | ends unit |
| --- | --- | --- |
| sure | noSpace | no |
| sure | nothing | yes |
| sure | lowercase | no |
| sure | digit | yes |
| sure | listItem | no |
| sure | other | yes |
| fullStop (plain) | noSpace | no |
| fullStop (plain) | nothing | yes |
| fullStop (plain) | lowercase | no |
| fullStop (plain) | digit | no |
| fullStop (plain) | listItem | no |
| fullStop (plain) | other | yes |
| fullStop (innerStop) | noSpace | no |
| fullStop (innerStop) | nothing | yes |
| fullStop (innerStop) | lowercase | no |
| fullStop (innerStop) | digit | no |
| fullStop (innerStop) | listItem | no |
| fullStop (innerStop) | other | no |
| fullStop (oneCharacter) | noSpace | no |
| fullStop (oneCharacter) | nothing | yes |
| fullStop (oneCharacter) | lowercase | no |
| fullStop (oneCharacter) | digit | no |
| fullStop (oneCharacter) | listItem | no |
| fullStop (oneCharacter) | other | no |
| fullStop (shortNumber) | noSpace | no |
| fullStop (shortNumber) | nothing | yes |
| fullStop (shortNumber) | lowercase | no |
| fullStop (shortNumber) | digit | no |
| fullStop (shortNumber) | listItem | no |
| fullStop (shortNumber) | other | no |
| fullStop (shortForm) | noSpace | no |
| fullStop (shortForm) | nothing | yes |
| fullStop (shortForm) | lowercase | no |
| fullStop (shortForm) | digit | no |
| fullStop (shortForm) | listItem | no |
| fullStop (shortForm) | other | no |

- ends unit: Whether a unit of quotation ends at a mark. A doubtful full stop ends none, and a list item stays with the sentence that introduces its list.

| same speaker | later id | same time | may come next |
| --- | --- | --- | --- |
| yes | yes | supplied | yes |
| yes | yes | storing | yes |
| yes | no | supplied | yes |
| yes | no | storing | no |
| no | yes | supplied | yes |
| no | yes | storing | yes |
| no | no | supplied | no |
| no | no | storing | no |

- may come next: Whether a turn with the same time as this one may come next after it. Ids follow the order of storing, and a batch is stored in the order it was sent. So `laterId` decides between turns without a supplied time. Turns of one speaker with one supplied time may be the pieces of one message, stored in any order.

**may hold the rest**: Whether the other turn may hold the rest of the message. A forgotten turn counts like a stored one, and so does one the caller recorded that another space they read holds now. The pieces may be stored in any order.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s0 : sameTime (supplied)
  s0 --> s1 : sameTime (storing)
  s0 --> s0 : nextToItUntimed
  s0 --> s1 : apart
  s1 --> s1 : sameTime (supplied)
  s1 --> s1 : sameTime (storing)
  s1 --> s1 : nextToItUntimed
  s1 --> s1 : apart
```

| quoted | quoted proof |
| --- | --- |
| standsInOwnTurn | proven |
| inNoTurn | noted |
| mayGoOnElsewhere | noted |
| recordedByQuotingSession | noted |
| notTheNextTurn | noted |
| saidAfterTheDecision | noted |

- quoted proof: The proof an agent's sentence gets.

**answer proof**: The proof of a sentence that answers a question. It is looked up only when a stored turn proves the question, so a question whose turn arrives last proves both.

```mermaid
stateDiagram-v2
  state "proven" as s0
  state "noted" as s1
  state "typed" as s2
  s0 --> s0 : standsInOwnTurn
  s0 --> s1 : inNoTurn
  s0 --> s1 : mayGoOnElsewhere
  s0 --> s1 : recordedByQuotingSession
  s0 --> s1 : notTheNextTurn
  s0 --> s1 : saidAfterTheDecision
  s1 --> s1 : standsInOwnTurn
  s1 --> s1 : inNoTurn
  s1 --> s1 : mayGoOnElsewhere
  s1 --> s1 : recordedByQuotingSession
  s1 --> s1 : notTheNextTurn
  s1 --> s1 : saidAfterTheDecision
  s2 --> s1 : standsInOwnTurn
  s2 --> s1 : inNoTurn
  s2 --> s1 : mayGoOnElsewhere
  s2 --> s1 : recordedByQuotingSession
  s2 --> s1 : notTheNextTurn
  s2 --> s1 : saidAfterTheDecision
```

**arrive**: The proof of a sentence once a turn of its conversation is stored. A noted sentence is looked up again as a decision recorded now would look it up, and nothing else changes.

```mermaid
stateDiagram-v2
  state "proven" as s0
  state "noted" as s1
  state "typed" as s2
  s0 --> s0 : standsInOwnTurn
  s0 --> s0 : inNoTurn
  s0 --> s0 : mayGoOnElsewhere
  s0 --> s0 : recordedByQuotingSession
  s0 --> s0 : notTheNextTurn
  s0 --> s0 : saidAfterTheDecision
  s1 --> s0 : standsInOwnTurn
  s1 --> s1 : inNoTurn
  s1 --> s1 : mayGoOnElsewhere
  s1 --> s1 : recordedByQuotingSession
  s1 --> s1 : notTheNextTurn
  s1 --> s1 : saidAfterTheDecision
  s2 --> s2 : standsInOwnTurn
  s2 --> s2 : inNoTurn
  s2 --> s2 : mayGoOnElsewhere
  s2 --> s2 : recordedByQuotingSession
  s2 --> s2 : notTheNextTurn
  s2 --> s2 : saidAfterTheDecision
```

| stored with | arrival writes |
| --- | --- |
| proof | yes |
| turn | yes |
| saidAt | yes |
| tool | yes |
| recordedApart | yes |
| place | no |
| conversation | no |
| notedIn | no |
| notedBy | no |

- arrival writes: What a proof that arrives writes. The words and all else stay as they were noted.

| noted with | proof | awaits a turn |
| --- | --- | --- |
| conversation | proven | no |
| conversation | noted | yes |
| conversation | typed | no |
| writerUnknown | proven | no |
| writerUnknown | noted | no |
| writerUnknown | typed | no |
| noConversation | proven | no |
| noConversation | noted | no |
| noConversation | typed | no |

- awaits a turn: Whether an arriving turn can prove the sentence.

| turn at commit | read sentence end |
| --- | --- |
| stands | writtenAsRead |
| forgotten | callRefused |
| erased | callRefused |

- read sentence end: Words read in a turn are written only while that turn stands.

| sessions | recorded apart |
| --- | --- |
| same | — |
| different | yes |
| unattested | — |

- recorded apart: What a reader is told about the two sessions: `true`, or nothing.

| proof | placed by |
| --- | --- |
| proven | said |
| noted | noted |
| typed | noted |

- placed by: What places a sentence among the others. An answer never stands before its question.

| brings sentences | every time known | last before today | decided at |
| --- | --- | --- | --- |
| yes | yes | yes | daySaid |
| yes | yes | no | noted |
| yes | no | yes | noted |
| yes | no | no | noted |
| no | yes | yes | noted |
| no | yes | no | noted |
| no | no | yes | noted |
| no | no | no | noted |

- decided at: When a version of a decision happened. Where the turns stored when its write looks the sentences up tell when each of its new sentences was said, and the last of them was said before today (UTC), it is that day. Otherwise it is the moment the version is written down, and so for one that brings no new sentence. A decision found later in stored conversations thus counts on the day it was taken, and whoever reads it learns the day, not the time of day. A turn that arrives after that still proves its sentence and changes no day.

| superseded | decision write |
| --- | --- |
| nothing | startSeries |
| ownHead | appendToOwnSeries |
| ownOlder | refuseMovedHead |
| groupHead | correctPrivately |
| groupOlder | refuseMovedHead |

- decision write: A decision of a group is corrected privately, and a version that is no longer the head is not corrected at all.

| question | answer | keeps answer |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | no |
| no | no | yes |

- keeps answer: Whether a version may keep an answer with or without the question it answers.

| sentence | original | reader | shows |
| --- | --- | --- | --- |
| filled | held | sayer | words |
| filled | held | spaceReader | words |
| filled | held | goalAudience | countOnly |
| filled | deleted | sayer | words |
| filled | deleted | spaceReader | words |
| filled | deleted | goalAudience | countOnly |
| blank | held | sayer | words |
| blank | held | spaceReader | countOnly |
| blank | held | goalAudience | countOnly |
| blank | deleted | sayer | deleted |
| blank | deleted | spaceReader | countOnly |
| blank | deleted | goalAudience | countOnly |

- shows: What the why read shows of a sentence.

| sentence | reader | found by words |
| --- | --- | --- |
| filled | sayer | yes |
| filled | spaceReader | yes |
| filled | goalAudience | no |
| blank | sayer | no |
| blank | spaceReader | no |
| blank | goalAudience | no |

- found by words: Whether a text search finds the decision by the words of a sentence.

| owner kind | sentence | after move |
| --- | --- | --- |
| personal | filled | blank |
| personal | blank | blank |
| group | filled | filled |
| group | blank | blank |

- after move: What a move of the decision to another owner leaves of a sentence, by the owner it leaves.

| arrival | original | sentence | after arrival |
| --- | --- | --- | --- |
| atItsSayer | held | filled | filled |
| atItsSayer | held | blank | blank |
| atItsSayer | deleted | filled | blank |
| atItsSayer | deleted | blank | blank |
| elsewhere | held | filled | filled |
| elsewhere | held | blank | blank |
| elsewhere | deleted | filled | filled |
| elsewhere | deleted | blank | blank |

- after arrival: What the arrival in the new space leaves of a sentence, after `afterMove`. A person's own decisions hold no sentence of a conversation they deleted.

| listing | text follows |
| --- | --- |
| named | yes |
| besideIt | yes |
| listsItNot | no |

- text follows: Whether the act makes the search text of the decision anew.

| give case | give |
| --- | --- |
| mine | yes |
| mineAsViewer | yes |
| mineAndUnreadable | no |
| withAPerson | no |
| heldElsewhere | no |
| hostVeto | no |
| questionWithheld | no |
| wordsDeleted | no |
| namesOtherConversation | no |
| anothers | no |

- give: Whether the sentence is given.

| callers own | named | sentence | after share |
| --- | --- | --- | --- |
| yes | yes | filled | filled |
| yes | yes | blank | filled |
| yes | no | filled | blank |
| yes | no | blank | blank |
| no | yes | filled | — |
| no | yes | blank | — |
| no | no | filled | filled |
| no | no | blank | blank |

- after share: What the row of a sentence holds after a share, given what it held after the decision left the person's space (`afterMove`). A share names every sentence of the caller's that the group has afterwards, and one that names a sentence of somebody else is refused.

| take back case | take back |
| --- | --- |
| given | cleared |
| givenWithoutRole | cleared |
| givenAndMovedOn | cleared |
| givenAndForgotten | cleared |
| givenAndDeleted | cleared |
| neverGiven | nothingToDo |
| erased | nothingToDo |
| anothers | nothingToDo |

- take back: Whoever said a sentence takes it back. No role and no state of the decision counts.

| writes own | take back | take back answer |
| --- | --- | --- |
| yes | cleared | cleared |
| yes | nothingToDo | nothingToDo |
| yes | refused | refused |
| no | cleared | refused |
| no | nothingToDo | refused |
| no | refused | refused |

- take back answer: What a request that takes a sentence back is answered, by what the store does. `writesOwn` says that it acts for a person and may write in their own space (`Proxiima.OwnerAuthority.writesOwnSpace`); that person is then the caller, and otherwise the store is not asked.

| original | given elsewhere | keeps place |
| --- | --- | --- |
| held | yes | yes |
| held | no | yes |
| deleted | yes | yes |
| deleted | no | no |

- keeps place: Whether an original keeps its place in the order said, by whether the holder of the decision has the words.

| withdrawn | exchange | after take back |
| --- | --- | --- |
| question | both | neither |
| question | questionAlone | neither |
| question | answerAlone | neither |
| question | neither | neither |
| answer | both | questionAlone |
| answer | questionAlone | questionAlone |
| answer | answerAlone | neither |
| answer | neither | neither |

- after take back: What the group has left. The answers of a question go with it, in the same transaction.

| join head | join |
| --- | --- |
| corrected | appendVersion |
| namedInOver | appendVersion |
| unseen | refuseMovedHead |
| none | refuseNothingToCorrect |

- join: A correction becomes the next version of the decision it corrects, over a head the person has seen. The head is compared when the version is written.

| sentence turn | conversation named | goes with page |
| --- | --- | --- |
| onThisPage | notNamed | yes |
| onThisPage | whole | yes |
| onThisPage | belowBound | yes |
| onThisPage | fromBoundOn | yes |
| stands | notNamed | no |
| stands | whole | no |
| stands | belowBound | no |
| stands | fromBoundOn | no |
| gone | notNamed | no |
| gone | whole | yes |
| gone | belowBound | yes |
| gone | fromBoundOn | no |
| noTurn | notNamed | no |
| noTurn | whole | yes |
| noTurn | belowBound | yes |
| noTurn | fromBoundOn | no |

- goes with page: Whether a sentence goes when the person deletes what the selection names. The time it was shared plays no part.

| question goes | answer goes | goes with question |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- goes with question: An answer goes with its question, by the link between the two and not by its own turn.

| erase cause | original | goes | given elsewhere | erase page |
| --- | --- | --- | --- | --- |
| aged | held | yes | yes | keep |
| aged | held | yes | no | keep |
| aged | held | no | yes | keep |
| aged | held | no | no | keep |
| aged | deleted | yes | yes | keep |
| aged | deleted | yes | no | keep |
| aged | deleted | no | yes | keep |
| aged | deleted | no | no | keep |
| personDeleted (leave) | held | yes | yes | clearOriginalAlone |
| personDeleted (leave) | held | yes | no | clear |
| personDeleted (leave) | held | no | yes | keep |
| personDeleted (leave) | held | no | no | keep |
| personDeleted (leave) | deleted | yes | yes | keep |
| personDeleted (leave) | deleted | yes | no | keep |
| personDeleted (leave) | deleted | no | yes | keep |
| personDeleted (leave) | deleted | no | no | keep |
| personDeleted (takeBack) | held | yes | yes | refuseGivenWordsRemain |
| personDeleted (takeBack) | held | yes | no | clear |
| personDeleted (takeBack) | held | no | yes | keep |
| personDeleted (takeBack) | held | no | no | keep |
| personDeleted (takeBack) | deleted | yes | yes | keep |
| personDeleted (takeBack) | deleted | yes | no | keep |
| personDeleted (takeBack) | deleted | no | yes | keep |
| personDeleted (takeBack) | deleted | no | no | keep |

- erase page: What the page does, by the cause the host states, the original, whether the sentence goes with the page (`goesWithPage`, `goesWithQuestion`), and whether another space holds its words.

| sentence end | sentence | row after erase |
| --- | --- | --- |
| keep | filled | filled |
| keep | blank | blank |
| clear | filled | blank |
| clear | blank | blank |
| clearOriginalAlone | filled | filled |
| clearOriginalAlone | blank | blank |
| refuseGivenWordsRemain | filled | filled |
| refuseGivenWordsRemain | blank | blank |

- row after erase: What the row that follows the decision holds after the page.

| original | goes | given elsewhere | named beforehand |
| --- | --- | --- | --- |
| held | yes | yes | yes |
| held | yes | no | no |
| held | no | yes | no |
| held | no | no | no |
| deleted | yes | yes | no |
| deleted | yes | no | no |
| deleted | no | yes | no |
| deleted | no | no | no |

- named beforehand: Whether `given_words_of` counts a sentence and `take_back_given_words` takes it back, before anything is erased.

| deletion call | words held by | held after call |
| --- | --- | --- |
| takeBackGivenWords | both | person |
| takeBackGivenWords | person | person |
| takeBackGivenWords | group | group |
| takeBackGivenWords | nobody | nobody |
| eraseTurns | both | both |
| eraseTurns | person | nobody |
| eraseTurns | group | group |
| eraseTurns | nobody | nobody |

- held after call: Who holds the words after a call reached the sentence. An erase that finds them with a group too refuses and changes nothing. The read names no sentence the person deleted before, so the group keeps what it was left then.

✓ **only a droppable sentence counts**: Nobody is stopped by a sentence they cannot leave out, and a refusal tells them only of their own.

`∀ (kept : Proxiima.Decisions.KeptSentence), Proxiima.Decisions.countsForWriter kept = Proxiima.Decisions.droppable kept`

✓ **doubt only joins**: A full stop ends a unit only where a sure mark would, so doubt can join sentences and never cut one.

`∀ (word : Proxiima.Decisions.WordBefore) (after : Proxiima.Decisions.TextAfter), Proxiima.Decisions.endsUnit (Proxiima.Decisions.EndMark.fullStop word) after = true → Proxiima.Decisions.endsUnit Proxiima.Decisions.EndMark.sure after = true`

✓ **a list stays with its introduction**: A list is never quoted without the sentence that introduces it.

`∀ (mark : Proxiima.Decisions.EndMark), Proxiima.Decisions.endsUnit mark Proxiima.Decisions.TextAfter.listItem = false`

✓ **storing keeps the order sent**: An answer sent after its question in one batch follows it, and never the other way round.

`∀ (sameSpeaker laterId : Bool), Proxiima.Decisions.mayComeNext sameSpeaker laterId Proxiima.Decisions.SameTime.storing = laterId`

✓ **an unknown time leaves a doubt**: Without the two times nobody can tell that a message is complete.

`Proxiima.Decisions.mayHoldTheRest true Proxiima.Decisions.OtherTurn.nextToItUntimed = true`

✓ **a shared moment of storing joins nothing**: The moment of storing is no time somebody spoke at. That two turns share it makes them no pieces of one message.

`∀ (sameSpeaker : Bool), Proxiima.Decisions.mayHoldTheRest sameSpeaker (Proxiima.Decisions.OtherTurn.sameTime Proxiima.Decisions.SameTime.storing) = false`

✓ **only a stored unit is proven**: Only a stored unit is proven: what may go on in another turn, a turn the quoting session recorded itself, a "Yes." to another question and what was said later all prove nothing.

`∀ (quoted : Proxiima.Decisions.Quoted), Proxiima.Decisions.quotedProof quoted = Proxiima.Decisions.Proof.proven ↔ quoted = Proxiima.Decisions.Quoted.standsInOwnTurn`

✓ **an agent cannot mark typed**: No agent can pass its own words off as typed by the person.

`∀ (quoted : Proxiima.Decisions.Quoted), Proxiima.Decisions.quotedProof quoted ≠ Proxiima.Decisions.Proof.typed`

✓ **an answer is quoted like any sentence**: After its proven question, an answer is proven like any sentence.

`∀ (quoted : Proxiima.Decisions.Quoted), Proxiima.Decisions.answerProof Proxiima.Decisions.Proof.proven quoted = Proxiima.Decisions.quotedProof quoted`

✓ **a yes waits for its question**: A "yes" proves nothing before its question is proven.

`∀ (quoted : Proxiima.Decisions.Quoted), Proxiima.Decisions.answerProof Proxiima.Decisions.Proof.noted quoted = Proxiima.Decisions.Proof.noted`

✓ **a late turn proves what a late decision would**: A turn that is stored late proves what a decision recorded after it would prove, and nothing more.

`∀ (quoted : Proxiima.Decisions.Quoted), Proxiima.Decisions.arrive Proxiima.Decisions.Proof.noted quoted = Proxiima.Decisions.quotedProof quoted`

✓ **a proof never weakens**: No turn takes a proof away.

`∀ (proof : Proxiima.Decisions.Proof) (quoted : Proxiima.Decisions.Quoted), Proxiima.Decisions.arrive proof quoted = Proxiima.Decisions.Proof.noted → proof = Proxiima.Decisions.Proof.noted`

✓ **a proof leaves the sentence where it was**: What finds a sentence for a deletion, and what orders it, no arrival changes.

`Proxiima.Decisions.arrivalWrites Proxiima.Decisions.StoredWith.place = false ∧ Proxiima.Decisions.arrivalWrites Proxiima.Decisions.StoredWith.conversation = false ∧ Proxiima.Decisions.arrivalWrites Proxiima.Decisions.StoredWith.notedIn = false ∧ Proxiima.Decisions.arrivalWrites Proxiima.Decisions.StoredWith.notedBy = false`

✓ **an unnamed conversation is never searched**: Words that name no conversation are never proven later, since nothing says which turn to ask.

`∀ (proof : Proxiima.Decisions.Proof), Proxiima.Decisions.awaitsATurn Proxiima.Decisions.NotedWith.noConversation proof = false`

✓ **a lost turn stores nothing**: The words of a turn that was deleted meanwhile come back in no form, as noted ones neither.

`∀ (turn : Proxiima.Decisions.TurnAtCommit), turn ≠ Proxiima.Decisions.TurnAtCommit.stands → Proxiima.Decisions.readSentenceEnd turn = Proxiima.Decisions.ReadSentenceEnd.callRefused`

✓ **a standing turn changes nothing**: The look before the commit takes nothing from a sentence whose turn stands.

`Proxiima.Decisions.readSentenceEnd Proxiima.Decisions.TurnAtCommit.stands = Proxiima.Decisions.ReadSentenceEnd.writtenAsRead`

✓ **an unattested session is not called apart**: Without two attested sessions the reader is told nothing.

`Proxiima.Decisions.recordedApart Proxiima.Decisions.Sessions.unattested = none`

✓ **only a stored turn dates a sentence**: Words that no stored turn holds take their place when they are written down, and never one before something said earlier.

`∀ (proof : Proxiima.Decisions.Proof), Proxiima.Decisions.placedBy proof = Proxiima.Decisions.Moment.said ↔ proof = Proxiima.Decisions.Proof.proven`

✓ **an unknown time dates no decision**: A sentence said at no known time dates no decision back.

`∀ (bringsSentences lastBeforeToday : Bool), Proxiima.Decisions.decidedAt bringsSentences false lastBeforeToday = Proxiima.Decisions.DecisionTime.noted`

✓ **a write without a share changes nothing a group reads**: Only the caller's own series gets another version, so a group reads nothing new before somebody shares.

`∀ (named : Proxiima.Decisions.Superseded), Proxiima.Decisions.decisionWrite named = Proxiima.Decisions.DecisionWrite.appendToOwnSeries → named = Proxiima.Decisions.Superseded.ownHead`

✓ **a yes keeps its question**: A "yes" is never kept without what it answers.

`Proxiima.Decisions.keepsAnswer false true = false`

✓ **others learn only a count**: Of a blank sentence everybody but its sayer learns that there is one, and nothing else: not even whether it was deleted. What the version itself shows, its writer, its time (`decidedAt`) and its statement, stands beside that.

`∀ (original : Proxiima.Decisions.Original) (reader : Proxiima.Decisions.Reader), reader ≠ Proxiima.Decisions.Reader.sayer → Proxiima.Decisions.shows Proxiima.Decisions.Sentence.blank original reader = Proxiima.Decisions.Shown.countOnly`

✓ **a found word is a shown word**: Nobody finds a decision by words the read would not show them.

`∀ (sentence : Proxiima.Decisions.Sentence) (original : Proxiima.Decisions.Original) (reader : Proxiima.Decisions.Reader), Proxiima.Decisions.foundByWords sentence reader = true → Proxiima.Decisions.shows sentence original reader = Proxiima.Decisions.Shown.words`

✓ **a move out of a personal space gives nothing**: A decision that leaves a person's space takes no word along, however it moves.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterMove Proxiima.OwnerAuthority.OwnerKind.personal sentence = Proxiima.Decisions.Sentence.blank`

✓ **leaving a group changes no sentence**: A decision that leaves a group keeps what the group had, and nothing more.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterMove Proxiima.OwnerAuthority.OwnerKind.group sentence = sentence`

✓ **a deleted sentence never comes back**: A sentence a person deleted and left with a group does not come back to them with the decision.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterArrival Proxiima.Decisions.Arrival.atItsSayer Proxiima.Decisions.Original.deleted sentence = Proxiima.Decisions.Sentence.blank`

✓ **an arrival takes nothing else**: The sentences of others, and those the person still holds, arrive as they left.

`∀ (arrival : Proxiima.Decisions.Arrival) (original : Proxiima.Decisions.Original) (sentence : Proxiima.Decisions.Sentence), ¬(arrival = Proxiima.Decisions.Arrival.atItsSayer ∧ original = Proxiima.Decisions.Original.deleted) → Proxiima.Decisions.afterArrival arrival original sentence = sentence`

✓ **every decision that lists it follows**: The act reaches every decision that lists the sentence, not only the one it is about (`Causa.Decisions.no_search_text_keeps_a_blanked_sentence`).

`∀ (listing : Proxiima.Decisions.Listing), Proxiima.Decisions.textFollows listing = true ↔ listing ≠ Proxiima.Decisions.Listing.listsItNot`

✓ **only ones own words are given**: A person gives what they said, still hold and read with the group that would get it. No role in that group is asked.

`∀ (found : Proxiima.Decisions.GiveCase), Proxiima.Decisions.give found = true ↔ found = Proxiima.Decisions.GiveCase.mine ∨ found = Proxiima.Decisions.GiveCase.mineAsViewer`

✓ **only the sayer gives**: Nobody gives the words of another person, an admin of the group included.

`Proxiima.Decisions.give Proxiima.Decisions.GiveCase.anothers = false`

✓ **an answer waits for its question**: A group never has an answer without the question it answers.

`Proxiima.Decisions.give Proxiima.Decisions.GiveCase.questionWithheld = false`

✓ **an unnamed sentence is withheld**: A sentence the caller does not name stays with them, also one the group had before.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterShare true false sentence = some Proxiima.Decisions.Sentence.blank`

✓ **a share leaves the words of others**: A share changes nothing about the sentences of others.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterShare false false sentence = some sentence`

✓ **a named sentence is given**: What the person ticks, the group has afterwards.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterShare true true sentence = some Proxiima.Decisions.Sentence.filled`

✓ **a named sentence of another is refused**: Nobody shares the words of another person by naming them.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterShare false true sentence = none`

✓ **the words of others stay out of a share**: A share out of a person's space takes no words of others along, also ones an admin holds there from a group.

`∀ (sentence : Proxiima.Decisions.Sentence), Proxiima.Decisions.afterShare false false (Proxiima.Decisions.afterMove Proxiima.OwnerAuthority.OwnerKind.personal sentence) = some Proxiima.Decisions.Sentence.blank`

✓ **the sayers take back is never refused**: When the request acts for the sayer and may write in their own space, nothing stands between them and the words they gave.

`∀ (found : Proxiima.Decisions.TakeBackCase), Proxiima.Decisions.takeBackAnswer true (Proxiima.Decisions.takeBack found) ≠ Proxiima.Decisions.TakeBack.refused`

✓ **no own space takes nothing back**: A request for a group, and one that may not write in the person's own space, clears nothing and is told so.

`∀ (answer : Proxiima.Decisions.TakeBack), Proxiima.Decisions.takeBackAnswer false answer = Proxiima.Decisions.TakeBack.refused`

✓ **a take back is answered as it went**: Whoever may take back is told what the store did: that words were cleared, or that there was nothing to clear.

`∀ (answer : Proxiima.Decisions.TakeBack), Proxiima.Decisions.takeBackAnswer true answer = answer`

✓ **all that was given is cleared**: Whatever the caller gave is cleared, wherever the decision is now, and nothing else is.

`∀ (found : Proxiima.Decisions.TakeBackCase), Proxiima.Decisions.takeBack found = Proxiima.Decisions.TakeBack.cleared ↔ found = Proxiima.Decisions.TakeBackCase.given ∨ found = Proxiima.Decisions.TakeBackCase.givenWithoutRole ∨ found = Proxiima.Decisions.TakeBackCase.givenAndMovedOn ∨ found = Proxiima.Decisions.TakeBackCase.givenAndForgotten ∨ found = Proxiima.Decisions.TakeBackCase.givenAndDeleted`

✓ **a take back with nothing left answers done**: A take back that is repeated, or comes after an erase, is answered and changes nothing.

`Proxiima.Decisions.takeBack Proxiima.Decisions.TakeBackCase.erased = Proxiima.Decisions.TakeBack.nothingToDo ∧ Proxiima.Decisions.takeBack Proxiima.Decisions.TakeBackCase.neverGiven = Proxiima.Decisions.TakeBack.nothingToDo`

✓ **only the sayer takes back**: Nobody clears the words of another person, an admin of the group included.

`Proxiima.Decisions.takeBack Proxiima.Decisions.TakeBackCase.anothers ≠ Proxiima.Decisions.TakeBack.cleared`

✓ **a sentence nobody has leaves no place**: The place goes with the last words. Once a deleted sentence is taken back, or its decision moves on without it, its row says nothing of when it was said or in which turn.

`Proxiima.Decisions.keepsPlace Proxiima.Decisions.Original.deleted false = false`

✓ **a held sentence keeps its place**: Its sayer still reads a sentence they hold, given or not, so it keeps its place.

`∀ (given : Bool), Proxiima.Decisions.keepsPlace Proxiima.Decisions.Original.held given = true`

✓ **a question taken back takes its answers**: No take back leaves the group a "yes" without what it answers.

`∀ (withdrawn : Proxiima.Decisions.Withdrawn) (had : Proxiima.Decisions.Exchange), Proxiima.Decisions.afterTakeBack withdrawn had ≠ Proxiima.Decisions.Exchange.answerAlone`

✓ **a take back removes what it names**: A question taken back is gone, and so is an answer, which leaves its question where it was.

`∀ (had : Proxiima.Decisions.Exchange), Proxiima.Decisions.afterTakeBack Proxiima.Decisions.Withdrawn.question had = Proxiima.Decisions.Exchange.neither ∧ Proxiima.Decisions.afterTakeBack Proxiima.Decisions.Withdrawn.answer had ≠ Proxiima.Decisions.Exchange.both ∧ (Proxiima.Decisions.afterTakeBack Proxiima.Decisions.Withdrawn.answer had = Proxiima.Decisions.Exchange.questionAlone ↔ had = Proxiima.Decisions.Exchange.both ∨ had = Proxiima.Decisions.Exchange.questionAlone)`

✓ **a moved head refuses the join**: Nobody replaces a version they have not seen.

`Proxiima.Decisions.join Proxiima.Decisions.JoinHead.unseen = Proxiima.Decisions.Join.refuseMovedHead`

✓ **only a seen head takes a version**: A correction goes only over a head the person has seen.

`∀ (head : Proxiima.Decisions.JoinHead), Proxiima.Decisions.join head = Proxiima.Decisions.Join.appendVersion ↔ head = Proxiima.Decisions.JoinHead.corrected ∨ head = Proxiima.Decisions.JoinHead.namedInOver`

✓ **a correction of nothing is refused**: A decision that is gone is not brought back by its correction.

`Proxiima.Decisions.join Proxiima.Decisions.JoinHead.none = Proxiima.Decisions.Join.refuseNothingToCorrect`

✓ **a proven sentence follows its turn**: A proven sentence goes exactly in the commit that erases its turn, whatever the selection.

`∀ (named : Proxiima.Decisions.ConversationNamed), Proxiima.Decisions.goesWithPage Proxiima.Decisions.SentenceTurn.onThisPage named = true ∧ Proxiima.Decisions.goesWithPage Proxiima.Decisions.SentenceTurn.stands named = false`

✓ **a noted sentence goes below the bound**: A noted sentence goes with its conversation, up to the bound where there is one.

`∀ (named : Proxiima.Decisions.ConversationNamed), Proxiima.Decisions.goesWithPage Proxiima.Decisions.SentenceTurn.noTurn named = true ↔ named = Proxiima.Decisions.ConversationNamed.whole ∨ named = Proxiima.Decisions.ConversationNamed.belowBound`

✓ **an aged out turn leaves no sentence behind**: A sentence whose turn aged out before is not forgotten when the person deletes the conversation later.

`Proxiima.Decisions.goesWithPage Proxiima.Decisions.SentenceTurn.gone Proxiima.Decisions.ConversationNamed.whole = true`

✓ **a gone turn counts as none**: A sentence whose turn no longer stands goes as a noted one does, with its conversation and up to the bound.

`∀ (named : Proxiima.Decisions.ConversationNamed), Proxiima.Decisions.goesWithPage Proxiima.Decisions.SentenceTurn.gone named = Proxiima.Decisions.goesWithPage Proxiima.Decisions.SentenceTurn.noTurn named`

✓ **a cleared question clears its answers**: No commit leaves an answer without its question, also when the two turns are erased on different pages.

`∀ (questionGoes answerGoes : Bool), (Proxiima.Decisions.keepsAnswer (!questionGoes) !Proxiima.Decisions.goesWithQuestion questionGoes answerGoes) = true`

✓ **an answer alone follows its own turn**: An answer whose question stays goes when its own turn does, and not before.

`∀ (answerGoes : Bool), Proxiima.Decisions.goesWithQuestion false answerGoes = answerGoes`

✓ **ageing out keeps every sentence**: A decision keeps its sentences when their turns age out.

`∀ (original : Proxiima.Decisions.Original) (goes givenElsewhere : Bool), Proxiima.Decisions.erasePage Proxiima.ErasureExport.EraseCause.aged original goes givenElsewhere = Proxiima.Decisions.SentenceEnd.keep`

✓ **a deleted conversation leaves no word**: When the person deletes the conversation, no page keeps a sentence that goes with it.

`∀ (words : Proxiima.ErasureExport.GivenWords) (givenElsewhere : Bool), Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted words) Proxiima.Decisions.Original.held true givenElsewhere ≠ Proxiima.Decisions.SentenceEnd.keep`

✓ **what does not go stays**: A page leaves every sentence alone that does not go with it.

`∀ (cause : Proxiima.ErasureExport.EraseCause) (original : Proxiima.Decisions.Original) (givenElsewhere : Bool), Proxiima.Decisions.erasePage cause original false givenElsewhere = Proxiima.Decisions.SentenceEnd.keep`

✓ **a page refuses while given words remain**: A page refuses exactly when the person wants the words back and another space still holds some that go.

`∀ (cause : Proxiima.ErasureExport.EraseCause) (original : Proxiima.Decisions.Original) (goes givenElsewhere : Bool), Proxiima.Decisions.erasePage cause original goes givenElsewhere = Proxiima.Decisions.SentenceEnd.refuseGivenWordsRemain ↔ cause = Proxiima.ErasureExport.EraseCause.personDeleted Proxiima.ErasureExport.GivenWords.takeBack ∧ original = Proxiima.Decisions.Original.held ∧ goes = true ∧ givenElsewhere = true`

✓ **a page leaves a place only beside given words**: A page that cleared the original leaves its place exactly where it left the words to another space, so the order stays there. The place tells the person, and nobody else, the time and the turn.

`∀ (words : Proxiima.ErasureExport.GivenWords) (givenElsewhere : Bool), Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted words) Proxiima.Decisions.Original.held true givenElsewhere ≠ Proxiima.Decisions.SentenceEnd.refuseGivenWordsRemain → (Proxiima.Decisions.keepsPlace Proxiima.Decisions.Original.deleted givenElsewhere = true ↔ Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted words) Proxiima.Decisions.Original.held true givenElsewhere = Proxiima.Decisions.SentenceEnd.clearOriginalAlone)`

✓ **an erase leaves the given words**: No erase of a person's turns changes what a space that was given a sentence reads.

`∀ (cause : Proxiima.ErasureExport.EraseCause) (original : Proxiima.Decisions.Original) (goes : Bool), Proxiima.Decisions.rowAfterErase (Proxiima.Decisions.erasePage cause original goes true) Proxiima.Decisions.Sentence.filled = Proxiima.Decisions.Sentence.filled`

✓ **a deletion blanks the persons own row**: A deletion blanks the row in the person's own space, whatever they chose for the words a group was given.

`∀ (words : Proxiima.ErasureExport.GivenWords) (row : Proxiima.Decisions.Sentence), Proxiima.Decisions.rowAfterErase (Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted words) Proxiima.Decisions.Original.held true false) row = Proxiima.Decisions.Sentence.blank`

✓ **no erase fills a row**: No erase brings words into a row that held none.

`∀ (did : Proxiima.Decisions.SentenceEnd), Proxiima.Decisions.rowAfterErase did Proxiima.Decisions.Sentence.blank = Proxiima.Decisions.Sentence.blank`

✓ **a repeated erase changes no sentence**: The host repeats an erase after a restore or a lost reply, and the repeat finds nothing to do.

`∀ (words : Proxiima.ErasureExport.GivenWords) (goes givenElsewhere : Bool), Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted words) Proxiima.Decisions.Original.deleted goes givenElsewhere = Proxiima.Decisions.SentenceEnd.keep`

✓ **the read names what would refuse**: The read names exactly the words that would make an erase refuse, so a host that takes back what it read is refused only for a sentence given since.

`∀ (original : Proxiima.Decisions.Original) (goes givenElsewhere : Bool), Proxiima.Decisions.namedBeforehand original goes givenElsewhere = true ↔ Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted Proxiima.ErasureExport.GivenWords.takeBack) original goes givenElsewhere = Proxiima.Decisions.SentenceEnd.refuseGivenWordsRemain`

✓ **the calls follow the read and the page**: The two calls do what the read names and what a page answers: words are taken back where the read counts them, the erase holds where the page refuses, and it clears where the page clears.

`(Proxiima.Decisions.namedBeforehand Proxiima.Decisions.Original.held true true = true ∧ Proxiima.Decisions.heldAfterCall Proxiima.Decisions.DeletionCall.takeBackGivenWords Proxiima.Decisions.WordsHeldBy.both = Proxiima.Decisions.WordsHeldBy.person) ∧ (Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted Proxiima.ErasureExport.GivenWords.takeBack) Proxiima.Decisions.Original.held true true = Proxiima.Decisions.SentenceEnd.refuseGivenWordsRemain ∧ Proxiima.Decisions.heldAfterCall Proxiima.Decisions.DeletionCall.eraseTurns Proxiima.Decisions.WordsHeldBy.both = Proxiima.Decisions.WordsHeldBy.both) ∧ Proxiima.Decisions.erasePage (Proxiima.ErasureExport.EraseCause.personDeleted Proxiima.ErasureExport.GivenWords.takeBack) Proxiima.Decisions.Original.held true false = Proxiima.Decisions.SentenceEnd.clear ∧ Proxiima.Decisions.heldAfterCall Proxiima.Decisions.DeletionCall.eraseTurns Proxiima.Decisions.WordsHeldBy.person = Proxiima.Decisions.WordsHeldBy.nobody`

✓ **a call with nothing to do changes nothing**: A call changes nothing where it has nothing to do: words the person left with a group before stay there, deleted ones stay deleted, and a take back leaves the person their own copy.

`∀ (call : Proxiima.Decisions.DeletionCall), Proxiima.Decisions.heldAfterCall call Proxiima.Decisions.WordsHeldBy.group = Proxiima.Decisions.WordsHeldBy.group ∧ Proxiima.Decisions.heldAfterCall call Proxiima.Decisions.WordsHeldBy.nobody = Proxiima.Decisions.WordsHeldBy.nobody ∧ Proxiima.Decisions.heldAfterCall Proxiima.Decisions.DeletionCall.takeBackGivenWords Proxiima.Decisions.WordsHeldBy.person = Proxiima.Decisions.WordsHeldBy.person`

✓ **no stop leaves the words with the group**: No call leaves the words with the group alone, where the person could no longer name them. So the host can stop after any call, or make them in the wrong order, and still take back what is left.

`∀ (call : Proxiima.Decisions.DeletionCall) (held : Proxiima.Decisions.WordsHeldBy), held ≠ Proxiima.Decisions.WordsHeldBy.group → Proxiima.Decisions.heldAfterCall call held ≠ Proxiima.Decisions.WordsHeldBy.group`

✓ **a deletion takes the words back**: Take back and then erase leave the words with nobody, from wherever an earlier attempt stopped.

`∀ (held : Proxiima.Decisions.WordsHeldBy), held ≠ Proxiima.Decisions.WordsHeldBy.group → Proxiima.Decisions.heldAfterCall Proxiima.Decisions.DeletionCall.eraseTurns (Proxiima.Decisions.heldAfterCall Proxiima.Decisions.DeletionCall.takeBackGivenWords held) = Proxiima.Decisions.WordsHeldBy.nobody`

## Edges

**Pin kind**: The kinds of pins, in projection order.

- origin
- reference
- read

**Pin field**: The relationship fields of a Memory admission.

- origins
- refs
- goalRefs
- guidedBy
- reads
- forkedFrom

**Pin shape**: How a pin field stores its targets.

- array
- scalar

**Pin field spec**: The role, storage shape and target layers of a pin field.

- column
- kind
- shape
- fact
- abstraction
- perspective

**Target projection**: The precedence of exact target states when a pin's source is readable.

- visible
- forgotten
- erased
- redacted

**Retracted ground**: How a direct ground's target projection is reported in retracted-grounds views.

- none: Not retracted, or unreadable to the caller.
- forgottenId: Readable forgotten ground, named by its exact version UUID.
- erasedCount: Witnessed hard-erased ground, counted without naming a UUID.

**Provenance**: The origin or subject declaration a schema contributes to ancestor traversal.

- undeclared
- originEdges
- payloadOnly
- none

**Edge scope**: Which pin kinds a graph read includes.

- structural: Authored provenance and references (`origin`, `reference`), excluding session `read` pins.
- all: Structural pins plus session `read` pins (`origin`, `reference`, `read`).

**Neighbor edges**: Whether and which one-hop pins a memory read or search returns.

- none: Return no neighbor edges.
- structural: Return authored `origin` and `reference` pins, excluding `read` pins.
- all: Return structural pins first, filling any remaining cap with `read` pins.

**Page key**: The components of a pin-page continuation key.

- sourceTime
- sourceId
- targetId
- kind

**Admission**: How a pin is presented at admission.

- fresh
- forkRevision
- schemaEvolution
- forkCopy: A fork copies the pins its source row holds.

**Admission witness**: What witnesses an exact pin during admission.

- liveReadableTarget
- capturedSourcePin

**Read set policy**: The host's binding for a write's read set, applied in the write transaction.

- strict: Refuse the write if any local pin is no longer live and readable in its named space.
- replay: Omit each local pin that is no longer live and readable in its named space.

**Local read admission**: The outcome of checking a local read pin inside a write.

- keep
- omit
- refuse

**Source state**: What the write's own transaction finds behind a handle a fresh pin names.

- liveReadable: A live memory its writer reads.
- forgotten: A memory its writer would read were it not forgotten.
- erased: A memory that was erased; only its witness remains.
- unreadable: A live memory outside what its writer reads.
- unknown: No memory, in this store or the store the handle's number names.

**Source binding**: Who names a source to a write.

- declared: The caller, in a tool argument.
- certified: The host, in its read set.

**grounding fields** = \[origins, refs]: Local storage fields that can ground a derived Memory, per `Causa.GroundsInFact`.

**pin order** = \[origin, reference, read]: The order of pin kinds in a projection.

**page key** = \[sourceTime, sourceId, targetId, kind]: The pin page key in comparison order.

**external replay kinds** = \[origin, reference]: The pin kinds compared for external-edge replay.

**max read pins** = 1024: The largest host read set, counted in distinct exact versions.

**max derive sources** = 256: The maximum number of raw sources in one derive declaration.

**max think seeds** = 8: The maximum number of seeds in a Think request.

**default walk depth** = 3: The default number of hops in a walk.

**max walk depth** = 8: The maximum number of hops in a walk.

**max remote leaves** = 64: The maximum number of distinct remote leaves read per lineage page.

**max remote sketch chars** = 200: The character ceiling for a remote walk sketch.

**max neighbor pins** = 200: The maximum number of hydrated pins per neighbor read.

**inbound source floor** = 256: The minimum number of candidate source rows in an inbound page read.

**single pin probe rows** = 2: The source limit for an inbound probe requesting just one edge.

**max snapshot edges** = 50000: The edge ceiling of a query snapshot, independent of its node window.

**fine pin lock budget** = 256: Pin target requests attempted before coarse locking is considered.

| pin kind | pin label |
| --- | --- |
| origin | "origin" |
| reference | "reference" |
| read | "read" |

- pin label: The wire and cross-store storage label of a pin kind.

| pin field | pin field |
| --- | --- |
| origins | column: "origins", kind: origin, shape: array, fact: \[], abstraction: \[Fact, Abstraction], perspective: \[Abstraction] |
| refs | column: "refs", kind: reference, shape: array, fact: \[Fact, Abstraction, Perspective], abstraction: \[Fact, Abstraction, Perspective], perspective: \[Fact, Abstraction, Perspective] |
| goalRefs | column: "goal\_refs", kind: reference, shape: array, fact: \[Goal], abstraction: \[Goal], perspective: \[Goal] |
| guidedBy | column: "guided\_by", kind: reference, shape: array, fact: \[], abstraction: \[], perspective: \[Goal] |
| reads | column: "reads", kind: read, shape: array, fact: \[Fact, Abstraction, Perspective], abstraction: \[Fact, Abstraction, Perspective], perspective: \[Fact, Abstraction, Perspective] |
| forkedFrom | column: "forked\_from", kind: reference, shape: scalar, fact: \[Fact, Abstraction, Perspective], abstraction: \[Fact, Abstraction, Perspective], perspective: \[Fact, Abstraction, Perspective] |

- pin field: Each pin field's role, storage shape and admitted target kinds.

| live | forgotten | erased | project target |
| --- | --- | --- | --- |
| yes | yes | yes | visible |
| yes | yes | no | visible |
| yes | no | yes | visible |
| yes | no | no | visible |
| no | yes | yes | forgotten |
| no | yes | no | forgotten |
| no | no | yes | erased |
| no | no | no | redacted |

- project target: Live wins over readable forgotten or erased witnesses, and other targets are redacted.

| target projection | named | retracted ground |
| --- | --- | --- |
| visible | yes | none |
| forgotten | yes | forgottenId |
| erased | no | erasedCount |
| redacted | no | none |

- named: A page cursor names a target only where its reader reads it, or would were it not forgotten, or where the request named it: an erased or redacted target ends no page that leaves edges for the next.
- retracted ground: Classify a direct ground target projection for retracted-grounds reporting: forgotten grounds are named, erased grounds are counted without identities, and live or redacted grounds are omitted.

| entity kind | derived memory kind |
| --- | --- |
| Fact | no |
| Abstraction | yes |
| Perspective | yes |
| Goal | no |

- derived memory kind: Only derived Memory layers (Abstractions and Perspectives) carry direct grounding debt; Facts and Goals do not.

| neighbor edges | neighbor edge scope |
| --- | --- |
| none | — |
| structural | structural |
| all | all |

- neighbor edge scope: The edge scope a neighbor-edges setting requests, or none when disabled.

| edge scope | pin kind | edge scope includes |
| --- | --- | --- |
| structural | origin | yes |
| structural | reference | yes |
| structural | read | no |
| all | origin | yes |
| all | reference | yes |
| all | read | yes |

- edge scope includes: Whether an edge scope includes a pin kind.

| edge scope | provenance | local ancestor kinds |
| --- | --- | --- |
| structural | undeclared | \[origin] |
| structural | originEdges | \[origin] |
| structural | payloadOnly | \[reference] |
| structural | none | \[] |
| all | undeclared | \[origin, read] |
| all | originEdges | \[origin, read] |
| all | payloadOnly | \[reference, read] |
| all | none | \[read] |

- local ancestor kinds: Local ancestor pin kinds by edge scope and schema provenance.

| edge scope | local descendant kinds |
| --- | --- |
| structural | \[origin] |
| all | \[origin, read] |

- local descendant kinds: Local descendant pin kinds by edge scope.

| origin | reference | fork anchor | keep read pin |
| --- | --- | --- | --- |
| yes | yes | yes | no |
| yes | yes | no | no |
| yes | no | yes | no |
| yes | no | no | no |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | yes |

- keep read pin: Read pins yield to an origin, reference or fork anchor to the same target.

| admission | pin admission witness |
| --- | --- |
| fresh | liveReadableTarget |
| forkRevision | capturedSourcePin |
| schemaEvolution | capturedSourcePin |
| forkCopy | capturedSourcePin |

- pin admission witness: Fresh pins require a live readable target, while a retained pin requires an exact captured source pin.

| read set policy | live readable in space | admit local read |
| --- | --- | --- |
| strict | yes | keep |
| strict | no | refuse |
| replay | yes | keep |
| replay | no | omit |

- admit local read: A write keeps live readable local pins. Replay alone can omit an unavailable local pin.

| source state | live readable target |
| --- | --- |
| liveReadable | yes |
| forgotten | no |
| erased | no |
| unreadable | no |
| unknown | no |

- live readable target: Whether the state is the witness a fresh pin needs (`pinAdmissionWitness .fresh`).

| source binding | source state | admit source |
| --- | --- | --- |
| declared | liveReadable | keep |
| declared | forgotten | refuse |
| declared | erased | refuse |
| declared | unreadable | refuse |
| declared | unknown | refuse |
| certified (strict) | liveReadable | keep |
| certified (strict) | forgotten | refuse |
| certified (strict) | erased | refuse |
| certified (strict) | unreadable | refuse |
| certified (strict) | unknown | refuse |
| certified (replay) | liveReadable | keep |
| certified (replay) | forgotten | omit |
| certified (replay) | erased | omit |
| certified (replay) | unreadable | omit |
| certified (replay) | unknown | omit |

- admit source: The `.fresh` case of `pinAdmissionWitness`, per binding: a declared source without the witness refuses the write, and a certified read is admitted as `admitLocalRead` admits it.

✓ **retracted ground omits live and redacted**: Live and redacted grounds carry no retraction report.

`Proxiima.Edges.retractedGround Proxiima.Edges.TargetProjection.visible = Proxiima.Edges.RetractedGround.none ∧ Proxiima.Edges.retractedGround Proxiima.Edges.TargetProjection.redacted = Proxiima.Edges.RetractedGround.none`

✓ **structural excludes read**: A structural graph read excludes session read pins.

`Proxiima.Edges.edgeScopeIncludes Proxiima.Edges.EdgeScope.structural Proxiima.Edges.PinKind.read = false`

✓ **structural ancestors exclude read**: Structural ancestor traversal follows only authored origin or reference pins.

`∀ (p : Proxiima.Edges.Provenance), Proxiima.Edges.localAncestorKinds Proxiima.Edges.EdgeScope.structural p = [Proxiima.Edges.PinKind.origin] ∨ Proxiima.Edges.localAncestorKinds Proxiima.Edges.EdgeScope.structural p = [Proxiima.Edges.PinKind.reference] ∨ Proxiima.Edges.localAncestorKinds Proxiima.Edges.EdgeScope.structural p = []`

✓ **structural descendants exclude read**: Structural descendant traversal follows only authored origin pins.

`Proxiima.Edges.localDescendantKinds Proxiima.Edges.EdgeScope.structural = [Proxiima.Edges.PinKind.origin]`

✓ **a named source is kept on the fresh witness**: A named source is kept exactly when the fresh pin's witness holds, and a certified read follows `admitLocalRead`: `admitSource` is no second rule.

`∀ (binding : Proxiima.Edges.SourceBinding) (state : Proxiima.Edges.SourceState) (policy : Proxiima.Edges.ReadSetPolicy), Proxiima.Edges.pinAdmissionWitness Proxiima.Edges.Admission.fresh = Proxiima.Edges.AdmissionWitness.liveReadableTarget ∧ (Proxiima.Edges.admitSource binding state = Proxiima.Edges.LocalReadAdmission.keep ↔ state.liveReadableTarget = true) ∧ Proxiima.Edges.admitSource (Proxiima.Edges.SourceBinding.certified policy) state = Proxiima.Edges.admitLocalRead policy state.liveReadableTarget`

✓ **declared unreadable source is refused**: A declared source its writer cannot read is refused, not kept as an opaque pointer.

`Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.unreadable = Proxiima.Edges.LocalReadAdmission.refuse`

✓ **only a replayed read is omitted**: Only a replayed read set leaves a source out; every other unavailable source refuses the write.

`∀ (binding : Proxiima.Edges.SourceBinding) (state : Proxiima.Edges.SourceState), Proxiima.Edges.admitSource binding state = Proxiima.Edges.LocalReadAdmission.omit → binding = Proxiima.Edges.SourceBinding.certified Proxiima.Edges.ReadSetPolicy.replay`

✓ **refusal discloses no existence**: A refused source does not tell a memory that does not exist from one its writer may not read, one that was erased or one that was forgotten: all four get one admission. That they get one answer, naming the handle, is checked by the source-refusal matrix against the tools.

`Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.unknown = Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.unreadable ∧ Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.unknown = Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.erased ∧ Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.unknown = Proxiima.Edges.admitSource Proxiima.Edges.SourceBinding.declared Proxiima.Edges.SourceState.forgotten`

## Embeddings

**Vector storage part**: Parts of the selected vector storage lane.

- heads
- pgvector
- localVectors

**Query wording**: Instruction source for a search query.

- named
- default
- original

**Route**: An owner route has zero, one or two bindings with different spaces.

- absent
- current
- nextOnly
- moving

**Route position**: A position in the owner route.

- current
- next

**Route use**: Entry points that resolve the data owner's embedding route.

- write
- drain
- search
- reconcile
- reconcileOwner
- purge

**Route failure**: What the engine does when the owner route lookup refuses.

- refuse
- release
- lexical
- skip

**Provider config**: Embedding configuration outcomes for the canonical host.

- disabled
- enabled
- refuse

**Route source**: Where the canonical host takes each Owner's embedding route from.

- settings: The single-model settings, as `providerConfig` reads them.
- router
- refuse

**Admission phase**: The phases of admitting ordinary embedding work.

- resolveRoute
- enqueueWithWrite
- commit
- drain

**Schema eligibility**: The closed embedding eligibility state of a schema ID.

- unknown
- everyLayerDeclines
- aLayerEmbeds

**Provider call**: Kinds of calls to the embedding provider.

- indexing
- query

**Client state**: The client gate state observed at dispatch.

- ready
- backingOff
- paused

**Provider result**: The final outcome of a provider call that the drain may receive, or a call the backed-off client withheld.

- success
- inputRefused
- transient
- configuration
- withheld

**Drain action**: Actions following a provider result at the drain, for the claims its call was for.

- publish
- isolate
- defer
- release

**Vector validation**: Validation result from a managed client response.

- accepted
- widthFault
- invalidComponent

**Claim release**: Outcomes of fenced release after an aborted drain.

- settled
- alreadyFencedOut
- storageFailure

**Claim recovery**: How outstanding claims cease to belong to a returned drain.

- settled
- leaseExpiry

**Job state**: Stored states of a durable job.

- pending
- processing
- failed
- failedPermanent

**Claim availability**: The routing or lock state of a candidate in the claim queue.

- available
- locked
- ownerExcluded
- spaceBlocked

**Backlog group**: The two status groups in an owner's backlog read.

- queued
- failed

**Claim event**: Events on a token-fenced processing claim; the newest memory's pending jobs are claimed first, and a deferral queues the job behind all others that wait.

- renew
- finish
- retryableFailure
- permanentFailure
- release
- defer
- expire

**Reconcile job**: Whether a reconcile target already has a job.

- absent
- pending
- processing
- failed
- failedPermanent

**Candidate metadata**: Metadata examined by the missing-embedding read and reconcile before text resolution.

- liveHead
- allowedSchema
- requestedSpace

**Chunk write**: The durable write steps for a completed embedding version.

- settleFencedClaim
- lockHead
- appendOrderedChunks
- advanceHead
- deleteEarlierVersions

**Host write**: The order of host-index publication for an embedding key.

- writeIntent
- pushVersion
- commitHead

**Put delivery**: What the index reported about one entry of a failed put batch.

- uncertain: The index may have written the entry.
- unsent: The index proved it never dispatched the entry.

**Intent row**: What failure cleanup finds on the entry's intent row.

- unlocked: The row still carries this publication's generation, and cleanup locked it without waiting.
- heldOrSuperseded: Another transaction holds the row, or a newer publication took it over.
- invalidated: No row carries this publication's generation or a newer one: a purge or a drain settled the key.

**Failed put step**: The cleanup step for one entry of a failed put batch.

- oweDelete: Owe a delete now, so the drain removes a partial write without waiting for the lease.
- restorePrior: Give the key back the debt it carried before this publication staged its intent.
- leaveToLease: Leave the intent to its holder; it stays owed as a delete once its lease lapses.
- recordUnsent: Record the unsent intent durably for the drain or the next publication to restore.
- keepSettled: Keep the debt that settled the key, and record nothing.

**Index debt**: The settled debt a host-index key can owe.

- delete
- owner
- head

**Unsent prior**: The debt an unsent key carried before its publication staged an intent, after its unsent predecessors are walked.

- absent
- live: An earlier publication's intent whose outcome no unsent record resolves.
- settled

**Unsent restore**: What restoring an unsent key's prior debt leaves on the key.

- drop: No debt: the key is as it was before the publication.
- owe
- restoreLive: The live predecessor's intent returns with a fresh lease.

**Index repair**: Stages of repairing a host-index key during reconciliation.

- comparePages
- lockKey
- compareCurrentHead
- repair

**Space role**: The presence of a stored space on the current owner route.

- current
- next
- unrouted

**At revision**: What a model-move call (fence, reconcile, coverage, purge) at a named route revision does.

- acts
- routeMoved: Nothing is written: the route moved past the named revision.
- stale: Refused: the router answered below the named revision, a lagging replica.

**Answered**: The revision the router answers, against the one a call names.

- below
- at
- above

**Write route**: The route a write is read through, against the Owner's durable minimum revision.

- namesNothing: No space and no revision, such as a router's answer while its provider is off.
- meetsMinimum
- lagsMinimum

**Routed write**: What a write stores.

- storedWithJobs
- storedWithoutJobs: The memory or Goal is stored and searchable by words; the catch-up embeds its current version once a route names a space.
- refused

**Catch up pass**: What an Owner's route and reconcile leave the drain's catch-up of it.

- namesNothing: The route names no space: the host's catch-up queues the current version once a route names one again.
- queuedAll: The reconcile queued every memory and Goal the route's spaces lack.
- moreLeft: The reconcile reached its limit with more left.
- routeMoved: The route moved under the reconcile, which wrote nothing, or names no space below the durable minimum, a lagging answer.

**Transfer step**: Transfer drops non-destination coverage before queueing for the destination live head.

- dropOutsideDestination
- queueDestinationHead

**Recall leg**: The two methods compared by the owner-and-space stratified recall canary.

- exact
- approximate

**Worker pass**: Startup passes that precede the idle/poll cycle.

- reconcile
- gatedDrain

**Failure status**: The provider responses that distinguish input and configuration failures.

- http400
- http401
- http403
- http404
- http413
- http422
- other

**Status reading**: How a call reads a refusing status: as a provider result, or by one sentinel probe.

- result
- probe

**Probe answer**: What a one-character sentinel input answered after an indexing call drew HTTP 400.

- vector
- http400
- http401
- http403
- http404
- other

**request seconds** = 120: Request timeout in seconds when the host leaves it unset.

**request seconds max** = 3600: Longest request timeout in seconds.

**query seconds max** = 10: Longest wait in seconds of a search for the vector of its words. A person waits for the answer, and a search by words needs none. A shorter request timeout of the host still counts.

**batch size** = 32: Texts per provider batch when the host leaves it unset.

**batch size max** = 1024: Maximum texts per provider batch.

**drain concurrency** = 1: Batches a drain pass sends at once, each its Owners' claims at once, when the host leaves it unset.

**drain concurrency max** = 64: Maximum batches a drain pass sends at once.

**idle seconds** = 5: First idle poll interval in seconds when the host leaves it unset.

**idle seconds max** = 3600: Largest configured first idle poll interval in seconds.

**idle backoff seconds** = 60: Idle poll backoff ceiling in seconds.

**stale claim seconds** = 900: Stale claim timeout in seconds when the host leaves it unset.

**stale claim seconds max** = 86400: Largest stale claim timeout in seconds.

**heartbeat divisor** = 3: Divide the stale claim interval by this number for heartbeat and reclaim throttling.

**diagnostics max** = 256: Largest number of memory IDs in a diagnostics request.

**reconcile default limit** = 50000: Default candidate budget for startup and engine reconciliation.

**reconcile page size** = 2000: Page cardinality and downstream probes per head relation in one reconcile or host-index sweep page.

**reconcile owner page size** = 1000: Number of owners routed per reconcile owner page, and owners whose stale claims one reclaim transaction of a pass over every owner locks and resets.

**startup reconcile seconds** = 10: Wall-clock ceiling in seconds for the embedding worker's best-effort startup reconcile before entering the gated drain loop.

**blocked route refresh batch** = 16: Maximum blocked owners whose routes one drain pass refreshes concurrently.

**blocked route refresh seconds** = 2: Wall-clock ceiling in seconds for refreshing blocked owner routes in one drain pass.

**passage chars** = 300: Characters of one passage. A text is embedded passage by passage, so that one matter of a long text is found like a text of its own.

**input cap min** = 4095: Minimum client character cap: room for a query with its instruction, which is longer than any passage.

**input cap default** = 16384: Character cap for the canonical host when the input ceiling is unset.

**default width** = 1024: The vector width when the canonical host leaves it unset.

**default matryoshka** = no: Nested-prefix requests are off by default in the canonical host.

**default slot** = "default": Default embedding slot.

**recall sample cap** = 32: Maximum sampled chunks in an owner and embedding-space canary stratum.

**recall neighbors** = 10: Neighbors compared by the recall canary.

**error body prefix bytes** = 512: Maximum prefix bytes collected for a provider error diagnostic.

**pgvector minimum** = \[0, 8, 0]: Minimum pgvector version accepted by the PostgreSQL vector lane.

**width384** = 384: Component count for the 384-wide lane.

**width768** = 768: Component count for the 768-wide lane.

**width1024** = 1024: Component count for the 1024-wide lane.

**width1536** = 1536: Component count for the 1536-wide lane.

**width2048** = 2048: Component count for the 2048-wide lane.

**width3072** = 3072: Component count for the 3072-wide lane.

**indexed widths** = \[384, 768, 1024, 1536, 2048, 3072]: Widths by component count, in ascending order.

**query placeholder** = "{query}": The placeholder required and substituted by a query instruction.

**query newline escape** = "\\\\n": The environment sequence expanded to a newline in the query template.

**route seconds max** = 10: Longest wait in seconds of a router client for an Owner's route. A search, and a write, wait for the answer. A shorter request timeout of the client still counts.

**route cache seconds** = 10: Seconds a router client reuses an Owner's route before it asks the router again.

**route cache owners** = 4096: Owners whose routes one router client keeps at once.

**route body bytes** = 65536: Largest route answer in bytes a router client reads.

**admission order** = \[resolveRoute, enqueueWithWrite, commit, drain]: Admission queues routed work in its transaction, and provider work follows commit. Every Memory version of an embeddable schema and every Goal version is admitted this way.

**candidate metadata** = \[liveHead, allowedSchema, requestedSpace]: Metadata used to select candidate heads. A Goal version is a candidate as a Memory version is: the current version of each series.

**publish chunks** = \[settleFencedClaim, lockHead, appendOrderedChunks, advanceHead, deleteEarlierVersions]: Publish ordered chunks, advance the head and delete the vectors it moved past in the same transaction as fenced completion.

**host publication** = \[writeIntent, pushVersion, commitHead]: Durable delete intent with a monotonic generation commits before pushing to the host index, and the head commits only if that intent still owns the key.

**host index keys per call** = 500: Keys in one host-index call, so a call's body stays small however many heads one transaction changed.

**debt lease seconds** = 60: Seconds a publish intent or a debt drain claim holds its lease before a drain may reclaim it.

**debt lease renew seconds** = 20: Seconds between lease renewals of a live publication or debt drain.

**debt scan min page** = 64: Smallest keyset page one debt drain or unsent-intent reconcile scans.

**sweep repairs per transaction** = 50: Suspect keys one host-index sweep repairs per transaction.

**index repair** = \[comparePages, lockKey, compareCurrentHead, repair]: A page difference authorizes repair only after the key lock and a fresh head comparison.

**transfer coverage** = \[dropOutsideDestination, queueDestinationHead]: The in-transaction steps that move embedding coverage with a series.

**recall comparison** = \[exact, approximate]: Compare exact and approximate chunk neighbors.

**worker start** = \[reconcile, gatedDrain]: Startup reconciles before the first gated claim. A transaction PostgreSQL has not confirmed settled leaves its backend, named by `pg_backend_pid()` and `backend_start`, possibly holding locks; the worker ends that backend with `pg_terminate_backend` and probes `pg_stat_activity`, with backoff, until no row names it. Only that absence settles it: not a later pass, a stop, a failed probe or a pass over other Owners. Neither the drain nor quiescence proceeds before then, and a pass whose work did not settle runs again, with backoff. Each pass resumes each Owner's sweep where the process's earlier passes settled every candidate, and a sweep that reaches the end starts again at the first memory or Goal, which share one key order; a restart starts there too.

| vector lane | vector storage parts |
| --- | --- |
| local | \[heads, pgvector, localVectors] |
| hostIndex | \[heads] |

- vector storage parts: Both lanes keep heads, and the PostgreSQL lane also installs pgvector and stores vectors locally.

| named | has default | query wording |
| --- | --- | --- |
| yes | yes | named |
| yes | no | named |
| no | yes | default |
| no | no | original |

- query wording: A search takes its named instruction, then the default, then the original query.

| route | write spaces | search space |
| --- | --- | --- |
| absent | \[] | — |
| current | \[current] | current |
| nextOnly | \[next] | — |
| moving | \[current, next] | current |

- write spaces: Queue each admission in current-then-next order where those spaces exist.
- search space: Search uses the current owner binding while the next space fills.

| route use | route failure |
| --- | --- |
| write | refuse |
| drain | release |
| search | lexical |
| reconcile | skip |
| reconcileOwner | refuse |
| purge | refuse |

- route failure: Route failures refuse writes, single-owner reconcile, and purge; yield lexical search; and release or skip sweep work.

| endpoint | model | override set | provider config |
| --- | --- | --- | --- |
| yes | yes | yes | enabled |
| yes | yes | no | enabled |
| yes | no | yes | refuse |
| yes | no | no | refuse |
| no | yes | yes | refuse |
| no | yes | no | refuse |
| no | no | yes | refuse |
| no | no | no | disabled |

- provider config: Both endpoint and model enable embeddings, and a partial configuration refuses startup.

| router url | single model setting | route source |
| --- | --- | --- |
| yes | yes | refuse |
| yes | no | router |
| no | yes | settings |
| no | no | settings |

- route source: A router URL routes every Owner, and a single-model setting beside it refuses startup.

| current | next | route of targets |
| --- | --- | --- |
| yes | yes | moving |
| yes | no | current |
| no | yes | nextOnly |
| no | no | absent |

- route of targets: The owner route a router answer names by the targets it carries.

| schema eligibility | schema embeddable |
| --- | --- |
| unknown | yes |
| everyLayerDeclines | no |
| aLayerEmbeds | yes |

- schema embeddable: A memory's schema ID is excluded only when every memory layer registered under it declines embeddings. No Goal is excluded: core embeds each Goal version from its title and text, whatever the payload schema declares.

| client state | provider call | admit call |
| --- | --- | --- |
| ready | indexing | yes |
| ready | query | yes |
| backingOff | indexing | no |
| backingOff | query | yes |
| paused | indexing | no |
| paused | query | no |

- admit call: Queries bypass transient indexing backoff, while configuration pauses block both call kinds.

| provider result | drain action |
| --- | --- |
| success | publish |
| inputRefused | isolate |
| transient | defer |
| configuration | release |
| withheld | release |

- drain action: Publish vectors, send the texts of a refused request one by one, defer what the provider failed, and release what it never saw or cannot serve.

| width matches | finite | validate vector |
| --- | --- | --- |
| yes | yes | accepted |
| yes | no | invalidComponent |
| no | yes | widthFault |
| no | no | widthFault |

- validate vector: A wrong width pauses the managed binding, and nonfinite components at the expected width are retryable.

| claim release | claim recovery |
| --- | --- |
| settled | settled |
| alreadyFencedOut | settled |
| storageFailure | leaseExpiry |

- claim recovery: An aborted drain attempts fenced release and falls back to lease expiry if release fails.

| job state | claim availability | claim eligible |
| --- | --- | --- |
| pending | available | yes |
| pending | locked | no |
| pending | ownerExcluded | no |
| pending | spaceBlocked | no |
| processing | available | no |
| processing | locked | no |
| processing | ownerExcluded | no |
| processing | spaceBlocked | no |
| failed | available | no |
| failed | locked | no |
| failed | ownerExcluded | no |
| failed | spaceBlocked | no |
| failedPermanent | available | no |
| failedPermanent | locked | no |
| failedPermanent | ownerExcluded | no |
| failedPermanent | spaceBlocked | no |

- claim eligible: Claim only pending rows whose locks and owner-space bindings permit work.

| job state | backlog group | diagnostic claim age | transfer job |
| --- | --- | --- | --- |
| pending | queued | no | pending |
| processing | queued | yes | pending |
| failed | failed | no | failed |
| failedPermanent | failed | no | failedPermanent |

- backlog group: The backlog groups pending and processing, and both kinds of failure.
- diagnostic claim age: Only processing diagnostics expose claim age.
- transfer job: Changing a job's Owner ends its claim in the same transaction, clearing its token and claim time without changing its queue position or error.

| claim event | settle claim |
| --- | --- |
| renew | processing |
| finish | — |
| retryableFailure | failed |
| permanentFailure | failedPermanent |
| release | pending |
| defer | pending |
| expire | pending |

- settle claim: When its fence matches, a claim can renew, disappear, fail or return to pending.

| reconcile job | reconcile job |
| --- | --- |
| absent | yes |
| pending | no |
| processing | no |
| failed | yes |
| failedPermanent | no |

- reconcile job: Missing coverage can open a job or reopen a retryable failure.

| put delivery | intent row | failed put step |
| --- | --- | --- |
| uncertain | unlocked | oweDelete |
| uncertain | heldOrSuperseded | leaveToLease |
| uncertain | invalidated | keepSettled |
| unsent | unlocked | restorePrior |
| unsent | heldOrSuperseded | recordUnsent |
| unsent | invalidated | keepSettled |

- failed put step: An uncertain entry owes a delete and an unsent one restores its prior debt; a held row is left to its lease or recorded as unsent; an invalidated intent keeps the debt that settled it.

| owner moved | head flipped | unsent prior | unsent restore |
| --- | --- | --- | --- |
| yes | yes | absent | owe (owner) |
| yes | yes | live | restoreLive |
| yes | yes | settled (delete) | owe (delete) |
| yes | yes | settled (owner) | owe (owner) |
| yes | yes | settled (head) | owe (owner) |
| yes | no | absent | owe (owner) |
| yes | no | live | restoreLive |
| yes | no | settled (delete) | owe (delete) |
| yes | no | settled (owner) | owe (owner) |
| yes | no | settled (head) | owe (owner) |
| no | yes | absent | owe (head) |
| no | yes | live | restoreLive |
| no | yes | settled (delete) | owe (delete) |
| no | yes | settled (owner) | owe (owner) |
| no | yes | settled (head) | owe (head) |
| no | no | absent | drop |
| no | no | live | restoreLive |
| no | no | settled (delete) | owe (delete) |
| no | no | settled (owner) | owe (owner) |
| no | no | settled (head) | owe (head) |

- unsent restore: A pending delete is never weakened, an owner move outranks a head flip, and either one turns a dropped intent into debt.

| space role | job state | purge job |
| --- | --- | --- |
| current | pending | no |
| current | processing | no |
| current | failed | no |
| current | failedPermanent | no |
| next | pending | no |
| next | processing | no |
| next | failed | no |
| next | failedPermanent | no |
| unrouted | pending | yes |
| unrouted | processing | no |
| unrouted | failed | yes |
| unrouted | failedPermanent | yes |

- purge job: Purge removes only unrouted residue and leaves processing jobs to settle.

| answered | minimum above | exact revision |
| --- | --- | --- |
| below | yes | stale |
| below | no | stale |
| at | yes | routeMoved |
| at | no | acts |
| above | yes | routeMoved |
| above | no | routeMoved |

- exact revision: Each transaction of a call commits only while the router answers its revision and the durable minimum, read under the route revision lock in that transaction, is not above it; a fence records no minimum above the revision it was asked for.

| write route | stored without route |
| --- | --- |
| namesNothing | storedWithoutJobs |
| meetsMinimum | storedWithJobs |
| lagsMinimum | refused |

- stored without route: An ingest through a route that names nothing never refuses the memory or the Goal.

| catch up pass | recorded since | catch up owed |
| --- | --- | --- |
| namesNothing | yes | yes |
| namesNothing | no | no |
| queuedAll | yes | yes |
| queuedAll | no | no |
| moreLeft | yes | yes |
| moreLeft | no | yes |
| routeMoved | yes | yes |
| routeMoved | no | yes |

- catch up owed: Whether an Owner still owes a catch-up after a drain's pass. A write whose route names no space records a catch-up in its own transaction when its engine has a router, which no host without one ever drains; the drain clears the records it read only once nothing is left for them, and a record written after its read stays.

| provider call | failure status | provider failure |
| --- | --- | --- |
| indexing | http400 | probe |
| indexing | http401 | result (configuration) |
| indexing | http403 | result (configuration) |
| indexing | http404 | result (configuration) |
| indexing | http413 | result (inputRefused) |
| indexing | http422 | result (inputRefused) |
| indexing | other | result (transient) |
| query | http400 | result (transient) |
| query | http401 | result (configuration) |
| query | http403 | result (configuration) |
| query | http404 | result (configuration) |
| query | http413 | result (inputRefused) |
| query | http422 | result (inputRefused) |
| query | other | result (transient) |

- provider failure: Classify the HTTP status independently of its body; an indexing call reads its HTTP 400 by a probe.

| probe answer | bad request probe |
| --- | --- |
| vector | inputRefused |
| http400 | configuration |
| http401 | configuration |
| http403 | configuration |
| http404 | configuration |
| other | transient |

- bad request probe: A sentinel that embeds proves an input refusal, a refused sentinel a configuration fault; anything else is transient.

✓ **an invalidated intent keeps its settled debt**: A failed put never restores or records an intent a purge or a drain already settled.

`∀ (delivery : Proxiima.Embeddings.PutDelivery), Proxiima.Embeddings.failedPutStep delivery Proxiima.Embeddings.IntentRow.invalidated = Proxiima.Embeddings.FailedPutStep.keepSettled`

✓ **an owner move survives an unsent restore**: An owner move during a failed put is never restored as no debt or as a head update.

`∀ (headFlipped : Bool) (prior : Proxiima.Embeddings.UnsentPrior), Proxiima.Embeddings.unsentRestore true headFlipped prior ≠ Proxiima.Embeddings.UnsentRestore.drop ∧ Proxiima.Embeddings.unsentRestore true headFlipped prior ≠ Proxiima.Embeddings.UnsentRestore.owe Proxiima.Embeddings.IndexDebt.head`

✓ **acts only at its revision**: A call acts at no revision but its own.

`∀ (answered : Proxiima.Embeddings.Answered) (minimumAbove : Bool), Proxiima.Embeddings.exactRevision answered minimumAbove = Proxiima.Embeddings.AtRevision.acts → answered = Proxiima.Embeddings.Answered.at ∧ minimumAbove = false`

✓ **nothing written after a publication**: A host publishes each newer route revision by raising the Owner's durable minimum to it under the route revision lock, in the transaction that writes it, and a purge or reconcile reads that minimum under the same lock in its one transaction: a publication that came first is above the call's revision, so the call writes nothing, and one that comes second waits until the call's transaction ended.

`Proxiima.Embeddings.exactRevision Proxiima.Embeddings.Answered.at true = Proxiima.Embeddings.AtRevision.routeMoved`

✓ **a write recorded since keeps the catch up**: A write recorded after the drain's read keeps the Owner owed.

`∀ (pass : Proxiima.Embeddings.CatchUpPass), Proxiima.Embeddings.catchUpOwed pass true = true`

## Erased conversations

**Own clock**: A process's own clock against the id it has to pass. Each process makes its ids from its own clock, and one process follows another in a home.

- ahead
- atOrBehind

**Stands**: Where a message's id stands against the id made at the yes. An erase takes exactly the messages below, also when it is repeated after a restore.

- above: The message stays.
- below: The message goes.

**Made from**: What an id is made from.

- itsClockAlone: The clock of the process that makes it, and nothing else.
- theStoreAsItsFloor: That clock, and at least one above an id read from the store under the owner's fence.

**Id against clock**: Where the time inside `until_t` stands against the database clock at the yes. Another process whose clock ran fast can put the store's highest id ahead of real time, pulling `until_t` ahead with it.

- atOrBehind: `until_t`'s embedded time is at or behind the database clock.
- ahead: `until_t`'s embedded time ran ahead of the database clock because an earlier writer's clock was fast.

**Yes clock**: Which clock judges whether a new message in an erased conversation was said before the yes (`said_at < said_until`).

- timeInTheId: The time embedded inside `until_t`.
- theStoresClock: The database's `clock_timestamp()` recorded beside `until_t` in `said_until`.

**Arrives**: What a store knows of a message that arrives.

- newInAConversationNeverErased: No conversation of this id was erased in this space, and its key is new.
- storedAlready: Its key stands beside a stored message.
- underAnErasedMessagesKey: Its key is one of an erased message, whatever conversation it now names: a copy that a fork carries has the key of its original.
- saidBeforeTheYes: Its key is new, its conversation was erased, and it was said before the yes: older days sent later, a batch that came too late, or the same words under another key.
- saidAfterTheYes: Its key is new, its conversation was erased, and it was said after the yes.
- withNoTimeInAnErasedConversation: Its key is new, its conversation was erased, and its tool gives no time.

**Answered**: What the store does with a message that arrives.

- stored
- asStoredBefore
- erased: A word of its own for this one message (`{"erased": true}` without a handle); the rest of its batch is stored.

**Kept**: What the store keeps of an erase for as long as the space exists.

- itsKeysAndTheYes: The digest of each erased message's request key, and one row for the conversation with the id and store clock time made at the yes. No words, no title.
- itsKeysAlone: Its keys alone: a message that had not arrived has none, so older days sent later would bring the conversation back.
- thatItIsClosed: That the conversation is closed: its person could never take it up again.
- nothing

**Bound side**: Where an id stands against the erase bound of one conversation (`until`).

- belowBound
- fromBoundOn

**Turn against bound**: Where the stored turn of a sentence carrying this conversation's id stands against the erase bound, if a turn is recorded on the original row.

- noTurn: No turn is recorded yet; only `noted_in` exists.
- belowBound: The turn's id is below the bound.
- fromBoundOn: The turn's id is at or above the bound.

**id of the yes** = theStoreAsItsFloor: The id made at the yes stands above the highest one the store holds. The owner's fence is taken exclusively first, so no write is under way.

**id of a later message** = theStoreAsItsFloor: A later message of an erased conversation gets an id above the one of its yes, which the write reads with the conversation's row after taking the owner's fence.

**before the yes is judged by** = theStoresClock: "Said before the yes" is judged against the database clock recorded in `said_until`, never against the time inside `until_t`.

| made from | own clock | stands against the earlier |
| --- | --- | --- |
| itsClockAlone | ahead | above |
| itsClockAlone | atOrBehind | below |
| theStoreAsItsFloor | ahead | above |
| theStoreAsItsFloor | atOrBehind | above |

- stands against the earlier: Where an id made after another stands against that one.

| arrives | answers |
| --- | --- |
| newInAConversationNeverErased | stored |
| storedAlready | asStoredBefore |
| underAnErasedMessagesKey | erased |
| saidBeforeTheYes | erased |
| saidAfterTheYes | stored |
| withNoTimeInAnErasedConversation | stored |

- answers: An erased message is never stored again, and a conversation its person goes on with is stored from there. A message without a time is stored: refusing it would close such a conversation for good.

| yes clock | id against clock | after yes judged by |
| --- | --- | --- |
| timeInTheId | atOrBehind | stored |
| timeInTheId | ahead | erased |
| theStoresClock | atOrBehind | stored |
| theStoresClock | ahead | stored |

- after yes judged by: Whether a new message genuinely said right after the yes is stored or wrongly refused as pre-yes.

| erase cause | kept of an erase |
| --- | --- |
| aged | nothing |
| personDeleted (leave) | itsKeysAndTheYes |
| personDeleted (takeBack) | itsKeysAndTheYes |

- kept of an erase: Aged turns leave no trace: their person may choose a longer time and send them again, and one sent again before that goes with the next sweep.

| turn against bound | bound side | earlier against bound |
| --- | --- | --- |
| noTurn | belowBound | belowBound |
| noTurn | fromBoundOn | fromBoundOn |
| belowBound | belowBound | belowBound |
| belowBound | fromBoundOn | belowBound |
| fromBoundOn | belowBound | belowBound |
| fromBoundOn | fromBoundOn | fromBoundOn |

- earlier against bound: For "one conversation, below this id", a sentence carrying this conversation's id is judged by the id with which its words first belonged to the conversation: the earlier of its stored turn's id and the memory id in which it was first noted with that conversation's id (`LEAST(turn, noted_in)`), or `noted_in` alone while `turn` is empty. A correction leaves `noted_in` unchanged, and a later proof sets only `turn` without changing `noted_in`.

✓ **what is stored after the yes stays**: A message stored after the yes stays, however slow the clock of the process that stored it.

`∀ (clock : Proxiima.Erased.OwnClock), Proxiima.Erased.standsAgainstTheEarlier Proxiima.Erased.idOfALaterMessage clock = Proxiima.Erased.Stands.above`

✓ **the yes passes what was stored before**: The id of the yes passes every message stored before it, however slow the clock of the process that makes it, so each of them goes.

`∀ (clock : Proxiima.Erased.OwnClock), Proxiima.Erased.standsAgainstTheEarlier Proxiima.Erased.idOfTheYes clock = Proxiima.Erased.Stands.above`

✓ **what was said before the yes stays away**: Nothing that was said and dated before the yes comes back, whether or not it had arrived by then.

`Proxiima.Erased.answers Proxiima.Erased.Arrives.underAnErasedMessagesKey = Proxiima.Erased.Answered.erased ∧ Proxiima.Erased.answers Proxiima.Erased.Arrives.saidBeforeTheYes = Proxiima.Erased.Answered.erased`

✓ **an erased conversation can go on**: An erased conversation is not closed.

`Proxiima.Erased.answers Proxiima.Erased.Arrives.saidAfterTheYes = Proxiima.Erased.Answered.stored ∧ Proxiima.Erased.answers Proxiima.Erased.Arrives.withNoTimeInAnErasedConversation = Proxiima.Erased.Answered.stored`

✓ **no other conversation loses a message**: Only what an erase reached is refused.

`Proxiima.Erased.answers Proxiima.Erased.Arrives.newInAConversationNeverErased = Proxiima.Erased.Answered.stored ∧ Proxiima.Erased.answers Proxiima.Erased.Arrives.storedAlready = Proxiima.Erased.Answered.asStoredBefore`

✓ **a message after the yes is not refused by a fast id**: A message genuinely said right after the yes is stored even when `until_t` ran ahead of the database clock.

`∀ (idClock : Proxiima.Erased.IdAgainstClock), Proxiima.Erased.afterYesJudgedBy Proxiima.Erased.beforeTheYesIsJudgedBy idClock = Proxiima.Erased.Answered.stored`

✓ **only a persons erase is remembered**: What a person erased is remembered whole, and what aged is not remembered.

`∀ (cause : Proxiima.ErasureExport.EraseCause), (Proxiima.Erased.keptOfAnErase cause = Proxiima.Erased.Kept.itsKeysAndTheYes ↔ cause ≠ Proxiima.ErasureExport.EraseCause.aged) ∧ (Proxiima.Erased.keptOfAnErase cause = Proxiima.Erased.Kept.nothing ↔ cause = Proxiima.ErasureExport.EraseCause.aged)`

✓ **late proof moves no sentence**: Being proven later moves no sentence into or out of a deletion: a turn stored after the sentence was noted stands at or after `notedIn`.

`∀ (notedIn : Proxiima.Erased.BoundSide) (laterTurn : Proxiima.Erased.TurnAgainstBound), laterTurn ≠ Proxiima.Erased.TurnAgainstBound.noTurn → (notedIn = Proxiima.Erased.BoundSide.fromBoundOn → laterTurn = Proxiima.Erased.TurnAgainstBound.fromBoundOn) → Proxiima.Erased.earlierAgainstBound laterTurn notedIn = Proxiima.Erased.earlierAgainstBound Proxiima.Erased.TurnAgainstBound.noTurn notedIn`

✓ **no sentence outlives its erased turn**: No sentence outlives its erased turn.

`∀ (notedIn : Proxiima.Erased.BoundSide), Proxiima.Erased.earlierAgainstBound Proxiima.Erased.TurnAgainstBound.belowBound notedIn = Proxiima.Erased.BoundSide.belowBound`

✓ **a sentence from the bound on stays**: A sentence whose turn and first noting are both from the bound on stays.

`∀ (turn : Proxiima.Erased.TurnAgainstBound), turn ≠ Proxiima.Erased.TurnAgainstBound.belowBound → Proxiima.Erased.earlierAgainstBound turn Proxiima.Erased.BoundSide.fromBoundOn = Proxiima.Erased.BoundSide.fromBoundOn`

## Erasure and export

**Owner erase evidence**: The evidence that a target owner may be erased.

- personal
- groupForPersonalTarget
- other

**Owner erase admission**: The preconditions storage distinguishes while holding the membership fence.

- allow
- missingDropProof
- notAPerson
- stillLive

**Removed owner step**: What a whole personal owner erase leaves of the person: the removed mark, under the exclusive owner fence. Every other acquisition of the owner fence, shared or exclusive, refuses a marked owner, and so does registering a marked id as an owner of any kind; the erase's own acquisitions alone do not, whole or of one source, so an erase on a removed person answers its admission.

- holdExclusiveFence
- eraseOwnedRows
- markRemoved

**Authority route**: Outcomes of the shared owner-inverse authority route. A System context is `sealed` when this engine's runtime witness sealed it itself; outside core the witness is the only way to a System context, a context sealer's context is not `sealed` here (`Proxiima.Authentication.systemHoldGrants`), and core's own unsealed one only names provenance to hooks.

- delegated
- system
- host

**Authority action**: The action to take before storage admission.

- refuse
- grant
- askHost

**Operation receipt**: How owner erase outcomes reach the host.

- completed
- notFound
- unauthorized
- refused

**Authority rows**: Which authority rows are selected by an erase.

- exactOwner
- erasedSubject

**Bulk scope**: The scope of a bulk inverse. `content` is every memory and goal of one person's own space and the files those memories cite, without the person (`PersonalErase.content`).

- owner
- source
- content

**Selection key**: The fields used to scope explicitly attributable bulk rows.

- owner
- source

**Completion step**: Stages that turn an authorized physical erase into a completed receipt.

- settleHostIndex
- commitDatabaseAndColdDebt
- attemptColdPurge
- reportOutstandingDebt

**Series authority**: The access route of an own-series erase.

- ownerAdmin
- system
- hostState
- goalWork

**Series schema**: Whose Memory schemas a series erase names.

- spiice: A schema the named spiice, other than core, declares.
- conversationTurn: The core schema of recorded conversation turns.
- otherCore: Any other core schema.

**Turn selection**: How a series erase says which conversation turns it means.

- ids: The ids of single turns.
- oneConversation: The turns of one conversation.
- ageKeepingConversations: The turns said before a cutoff, beside a list of the conversations to keep.
- age: The turns before a cutoff, as any schema's series are aged, with no word on what to keep.
- otherValue: The turns that share a value other than their conversation.

**Given words**: What the person wants to become of the words another space was given, when they delete the conversation the words were said in.

- leave: The space keeps what it was given.
- takeBack: The words were taken back first, and the erase refuses while any remain (`Proxiima.Decisions.erasePage`).

**Erase cause**: Why the host erases conversation turns. The host says it with every erase of turns, and nothing is guessed from the selection: a retention row and a person can name the same turns.

- aged: The time the person set for the turns ran out.
- personDeleted: The person deleted what was said.

**Series scope check**: The required parts of scoped erase admission.

- oneOwner
- schemaOpenToRoute
- ownMemorySchemas
- invokingActionIsDeclaredDestructive
- noUnerasableReferences

**Series transaction**: How a scoped inverse handles its exclusive transaction.

- refuse
- runAndKeepForCommit
- runAndRollback

**Selection versions**: The version or versions examined by a selector.

- explicit
- newestIncludingForgotten
- oldestMatchingSidecar
- newestWithDeclaredClock

**Selector**: The supported scoped erase selectors.

- ids
- admittedBefore
- occurredBefore
- sidecarEquals
- declaredBefore
- conversationTurnsBefore

**Age clock**: The selected series age clock.

- admission
- occurrenceOrAdmission
- declared

**Age selector**: The age selections and their effective clocks.

- admittedBefore
- occurredBefore
- declaredBefore
- conversationTurnsBefore

**Closure step**: The steps that close and erase a scoped relational footprint.

- expandWholeSeries
- includeKeyedRestrictReferrers
- orderDependantsBeforeTargets
- lockAndRecheck
- deleteInternalReferenceRows
- deleteVersions

**Page unit**: The indivisible units of a scoped erase page.

- series
- mutuallyReferringSeries

**Blocked seed action**: The actions taken when a seed cannot be included in a page.

- refuse
- returnEarlierPage

**Selection lock**: Acquisition order for a Memory erase selection, using sorted distinct identities at each stage.

- seriesHandle
- versionLifecycle
- admissionRow

**Blob liveness check**: Liveness checks before a cited object becomes cold debt.

- noSurvivingAdmission
- noSurvivingUploadAlias

**Retention operation**: The operations on the owner-and-schema retention row.

- set
- clear
- list
- inventory

**Retention authority**: The witness used by each retention operation.

- ownerEraseAdmin
- readableOwners
- system

**Retention key part**: The identity of one retention policy row.

- owner
- schema

**Remote admission**: A remote retention request must establish forwarded authority, a retention vouch and owner binding.

- forwardedOwner
- signedRetentionVouch
- sameRequestOwner
- cutoffNotFuture

**Removal admission**: A remote erase of a removed person must establish a verified forwarded owner, the removal vouch, the signed drop event and owner binding. The owner need not be registered: a store that never held the person still marks them removed.

- forwardedOwner
- signedRemovalVouch
- signedDropEvent
- sameRequestOwner
- personalOwner

**Retention page step**: The loop order for a remotely requested retention erase.

- eraseEligibleSeries
- commitPage
- sumReceipt
- repeatWhileMore

**Fence use**: The two operations sharing the export and erase table fence.

- export
- erase

**Export snapshot step**: The steps that establish an export snapshot.

- takeSharedEraseFence
- readRepeatableReadOnlySnapshot

**Export order part**: The order used for a generated export surface.

- declaredKey
- remainingPrimaryKey

**Publication copy selector**: Publication copies reached by a bulk erase.

- selectedPhysicalFacts
- originalOwnerAndSource

**Content admission**: A remote erase of a person's content must establish a verified forwarded owner and the content vouch, and storage must find a person, not a group. The owner need not be registered: a store that holds nothing of the person erases nothing.

- forwardedOwner
- signedContentVouch
- personalOwner

**Person row**: What a store holds of one person, by class.

- ownSpaceMemory: A memory or goal version in the person's own space, of every kind and schema, core schemas included.
- citedFile: A file an own-space memory cites: its rows, its stored object, and the embeddings and search entries derived from the memories.
- sentenceOriginal: The original of a sentence the person said, also where a group holds the decision that rests on it.
- uncitedUpload: An upload of the person no own-space memory cites, such as one staged and not yet cited.
- otherSpaceMemory: A memory the person wrote into another owner's space.
- registration: The person's owner row, which no erase deletes.
- membership: The person's group memberships.
- grant: Grants the person holds or issued: delegations and access to other owners' goals.
- ownerSettings: Owner settings: retention rows and source cursors.
- copyProvenanceElsewhere: The original attribution of the person's Facts copied into other spaces.

**Personal erase**: The two erases of a whole person: `removal` erases the person and marks them removed, `content` erases the person's own-space content and keeps the person.

- removal
- content

**Newest own write**: The newest memory or goal in the person's own space, against the cutoff the caller of a content erase decided on.

- nothing
- beforeCutoff
- afterCutoff

**Owner moves since**: Whether any memory series changed owner, anywhere in the store, since the caller read the store's count of owner moves for its decision. A series moved into the person's space keeps its earlier version ids, so its admission says nothing; the count does.

- unchanged
- changed

**Content erase verdict**: What a content erase does, decided under the exclusive owner fence it holds to its commit.

- erase
- refuseWrittenAfterCutoff
- refuseSeriesMoved

**Vouched route**: The stock host's forwarded routes that act under the home's signed vouch.

- retentionErase
- ownerRemoval
- ownerContentErase
- ownerContentRead

**Presented vouch**: The signed vouch claim presented by a caller to a forwarded route.

- none
- retention
- ownerRemoval
- ownerContent
- unknown

**Vouched caller**: The caller shape arriving at a forwarded vouched route: an ordinary caller, a forwarded call bound to another owner, or a verified forwarded call bound to the requested owner carrying `vouch`.

- ordinary
- forwardedOtherOwner
- forwarded

**Decision move state**: Whether the caller's opaque `decision` parses cleanly, matches this store and owner, and carries a move count equal to the store's current count of owner moves.

- malformed
- wrongStore
- wrongOwner
- matchesStore
- stale

**Content route outcome**: What the content-erase route answers for a decision and own-space write state, with no automatic retry.

- badRequest
- erased
- writtenAfterCutoff
- movedSinceDecision

**Erase declaration**: The erase declarations and evidence used to derive a physical leg.

- keyed
- owned
- cascade
- hostState
- retain

**Erase leg**: The one physical leg or deliberate retention for a declared surface.

- keyed
- ownerOnly
- ownerAndSource
- bespoke
- cascade
- hostState
- retained
- unreachable

**Version key**: What a surface's rows are keyed on, as the erase of one version reads it.

- memory
- entity
- other

**Transfer declaration**: The policy and key evidence used to derive a transfer leg.

- follow
- drop
- dedupe
- stayOnKey
- retainAtSource
- refuseTransfer

**Transfer leg**: The one leg selected for a surface during a Memory series transfer.

- follow
- drop
- dedupe
- bespoke
- stayOnKey
- retained
- refused
- unreachable

**Content collection step**: The bulk content inverse begins with selected admissions and checks what survives.

- collectContentIds
- deleteSelectedAdmissions
- collectContentWithoutSurvivingAdmission

**Bulk inverse step**: Stages of applying and accounting for a sealed bulk erase.

- seedDeclaredCounters
- applyDeclaredKeyedAndOwnedLegs
- verifySelectedRowsDeleted
- readDeclaredCounts

**Declared clock candidate**: The row accepted from a declared timestamp selection.

- newestWithTimestamp
- newestWithoutTimestamp
- historicalWithTimestamp

**Import rule**: What an owner import does with one declared surface.

- taken
- takenWithVersion: The rows of the versions the stream holds are taken and the others left.
- left
- refused
- rebuiltSeriesHead
- rebuiltLexicalProjection
- notWritten

**Export carries**: What a surface's export carries of its rows.

- rows
- derivedFrom
- excluded

**Import pin target**: Where the importing store finds the target of a pin its stream carries.

- inStream
- nowhereInStore
- heldOutsideStream

**Imported pin**: What becomes of an imported pin.

- edge
- unavailableEndpoint
- refused

**Pin entry**: Every way a pin enters a stored row. It sits beside `importEndpoint`, which it needs, because this module imports `Proxiima.Edges`.

- named: A write names it now (`Proxiima.Edges.pinAdmissionWitness .fresh`).
- copied: Copied from a pin the source row holds; `held` is whether it holds it.
- imported: Carried by an owner import.

**min keep days** = 1: The shortest configurable retention in days.

**max keep days** = 36500: The longest configurable retention in days.

**max erase series** = 256: The series ceiling for an explicit erase or the seed window of an erase page.

**max erase versions** = 1024: The maximum versions erased in one call.

**fence wait seconds** = 5: The default export and bulk erase fence wait in seconds.

**retention erase path** = "/retention/erase": The route that receives forwarded retention erase requests.

**vouch claim** = "vouch": The signed claim inspected by the receiving retention host.

**retention vouch** = "retention": The vouch value accepted for a verified forwarded retention caller.

**owner erase path** = "/owner/erase": The route that receives a forwarded erase of a removed person.

**owner removal vouch** = "owner-removal": The vouch value accepted for a verified forwarded removal of a person.

**drop claim** = "drop": The signed claim that names the host's drop event of a removed person.

**drop event max chars** = 128: The longest drop event in characters.

**owner content vouch** = "owner-content": The vouch value accepted for a verified forwarded erase of a person's content that keeps the person.

**owner content erase path** = "/owner/content-erase": The route that receives a forwarded erase of a person's content that keeps the person.

**owner content path** = "/owner/content": The route that reads the logical counts of a person's own content and issues the opaque decision token carrying the store's move count.

**removed owner order** = \[holdExclusiveFence, eraseOwnedRows, markRemoved]: The erase marks the owner removed in the transaction that erased its rows.

**erase receipt outcomes** = \[completed, notFound, unauthorized, refused]: The outcomes carrying the operation ID minted for the attempt.

**completion order** = \[settleHostIndex, commitDatabaseAndColdDebt, attemptColdPurge, reportOutstandingDebt]: The order of index settlement, database commit, cold purge attempt and debt reporting.

**series scope** = \[oneOwner, schemaOpenToRoute, ownMemorySchemas, invokingActionIsDeclaredDestructive, noUnerasableReferences]: The scoped inverse checks the owner's footprint, the schemas open to its route (`admitSeriesSchema`), and the invoking spiice and action.

**closure order** = \[expandWholeSeries, includeKeyedRestrictReferrers, orderDependantsBeforeTargets, lockAndRecheck, deleteInternalReferenceRows, deleteVersions]: Whole series and keyed restricting referrers form the closure checked before delete.

**page units** = \[series, mutuallyReferringSeries]: A page may split its ordered closure only between these units.

**counted inbound fields** = \[origins, refs]: The surviving Memory pin fields counted in a scoped erase receipt.

**selection lock order** = \[seriesHandle, versionLifecycle, admissionRow]: Handle and lifecycle locks precede row locks on the complete footprint. They follow the erase's fences (`Proxiima.SchemaEvolution.eraseFenceOrder`): an admission holds its Owner's shared fence while it waits on a series handle, so an erase that held a handle while it waited for the Owner's exclusive fence would close a cycle with it.

**blob liveness** = \[noSurvivingAdmission, noSurvivingUploadAlias]: Blob deletion checks remaining citations and object deletion separately checks remaining aliases.

**retention key** = \[owner, schema]: The retention row key in inventory sort order.

**remote admission** = \[forwardedOwner, signedRetentionVouch, sameRequestOwner, cutoffNotFuture]: The remote retention checks performed before the series selection.

**removal admission** = \[forwardedOwner, signedRemovalVouch, signedDropEvent, sameRequestOwner, personalOwner]: The remote removal checks performed before the erase reads any owned row.

**retention page order** = \[eraseEligibleSeries, commitPage, sumReceipt, repeatWhileMore]: Remote retention commits each page before adding its receipt to the answer.

**export snapshot order** = \[takeSharedEraseFence, readRepeatableReadOnlySnapshot]: Export waits for the shared erase fence before taking its repeatable read snapshot.

**export row order** = \[declaredKey, remainingPrimaryKey]: The declared key followed by the remaining primary key columns produces a total export order.

**publication copy selectors** = \[selectedPhysicalFacts, originalOwnerAndSource]: Both physical identity and original attribution select delivery copies, including copies that followed a transfer.

**content admission** = \[forwardedOwner, signedContentVouch, personalOwner]: The remote content erase checks performed before the erase reads any owned row.

**content collection order** = \[collectContentIds, deleteSelectedAdmissions, collectContentWithoutSurvivingAdmission]: Shared content is collected after the selected admissions are gone.

**bulk inverse** = \[seedDeclaredCounters, applyDeclaredKeyedAndOwnedLegs, verifySelectedRowsDeleted, readDeclaredCounts]: Bulk erase uses registry-selected inverse legs and returns a complete tally only after the sealed rows are gone.

| owner erase evidence | admit owner erase |
| --- | --- |
| personal (yes) | allow |
| personal (no) | missingDropProof |
| groupForPersonalTarget | notAPerson |
| other (yes) | stillLive |
| other (no) | allow |

- admit owner erase: A registered personal owner needs verified drop proof, a personal target never erases a registered group, and any other owner must have no members.

| authority route | inverse authority | shown route |
| --- | --- | --- |
| delegated | refuse | delegated |
| system (yes) | grant | system (no) |
| system (no) | refuse | system (no) |
| host (yes) | askHost | host (yes) |
| host (no) | refuse | host (no) |

- inverse authority: A System context this engine's witness sealed grants directly, the host route consults its provider when present, and delegated, unsealed System or unconfigured requests are refused.
- shown route: The route of the context core shows an owner resolver or an authorization hook, which may keep a clone of it: the caller's own, with a System context's seal removed.

| bulk scope | bulk selection key | grant selection | scope copy selectors |
| --- | --- | --- | --- |
| owner | \[owner] | \[exactOwner, erasedSubject] | \[selectedPhysicalFacts, originalOwnerAndSource] |
| source | \[owner, source] | \[] | \[selectedPhysicalFacts, originalOwnerAndSource] |
| content | \[owner] | \[] | \[selectedPhysicalFacts] |

- bulk selection key: A source narrows the owner selection to rows attributable to it.
- grant selection: Source and content erase leave owner-level grants in place and owner erase removes exact owner and subject grants.
- scope copy selectors: The copy selectors of each scope. A content erase keeps the person, so the copies of the person's Facts that other owners hold keep their original attribution; it revokes the copies of the Facts it erases.

| bulk scope | selected | retained citation | erase blob |
| --- | --- | --- | --- |
| owner | yes | yes | yes |
| owner | yes | no | yes |
| owner | no | yes | no |
| owner | no | no | no |
| source | yes | yes | no |
| source | yes | no | yes |
| source | no | yes | no |
| source | no | no | no |
| content | yes | yes | no |
| content | yes | no | yes |
| content | no | yes | no |
| content | no | no | no |

- erase blob: Whether a blob belongs to the erase scope. Source and content erase select the blobs their erased memories cite, and keep one a surviving admission still cites.

| series authority | series authority |
| --- | --- |
| ownerAdmin | yes |
| system | yes |
| hostState | no |
| goalWork | no |

- series authority: Owner administrators and system authority can issue scoped erasure.

| series authority | series schema | admit series schema |
| --- | --- | --- |
| ownerAdmin | spiice | yes |
| ownerAdmin | conversationTurn | no |
| ownerAdmin | otherCore | no |
| system | spiice | yes |
| system | conversationTurn | yes |
| system | otherCore | no |
| hostState | spiice | no |
| hostState | conversationTurn | no |
| hostState | otherCore | no |
| goalWork | spiice | no |
| goalWork | conversationTurn | no |
| goalWork | otherCore | no |

- admit series schema: Which schemas an access route may erase series of. Of core's schemas only the conversation turns, and only the host's system authority: the host keeps how long a person stores what was said and what they asked to delete, and no erase call of a person, an agent or a role in the space stands in for the host's. A retention row, which an owner administrator writes with `core_set_retention`, states the wish: it erases nothing until the host carries it out, and none is set for a core schema no route erases.

| series authority | turn selection | admit turn erase |
| --- | --- | --- |
| ownerAdmin | ids | no |
| ownerAdmin | oneConversation | no |
| ownerAdmin | ageKeepingConversations | no |
| ownerAdmin | age | no |
| ownerAdmin | otherValue | no |
| system | ids | yes |
| system | oneConversation | yes |
| system | ageKeepingConversations | yes |
| system | age | no |
| system | otherValue | no |
| hostState | ids | no |
| hostState | oneConversation | no |
| hostState | ageKeepingConversations | no |
| hostState | age | no |
| hostState | otherValue | no |
| goalWork | ids | no |
| goalWork | oneConversation | no |
| goalWork | ageKeepingConversations | no |
| goalWork | age | no |
| goalWork | otherValue | no |

- admit turn erase: Which selections of conversation turns an access route may erase. A sweep that ages every schema with a retention row alike reaches no turn: a host may record conversations of its own as turns, so it names the turns, their conversation, or what it keeps.

| unused | dry run | series transaction |
| --- | --- | --- |
| yes | yes | runAndRollback |
| yes | no | runAndKeepForCommit |
| no | yes | refuse |
| no | no | refuse |

- series transaction: Scoped erase requires an unused unit, then runs the same inverse for either mode.

| selector | seed versions |
| --- | --- |
| ids | explicit |
| admittedBefore | newestIncludingForgotten |
| occurredBefore | newestIncludingForgotten |
| sidecarEquals | oldestMatchingSidecar |
| declaredBefore | newestWithDeclaredClock |
| conversationTurnsBefore | newestIncludingForgotten |

- seed versions: The seed versions considered by each selector before expansion.

| age selector | age clock |
| --- | --- |
| admittedBefore | admission |
| occurredBefore | occurrenceOrAdmission |
| declaredBefore | declared |
| conversationTurnsBefore | occurrenceOrAdmission |

- age clock: The effective clock for each time-based selector.

| paged | has earlier work | blocked seed |
| --- | --- | --- |
| yes | yes | returnEarlierPage |
| yes | no | refuse |
| no | yes | refuse |
| no | no | refuse |

- blocked seed: Explicit selections refuse as a whole, and paged selections stop before a blocked seed if earlier work fits.

| retention operation | retention authority |
| --- | --- |
| set | ownerEraseAdmin |
| clear | ownerEraseAdmin |
| list | readableOwners |
| inventory | system |

- retention authority: Retention edits take erase administration, listing takes scoped read authority, and inventory takes system authority.

| fence use | fence use | compatible fence |
| --- | --- | --- |
| export | export | yes |
| export | erase | no |
| erase | export | no |
| erase | erase | yes |

- compatible fence: The combinations admitted to run concurrently by the fence.

| personal erase | scope |
| --- | --- |
| removal | owner |
| content | content |

- scope: The bulk scope each personal erase runs as.

| personal erase | person row | erases |
| --- | --- | --- |
| removal | ownSpaceMemory | yes |
| removal | citedFile | yes |
| removal | sentenceOriginal | yes |
| removal | uncitedUpload | yes |
| removal | otherSpaceMemory | no |
| removal | registration | no |
| removal | membership | yes |
| removal | grant | yes |
| removal | ownerSettings | yes |
| removal | copyProvenanceElsewhere | yes |
| content | ownSpaceMemory | yes |
| content | citedFile | yes |
| content | sentenceOriginal | yes |
| content | uncitedUpload | no |
| content | otherSpaceMemory | no |
| content | registration | no |
| content | membership | no |
| content | grant | no |
| content | ownerSettings | no |
| content | copyProvenanceElsewhere | no |

- erases: Which rows of the person each erase deletes. Both delete the own-space content; only a removal reaches what keeps the person a member, a grantee and an attributed publisher. Neither deletes the owner row or another owner's memories.

| personal erase | removed owner step | takes |
| --- | --- | --- |
| removal | holdExclusiveFence | yes |
| removal | eraseOwnedRows | yes |
| removal | markRemoved | yes |
| content | holdExclusiveFence | yes |
| content | eraseOwnedRows | yes |
| content | markRemoved | no |

- takes: Which steps of `removedOwnerOrder` each personal erase takes under the exclusive owner fence. Only a removal marks the person removed, so a content erase leaves the person writable.

| newest own write | owner moves since | content erase verdict |
| --- | --- | --- |
| nothing | unchanged | erase |
| nothing | changed | refuseSeriesMoved |
| beforeCutoff | unchanged | erase |
| beforeCutoff | changed | refuseSeriesMoved |
| afterCutoff | unchanged | refuseWrittenAfterCutoff |
| afterCutoff | changed | refuseWrittenAfterCutoff |

- content erase verdict: A content erase takes nothing from a person who wrote after its cutoff, nor once a series changed owner since the decision, which may have moved one into the person's space; it erases an own space written only before the cutoff or holding nothing, which is what a retry after a completed erase finds. A write after the cutoff is named first: the person came back.

| vouched route | vouched caller | admit vouched route |
| --- | --- | --- |
| retentionErase | ordinary | no |
| retentionErase | forwardedOtherOwner | no |
| retentionErase | forwarded (none) | no |
| retentionErase | forwarded (retention) | yes |
| retentionErase | forwarded (ownerRemoval) | no |
| retentionErase | forwarded (ownerContent) | no |
| retentionErase | forwarded (unknown) | no |
| ownerRemoval | ordinary | no |
| ownerRemoval | forwardedOtherOwner | no |
| ownerRemoval | forwarded (none) | no |
| ownerRemoval | forwarded (retention) | no |
| ownerRemoval | forwarded (ownerRemoval) | yes |
| ownerRemoval | forwarded (ownerContent) | no |
| ownerRemoval | forwarded (unknown) | no |
| ownerContentErase | ordinary | no |
| ownerContentErase | forwardedOtherOwner | no |
| ownerContentErase | forwarded (none) | no |
| ownerContentErase | forwarded (retention) | no |
| ownerContentErase | forwarded (ownerRemoval) | no |
| ownerContentErase | forwarded (ownerContent) | yes |
| ownerContentErase | forwarded (unknown) | no |
| ownerContentRead | ordinary | no |
| ownerContentRead | forwardedOtherOwner | no |
| ownerContentRead | forwarded (none) | no |
| ownerContentRead | forwarded (retention) | no |
| ownerContentRead | forwarded (ownerRemoval) | no |
| ownerContentRead | forwarded (ownerContent) | yes |
| ownerContentRead | forwarded (unknown) | no |

- admit vouched route: Whether `caller` is admitted to `route`. Each route admits only a verified forwarded owner matching the request with its own signed vouch; an ordinary caller, a call bound to another owner, an unvouched forwarded call, another route's vouch or an unknown vouch is refused before anything is read.

| vouched route | personal erase |
| --- | --- |
| retentionErase | — |
| ownerRemoval | removal |
| ownerContentErase | content |
| ownerContentRead | — |

- personal erase: The personal erase each vouched route invokes, if any.

| decision move state | newest own write | content route outcome |
| --- | --- | --- |
| malformed | nothing | badRequest |
| malformed | beforeCutoff | badRequest |
| malformed | afterCutoff | badRequest |
| wrongStore | nothing | badRequest |
| wrongStore | beforeCutoff | badRequest |
| wrongStore | afterCutoff | badRequest |
| wrongOwner | nothing | badRequest |
| wrongOwner | beforeCutoff | badRequest |
| wrongOwner | afterCutoff | badRequest |
| matchesStore | nothing | erased |
| matchesStore | beforeCutoff | erased |
| matchesStore | afterCutoff | writtenAfterCutoff |
| stale | nothing | movedSinceDecision |
| stale | beforeCutoff | movedSinceDecision |
| stale | afterCutoff | writtenAfterCutoff |

- content route outcome: The content-erase route rejects a malformed decision or one bound to another store or owner at the spring (`badRequest`) before touching storage; otherwise it passes the decision's move count once to the engine and answers the engine's verdict directly, with no retry.

| erase declaration | classify erase |
| --- | --- |
| keyed (yes, yes) | bespoke |
| keyed (yes, no) | keyed |
| keyed (no, yes) | bespoke |
| keyed (no, no) | unreachable |
| owned (yes, yes, yes) | bespoke |
| owned (yes, yes, no) | ownerAndSource |
| owned (yes, no, yes) | bespoke |
| owned (yes, no, no) | ownerOnly |
| owned (no, yes, yes) | bespoke |
| owned (no, yes, no) | unreachable |
| owned (no, no, yes) | bespoke |
| owned (no, no, no) | unreachable |
| cascade | cascade |
| hostState | hostState |
| retain | retained |

- classify erase: A keyed erase needs a single selected home or a bespoke leg and an owned erase needs an owner column or a bespoke leg, while generated owner erase narrows by source only for source-attributable surfaces.

| forget keeps | owner erases by key | version key | version erase deletes kept |
| --- | --- | --- | --- |
| yes | yes | memory | yes |
| yes | yes | entity | yes |
| yes | yes | other | no |
| yes | no | memory | no |
| yes | no | entity | no |
| yes | no | other | no |
| no | yes | memory | no |
| no | yes | entity | no |
| no | yes | other | no |
| no | no | memory | no |
| no | no | entity | no |
| no | no | other | no |

- version erase deletes kept: The erase of one version also deletes rows a forget kept: those of a surface that an owner erase deletes by key, keyed by a memory or an entity version.

| transfer declaration | classify transfer |
| --- | --- |
| follow (yes, yes) | bespoke |
| follow (yes, no) | follow |
| follow (no, yes) | bespoke |
| follow (no, no) | unreachable |
| drop (yes, yes) | bespoke |
| drop (yes, no) | drop |
| drop (no, yes) | bespoke |
| drop (no, no) | unreachable |
| dedupe (yes) | dedupe |
| dedupe (no) | unreachable |
| stayOnKey | stayOnKey |
| retainAtSource | retained |
| refuseTransfer | refused |

- classify transfer: Generated follow and drop require a version key, follow also needs an owner column, and dedupe needs a bespoke orchestrator.

| owner surface | store wide | core relation classified |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- core relation classified: Each live core base relation belongs to exactly one lifecycle partition.

| declared clock candidate | before cutoff | declared clock candidate |
| --- | --- | --- |
| newestWithTimestamp | yes | yes |
| newestWithTimestamp | no | no |
| newestWithoutTimestamp | yes | no |
| newestWithoutTimestamp | no | no |
| historicalWithTimestamp | yes | no |
| historicalWithTimestamp | no | no |

- declared clock candidate: A declared clock admits only the newest version with a timestamp before the cutoff.

| export carries | import rule | import inverse |
| --- | --- | --- |
| rows | taken | yes |
| rows | takenWithVersion | yes |
| rows | left | yes |
| rows | refused | yes |
| rows | rebuiltSeriesHead | no |
| rows | rebuiltLexicalProjection | no |
| rows | notWritten | no |
| derivedFrom | taken | no |
| derivedFrom | takenWithVersion | no |
| derivedFrom | left | no |
| derivedFrom | refused | no |
| derivedFrom | rebuiltSeriesHead | yes |
| derivedFrom | rebuiltLexicalProjection | yes |
| derivedFrom | notWritten | yes |
| excluded | taken | no |
| excluded | takenWithVersion | no |
| excluded | left | no |
| excluded | refused | no |
| excluded | rebuiltSeriesHead | no |
| excluded | rebuiltLexicalProjection | yes |
| excluded | notWritten | yes |

- import inverse: An import rule agrees with its surface's export: rows are taken, left or refused only where the export carries them, a series head is rebuilt only from the surface the export derives it from, and nothing else reads the stream.

| import pin target | import endpoint |
| --- | --- |
| inStream | edge |
| nowhereInStore | unavailableEndpoint |
| heldOutsideStream | refused |

- import endpoint: A pin to a version the stream holds is an edge, one to an id nothing in the store answers to stays an unavailable endpoint, and one to a memory the store holds outside the stream is refused, so an import forges no edge.

| pin entry | stores | names nothing |
| --- | --- | --- |
| named (declared, liveReadable) | yes | no |
| named (declared, forgotten) | no | no |
| named (declared, erased) | no | no |
| named (declared, unreadable) | no | no |
| named (declared, unknown) | no | yes |
| named (certified (strict), liveReadable) | yes | no |
| named (certified (strict), forgotten) | no | no |
| named (certified (strict), erased) | no | no |
| named (certified (strict), unreadable) | no | no |
| named (certified (strict), unknown) | no | yes |
| named (certified (replay), liveReadable) | yes | no |
| named (certified (replay), forgotten) | no | no |
| named (certified (replay), erased) | no | no |
| named (certified (replay), unreadable) | no | no |
| named (certified (replay), unknown) | no | yes |
| copied (fresh, yes) | no | no |
| copied (fresh, no) | no | no |
| copied (forkRevision, yes) | yes | no |
| copied (forkRevision, no) | no | no |
| copied (schemaEvolution, yes) | yes | no |
| copied (schemaEvolution, no) | no | no |
| copied (forkCopy, yes) | yes | no |
| copied (forkCopy, no) | no | no |
| imported (inStream) | yes | no |
| imported (nowhereInStore) | yes | yes |
| imported (heldOutsideStream) | no | no |

- stores: Whether the entry leaves a pin in the stored row: a named source as `Proxiima.Edges.admitSource` keeps it, a copy where its witness is a captured pin the source row holds, an import as `importEndpoint` keeps it.
- names nothing: The stored id names no memory row and no erased witness in this store. A copied pin names what a stored pin already named, which is a row or, after an erase, its witness.

✓ **only the witness grants an owner inverse**: Owner export, import and erase are granted outright only to a System context this engine's witness sealed.

`∀ (route : Proxiima.ErasureExport.AuthorityRoute), Proxiima.ErasureExport.inverseAuthority route = Proxiima.ErasureExport.AuthorityAction.grant → route = Proxiima.ErasureExport.AuthorityRoute.system true`

✓ **a shown context grants no owner inverse**: A context shown to a resolver or a hook grants no owner export, import or erase, no group-admin bootstrap and no operator maintenance.

`∀ (route : Proxiima.ErasureExport.AuthorityRoute), Proxiima.ErasureExport.inverseAuthority (Proxiima.ErasureExport.shownRoute route) ≠ Proxiima.ErasureExport.AuthorityAction.grant`

✓ **only the host erases a core series and only a turn**: A series erase reaches a core schema exactly when the host's system authority names the conversation turns.

`∀ (route : Proxiima.ErasureExport.SeriesAuthority) (schema : Proxiima.ErasureExport.SeriesSchema), schema ≠ Proxiima.ErasureExport.SeriesSchema.spiice → (Proxiima.ErasureExport.admitSeriesSchema route schema = true ↔ route = Proxiima.ErasureExport.SeriesAuthority.system ∧ schema = Proxiima.ErasureExport.SeriesSchema.conversationTurn)`

✓ **a spiice series follows the erase authority**: Opening core's turns to the host changes no route's reach over a spiice's own schemas.

`∀ (route : Proxiima.ErasureExport.SeriesAuthority), Proxiima.ErasureExport.admitSeriesSchema route Proxiima.ErasureExport.SeriesSchema.spiice = Proxiima.ErasureExport.seriesAuthority route`

✓ **no turn is erased by age alone**: An erase by age that does not say which conversations stay takes no turn, whoever asks.

`∀ (route : Proxiima.ErasureExport.SeriesAuthority), Proxiima.ErasureExport.admitTurnErase route Proxiima.ErasureExport.TurnSelection.age = false`

✓ **the host says which turns it erases**: Turns are erased exactly when the host names them, their conversation, or the conversations it keeps.

`∀ (route : Proxiima.ErasureExport.SeriesAuthority) (selection : Proxiima.ErasureExport.TurnSelection), Proxiima.ErasureExport.admitTurnErase route selection = true ↔ route = Proxiima.ErasureExport.SeriesAuthority.system ∧ (selection = Proxiima.ErasureExport.TurnSelection.ids ∨ selection = Proxiima.ErasureExport.TurnSelection.oneConversation ∨ selection = Proxiima.ErasureExport.TurnSelection.ageKeepingConversations)`

✓ **a content erase keeps the person and leaves no content**: #891: a content erase deletes exactly the person's own-space memories, the files they cite and the originals of the sentences they said, every other row of the person stays (an upload no erased memory cites among them), and it does not mark the person removed, so the person goes on writing. A second run finds no such row left and erases nothing.

`(∀ (row : Proxiima.ErasureExport.PersonRow), Proxiima.ErasureExport.PersonalErase.content.erases row = true ↔ row = Proxiima.ErasureExport.PersonRow.ownSpaceMemory ∨ row = Proxiima.ErasureExport.PersonRow.citedFile ∨ row = Proxiima.ErasureExport.PersonRow.sentenceOriginal) ∧ Proxiima.ErasureExport.PersonalErase.content.takes Proxiima.ErasureExport.RemovedOwnerStep.markRemoved = false`

✓ **a content erase takes nothing written after its cutoff**: #891: a write after the cutoff is never erased, so a retry after a lost reply leaves a returning person's new memories; a retry after a completed erase finds nothing and completes.

`∀ (moves : Proxiima.ErasureExport.OwnerMovesSince), Proxiima.ErasureExport.contentEraseVerdict Proxiima.ErasureExport.NewestOwnWrite.afterCutoff moves ≠ Proxiima.ErasureExport.ContentEraseVerdict.erase ∧ Proxiima.ErasureExport.contentEraseVerdict Proxiima.ErasureExport.NewestOwnWrite.beforeCutoff Proxiima.ErasureExport.OwnerMovesSince.unchanged = Proxiima.ErasureExport.ContentEraseVerdict.erase ∧ Proxiima.ErasureExport.contentEraseVerdict Proxiima.ErasureExport.NewestOwnWrite.nothing Proxiima.ErasureExport.OwnerMovesSince.unchanged = Proxiima.ErasureExport.ContentEraseVerdict.erase`

✓ **a content erase takes no series moved in since its decision**: #891: once a series changed owner since the decision, the erase takes nothing, so a series moved into the person's space between a lost reply and its retry survives.

`∀ (newest : Proxiima.ErasureExport.NewestOwnWrite), Proxiima.ErasureExport.contentEraseVerdict newest Proxiima.ErasureExport.OwnerMovesSince.changed ≠ Proxiima.ErasureExport.ContentEraseVerdict.erase`

✓ **only a removal marks the person removed**: Only a removal marks the person removed.

`∀ (erase : Proxiima.ErasureExport.PersonalErase), erase.takes Proxiima.ErasureExport.RemovedOwnerStep.markRemoved = true ↔ erase = Proxiima.ErasureExport.PersonalErase.removal`

✓ **the content routes admit only owner content**: Both content routes admit only a verified forwarded owner bound to the request with `vouch = owner-content`; every other vouch, an unvouched call, a mismatched owner and an ordinary caller are refused.

`∀ (caller : Proxiima.ErasureExport.VouchedCaller), (Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerContentErase caller = true ↔ caller = Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.ownerContent) ∧ (Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerContentRead caller = true ↔ caller = Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.ownerContent)`

✓ **no vouch crosses routes**: No route's vouch is accepted on a route of another kind.

`Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerRemoval (Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.ownerContent) = false ∧ Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.retentionErase (Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.ownerContent) = false ∧ Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerContentErase (Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.ownerRemoval) = false ∧ Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerContentErase (Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.retention) = false ∧ Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerContentRead (Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.ownerRemoval) = false ∧ Proxiima.ErasureExport.admitVouchedRoute Proxiima.ErasureExport.VouchedRoute.ownerContentRead (Proxiima.ErasureExport.VouchedCaller.forwarded Proxiima.ErasureExport.PresentedVouch.retention) = false`

✓ **the content erase route never marks removed**: The content-erase route runs only `PersonalErase.content`, which never marks the person removed.

`Proxiima.ErasureExport.VouchedRoute.ownerContentErase.personalErase = some Proxiima.ErasureExport.PersonalErase.content ∧ Proxiima.ErasureExport.PersonalErase.content.takes Proxiima.ErasureExport.RemovedOwnerStep.markRemoved = false`

✓ **content route erases only when decision matches store**: Exact specification of `contentRouteOutcome`: the route erases if and only if the decision is valid for this store and owner, its move count equals the store's count, and no own-space write occurred at or after the cutoff; a malformed, wrong-store, or wrong-owner decision always answers `badRequest`; a write at or after the cutoff answers `writtenAfterCutoff` for every valid bound decision; and a stale bound decision with no newer write answers `movedSinceDecision`.

`∀ (decision : Proxiima.ErasureExport.DecisionMoveState) (newest : Proxiima.ErasureExport.NewestOwnWrite), (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.erased ↔ decision = Proxiima.ErasureExport.DecisionMoveState.matchesStore ∧ newest ≠ Proxiima.ErasureExport.NewestOwnWrite.afterCutoff) ∧ (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.badRequest ↔ decision = Proxiima.ErasureExport.DecisionMoveState.malformed ∨ decision = Proxiima.ErasureExport.DecisionMoveState.wrongStore ∨ decision = Proxiima.ErasureExport.DecisionMoveState.wrongOwner) ∧ (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.writtenAfterCutoff ↔ (decision = Proxiima.ErasureExport.DecisionMoveState.matchesStore ∨ decision = Proxiima.ErasureExport.DecisionMoveState.stale) ∧ newest = Proxiima.ErasureExport.NewestOwnWrite.afterCutoff) ∧ (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.movedSinceDecision ↔ decision = Proxiima.ErasureExport.DecisionMoveState.stale ∧ newest ≠ Proxiima.ErasureExport.NewestOwnWrite.afterCutoff)`

✓ **content route matches engine verdict**: For every valid decision, `contentRouteOutcome` matches `contentEraseVerdict` one-to-one with no automatic retry.

`∀ (moves : Proxiima.ErasureExport.OwnerMovesSince) (newest : Proxiima.ErasureExport.NewestOwnWrite), have decision := match moves with | Proxiima.ErasureExport.OwnerMovesSince.unchanged => Proxiima.ErasureExport.DecisionMoveState.matchesStore | Proxiima.ErasureExport.OwnerMovesSince.changed => Proxiima.ErasureExport.DecisionMoveState.stale; (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.erased ↔ Proxiima.ErasureExport.contentEraseVerdict newest moves = Proxiima.ErasureExport.ContentEraseVerdict.erase) ∧ (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.writtenAfterCutoff ↔ Proxiima.ErasureExport.contentEraseVerdict newest moves = Proxiima.ErasureExport.ContentEraseVerdict.refuseWrittenAfterCutoff) ∧ (Proxiima.ErasureExport.contentRouteOutcome decision newest = Proxiima.ErasureExport.ContentRouteOutcome.movedSinceDecision ↔ Proxiima.ErasureExport.contentEraseVerdict newest moves = Proxiima.ErasureExport.ContentEraseVerdict.refuseSeriesMoved)`

✓ **an owned erase without an owner column is unreachable**: #909: without an owner column, an owned erase that no bespoke leg claims has no leg.

`∀ (sourceAttributed : Bool), Proxiima.ErasureExport.classifyErase (Proxiima.ErasureExport.EraseDeclaration.owned false sourceAttributed false) = Proxiima.ErasureExport.EraseLeg.unreachable`

✓ **an erased version takes its entity keyed rows**: A key that may also name a goal does not spare an erased memory's kept rows.

`Proxiima.ErasureExport.versionEraseDeletesKept true true Proxiima.ErasureExport.VersionKey.entity = true`

✓ **stores follows its rules**: `stores` is the three rules it lists, not a fourth: a named pin is kept as `admitSource` keeps it, a copied one where `pinAdmissionWitness` asks for the captured pin it holds, and an imported one unless `importEndpoint` refuses it.

`∀ (binding : Proxiima.Edges.SourceBinding) (state : Proxiima.Edges.SourceState) (admission : Proxiima.Edges.Admission) (held : Bool) (target : Proxiima.ErasureExport.ImportPinTarget), ((Proxiima.ErasureExport.PinEntry.named binding state).stores = true ↔ Proxiima.Edges.admitSource binding state = Proxiima.Edges.LocalReadAdmission.keep) ∧ ((Proxiima.ErasureExport.PinEntry.copied admission held).stores = true ↔ Proxiima.Edges.pinAdmissionWitness admission = Proxiima.Edges.AdmissionWitness.capturedSourcePin ∧ held = true) ∧ ((Proxiima.ErasureExport.PinEntry.imported target).stores = true ↔ Proxiima.ErasureExport.importEndpoint target ≠ Proxiima.ErasureExport.ImportedPin.refused)`

✓ **named pin was live and readable**: A pin a write names was live and readable to its writer when it wrote.

`∀ (binding : Proxiima.Edges.SourceBinding) (state : Proxiima.Edges.SourceState), (Proxiima.ErasureExport.PinEntry.named binding state).stores = true → state = Proxiima.Edges.SourceState.liveReadable`

✓ **only an import endpoint names nothing**: #828, store-wide: the one stored pin that names nothing is an import endpoint.

`∀ (entry : Proxiima.ErasureExport.PinEntry), entry.stores = true → entry.namesNothing = true → entry = Proxiima.ErasureExport.PinEntry.imported Proxiima.ErasureExport.ImportPinTarget.nowhereInStore`

✓ **a fresh pin is never copied**: A fresh admission never copies: a pin with no captured source pin is named.

`∀ (held : Bool), (Proxiima.ErasureExport.PinEntry.copied Proxiima.Edges.Admission.fresh held).stores = false`

## Forget and restore

**Retained part**: The parts retained when a Memory is forgotten.

- admission
- stampedSidecars
- sketch
- requestReceipt
- externalOrigins
- citedObjects

**Goal mark holder**: What carries the mark of a forgotten Goal.

- series
- everyVersion: A version is read without its series, so each one tells by itself.
- everyChangeFact: A Fact that tells of a change of the Goal: the one of a pause holds its reason.

**Goal forget refusal**: Why a Goal is not forgotten.

- goalIsOpen
- openGoalWaits

**Restore refusal**: Restore refuses a retired Fact schema.

- retiredSchema

**Restore action**: The effect of restore on an admission that passed the schema check.

- unchanged
- rebuild

**Restore step**: The steps of restoring a forgotten admission after admission checks.

- clearMark
- rebuildStampedProjectionsInStoredLanguage
- enqueueRoutedEmbeddings: Queue embedding work for routed spaces.
- repairHead

**Head choice**: Which surviving version is the head after a lifecycle change.

- newestLive
- newestForgotten

**Footprint step**: The locks a forget, a restore and an erase of one version hold.

- lockSeries
- lockVersion

**Derived delete**: The order of derived-state deletes during forget.

- searchProjections
- embeddingJobs
- otherGeneratedLegs

**Surface rule**: Surface declarations as classified by their Memory key and cascade evidence.

- keep
- retain
- retainCascadedDetail
- delete

**Surface leg**: The leg resolved from a declared forget rule.

- kept
- marked
- cascaded
- deleted
- unreachable

**retained on forget** = \[admission, stampedSidecars, sketch, requestReceipt, externalOrigins, citedObjects]: Forget leaves the original admission and the data needed to restore or replay it in place.

**goal mark** = \[series, everyVersion, everyChangeFact]: A Goal is forgotten and comes back whole: the series, each version of it and the Facts that tell of its changes share one mark. A change Fact somebody forgot before has a mark of its own and keeps it, and none comes back alone while its Goal is forgotten. The Fact that closes a Goal names no word of it and stays.

**restore steps** = \[clearMark, rebuildStampedProjectionsInStoredLanguage, enqueueRoutedEmbeddings, repairHead]: The mark, projection, embedding and head steps of restoring a forgotten admission.

**footprint order** = \[lockSeries, lockVersion]: The series before the version, the order of every write that names a version. A write that pins the version waits for its lock, and one that appends to the series for the series lock. What was derived from the version keeps its rows, its pins and its grounds, so nothing of it is looked up or locked.

**derived delete order** = \[searchProjections, embeddingJobs, otherGeneratedLegs]: Forget deletes linked search projections and takes embedding jobs before the other generated deletes.

| lifecycle | forgotten | visible in scope |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | no |
| no | no | yes |

- visible in scope: Whether a Memory or a Goal version is visible in the selected owner scope given its forgotten mark.

| reads space | may restore | named after forget |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- named after forget: Whether the list of what was forgotten names an entry, with its title and when it was forgotten. `mayRestore` is what a restore by this caller would be admitted to now. It rules this list alone: a live Memory that was made from a forgotten one names it by UUID as a forgotten ground (`Proxiima.Edges.retractedGround`), to whoever may read both.

| goal state | awaited | goal forget admission |
| --- | --- | --- |
| Active | yes | goalIsOpen |
| Active | no | goalIsOpen |
| InProgress | yes | goalIsOpen |
| InProgress | no | goalIsOpen |
| Paused | yes | goalIsOpen |
| Paused | no | goalIsOpen |
| Achieved | yes | openGoalWaits |
| Achieved | no | — |
| Abandoned | yes | openGoalWaits |
| Abandoned | no | — |

- goal forget admission: Whether a Goal in this state is refused a forget, where `awaited` says that the current version of an open Goal waits on it. An open Goal is achieved or abandoned first, and an open Goal that waits is modified first.

| retired | forgotten | restore admission |
| --- | --- | --- |
| yes | yes | refused: retiredSchema |
| yes | no | refused: retiredSchema |
| no | yes | rebuild |
| no | no | unchanged |

- restore admission: Schema retirement refuses restore before the live-row no-op or the forgotten-row rebuild.

| has live | has forgotten | repair head |
| --- | --- | --- |
| yes | yes | newestLive |
| yes | no | newestLive |
| no | yes | newestForgotten |
| no | no | — |

- repair head: Prefer the newest live head, keep a forgotten head while only forgotten versions remain, and remove an empty series head.

| surface rule | classify surface |
| --- | --- |
| keep | kept |
| retain (yes) | marked |
| retain (no) | unreachable |
| retainCascadedDetail (yes) | marked |
| retainCascadedDetail (no) | unreachable |
| delete (yes, yes) | cascaded |
| delete (yes, no) | cascaded |
| delete (no, yes) | deleted |
| delete (no, no) | unreachable |

- classify surface: Retained surfaces require a reachable key or matching Memory cascade. A declared delete with cascade evidence is classified as cascaded, with no generated delete.

✓ **forgotten is hidden outside lifecycle**: A forgotten Memory or Goal version is read in the lifecycle scope alone.

`∀ (lifecycle : Bool), Proxiima.ForgetRestore.visibleInScope lifecycle true = true ↔ lifecycle = true`

✓ **only who restores is told**: The list tells nobody of an entry they may not bring back.

`∀ (readsSpace mayRestore : Bool), Proxiima.ForgetRestore.namedAfterForget readsSpace mayRestore = true → mayRestore = true`

✓ **only a closed goal is forgotten**: A forgotten Goal is closed.

`∀ (state : Proxiima.Goals.GoalState) (awaited : Bool), Proxiima.ForgetRestore.goalForgetAdmission state awaited = none → state.isOpen = false`

✓ **no version follows a forget**: No version arrives while a Goal is forgotten.

`∀ (state : Proxiima.Goals.GoalState) (awaited : Bool) (event : Proxiima.Goals.Event), Proxiima.ForgetRestore.goalForgetAdmission state awaited = none → Proxiima.Goals.lifecycle state event = Except.error Proxiima.Goals.LifecycleRefusal.wrongState`

✓ **no open goal waits on a forgotten one**: No open Goal waits on a Goal that is forgotten.

`∀ (state : Proxiima.Goals.GoalState), Proxiima.ForgetRestore.goalForgetAdmission state true ≠ none`

## Goal collaboration

**Relationship**: A relationship with a Goal, classified by the scope of access it conveys.

- context
- publication
- workBinding

**Audience read target**: The identity at which a Goal audience can read Memory.

- admission
- series

**Grant refusal**: Why an audience grant's role is refused.

- ownerAdministration

**Grant subject kind**: The registered kind of an audience grant's subject.

- person
- group

**Consent change**: A request to add or withdraw exact publication or series binding consent.

- admit
- withdraw

**Bound work access**: Whether the request reads through a work binding or writes into the bound series.

- read
- write

**Publication use**: The source owner's permission recorded on one exact publication.

- Read
- Fork

**Fork destination**: The destination path of a fork.

- sameOwner
- differentOwner
- workingGoal

| relationship | audience read target |
| --- | --- |
| context | — |
| publication | admission |
| workBinding | series |

- audience read target: Context conveys no read; publication selects one admission and a work binding selects a series.

| administers | goal access | stored guest goal access | owner goal access on audience route |
| --- | --- | --- | --- |
| yes | none | refused: ownerAdministration | none |
| yes | reads | refused: ownerAdministration | reads |
| yes | works | refused: ownerAdministration | works |
| no | none | reads | none |
| no | reads | reads | reads |
| no | works | works | reads |

- stored guest goal access: An audience grant raises absent Goal access to read and refuses owner administration.
- owner goal access on audience route: An owner role contributes at most Goal read to the audience route unless it administers.

| grant subject kind | manages | grant subject admitted |
| --- | --- | --- |
| person | yes | yes |
| person | no | yes |
| group | yes | no |
| group | no | yes |

- grant subject admitted: A group audience grant cannot convey Goal management.

| current epoch | unexpired | grant in force |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- grant in force: A grant is in force while it is unexpired and of the current Goal controller epoch.

| newer | independently readable | prefer owner head |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- prefer owner head: A newer independently readable owner head takes precedence over the latest audience-visible version.

| consent change | goal manager | source administrator | sharing consent admitted |
| --- | --- | --- | --- |
| admit | yes | yes | yes |
| admit | yes | no | no |
| admit | no | yes | no |
| admit | no | no | no |
| withdraw | yes | yes | yes |
| withdraw | yes | no | yes |
| withdraw | no | yes | yes |
| withdraw | no | no | no |

- sharing consent admitted: Adding consent requires Goal management and source administration; either may withdraw it.

| goal state | bound work access | bound work state admitted |
| --- | --- | --- |
| Active | read | yes |
| Active | write | yes |
| InProgress | read | yes |
| InProgress | write | yes |
| Paused | read | yes |
| Paused | write | no |
| Achieved | read | yes |
| Achieved | write | no |
| Abandoned | read | yes |
| Abandoned | write | no |

- bound work state admitted: A binding can be read in any Goal state, and the series can be worked while the Goal is Active or InProgress.

| fork destination | source administrator | fork needs publication |
| --- | --- | --- |
| sameOwner | yes | no |
| sameOwner | no | no |
| differentOwner | yes | no |
| differentOwner | no | yes |
| workingGoal | yes | no |
| workingGoal | no | yes |

- fork needs publication: Source administration or a direct same-owner destination suffices without publication consent.

| command permitted | has pins | has citation | companion facts admitted |
| --- | --- | --- | --- |
| yes | yes | yes | no |
| yes | yes | no | no |
| yes | no | yes | no |
| yes | no | no | yes |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | no |

- companion facts admitted: A permitted Goal work unit command may write its declared Facts without pins or citations.

## Goals

**Goal state**: The lifecycle state of a Goal version.

- Active
- InProgress
- Paused
- Achieved
- Abandoned

**Pending work**: The host's pause disposition for queued work, with running work allowed to finish.

- keep: Hold queued work for resume.
- discard: Drop queued and retryable work.

**Event**: The operation that writes a Goal version.

- set
- decompose
- modify
- start
- release
- pause
- resume
- achieve
- abandon

**Lifecycle refusal**: Why an operation cannot use the named series head.

- wrongState

**Revision field**: Whether a revision retains or replaces a declaration.

- carry
- replace

**Prerequisite head**: What a prerequisite's current head shows its dependent's reader or writer: a state, or nothing for a series that is gone, of another owner, or that the reader cannot read.

- state
- unreadable

**Readiness**: Whether explicit prerequisites let a Goal start, kept apart from its own lifecycle state.

- ready: Every prerequisite is Achieved, or none is declared.
- waiting: A prerequisite is still Active, InProgress or Paused.
- blocked: A prerequisite is Abandoned, gone or unreadable: only a revision that removes or replaces it lets the Goal start.

**Prerequisite relation**: How a declared prerequisite stands to the Goal that would wait on it, read from the owner's current heads: the Goal's own series, one of its descendants through decomposition, a series that reaches the Goal through what each series waits on (its prerequisites and its children), or none of these.

- own
- descendant
- reachesWaiter
- unrelated

**Carried check**: What an owner import or a schema evolution checks of an owner's Goal rows, beside rows, references and pins.

- heads: The heads the rows leave, exactly as a live write keeps them (`prerequisiteRelationAdmitted`).
- revisions: Each version's recorded change against its state (`changeLeaves`).
- lineage: Each version's series, parent and follow-up.
- beforeFacts: Some order of commits meets the before-facts: what the rows prove committed before what.
- endedWaits: While ended waits are held, one of them has predecessors that keep the heads rule, and is discarded (`Causa.Prerequisites.written_history_discards_every_end`).
- starts: Each recorded start found its prerequisites Achieved (`startAdmitted`).
- forgotten: Every forgotten series is closed at its head, and no open head waits on one (`ForgetRestore.goalForgetAdmission`).
- forest: No open head stands under an Achieved or Abandoned parent head (`Causa.GoalForestInv.noOpenUnderClosed`), read from the heads alone.

**Achieve route**: The rule an achievement is admitted by for its writer: administration of the owner, which the write takes whenever the writer holds it, or else the writer's own Goal route.

- owner
- goal

**Evidence statement**: What a Goal version states about the evidence of its series.

- silent: Names nothing: the evidence in force stays.
- revise: Its list is the evidence from this version on.
- append: Its list follows the evidence in force, without repeating a handle already in force.

**Request match**: The durable request comparison made under the owner and request key. An edit's key is scoped to the Goal it edits, in a key space of its own, so no caller's key meets it; it is the same whichever authority admits the caller: authority is checked, not keyed.

- fresh
- exact
- different
- missingDeclaration
- earlierRelease

**Replay action**: Whether the replay may be returned, must be refused, or needs fresh admission.

- freshAdmission
- returnOriginal
- conflict
- refuse

**Decompose replay**: The replay status across a decomposition's complete request set. Each child's declaration names the whole ordered set, so children of different requests are never exact together.

- allFresh
- allExact
- mixed
- conflicting
- earlierRelease

**Replay field**: The durable parts compared for replay, separate from an episode's write-act binding.

- command
- expectedHead
- authorCategory
- sessionSelf
- writeAct

**Edit name**: What an edit calls its Goal.

- version
- series

**Edited version**: The version an edit is made from.

- named
- ofStoredRequest
- head

**Admission step**: The steps of Goal revision persistence, from owner fencing to target revalidation. The owner fence comes before a set, modify or decomposition admits the series it names as prerequisites, so a whole-owner erase either commits before the admission reads the heads or waits for the write's commit and erases what it wrote.

- fenceOwners
- admitRelations
- reserveFactIdentity
- lockLifecycleUnion
- lockGoalHeads
- revalidateTargets

**Change fact admission**: The publication admission for a fresh Goal revision.

- skip
- publish
- missingStamp

**Change fields**: The variant-specific payload fields of a Goal change.

- plain
- parent
- pause

**Trimmed display length**: The title or prompt’s length after trimming surrounding Unicode White_Space.

- blank
- withinBound
- oversized

**List text**: The three requests a Goal list accepts for its head rows.

- omitted
- withoutText
- withText

**Goal cue**: What brings a Goal that is no subject of its own into a recall.

- question: The question finds it as it finds a memory.
- unassigned: It has no motivation.
- assigned: A recalled Perspective head motivates it.
- none: Another Perspective motivates it.

**Head cause**: Why a Goal series' current head moved, as the host's goal-head port receives it: an ordinary write names its event; an import, a schema evolution and an erasure are told apart from every write.

- write
- import
- evolution
- erasure

**Head step**: How a head-moving step ends before its transaction commits.

- moved: Admitted, with the head row written and every guard passed.
- replay: An idempotent replay answers the original write and moves nothing.
- refused: A guard refused the step, which rolls back.

**Head port answer**: The course of a step that moved a head once its goal-head port was asked. The port is handed the step's moves alone, a value only storage builds, and holds no transaction; it answers with rows for the engine to insert or with a refusal.

- recorded: The port accepted, the engine ran every insert it asked for, and the rest of the step and its commit succeeded.
- rolledBack: The port accepted and the engine ran every insert, then a later check of the step or its commit failed.
- unrecorded: The port accepted and the engine could not run the inserts: a table the participant does not declare, or a statement the store refused or failed.
- refused: The port refused the step from its moves; it asks for no row.

**Head step end**: How a step that asked its goal-head port ends.

- committed: The head move and the host's rows commit together.
- refused: Nothing commits and the step's caller is refused by name.
- failed: Nothing commits and the step's caller meets the failure, never the host's refusal: inserts the engine could not run as an unavailable store naming their SQLSTATE alone, which no step retries; a later check or the commit with its own error.

**Head transaction**: The transaction a write of a head-moving step runs on.

- step: The transaction that moves the head.
- elsewhere: Any other transaction, connection or store.

**Head refusal answer**: What storage answers the caller of a step whose port refused.

- rule: The storage rule `goal_head_refused` with the host's sentence, which the protocol answers as `invalid_argument`.
- importRefusal: The import's own named refusal, carrying the host's sentence.
- internal: An internal storage fault, which no step answers a refusal with.

**birth state** = Active: Set and decomposition start each new series here.

**title max** = 240: The largest trimmed Goal title in characters.

**text max** = 20000: The largest trimmed Goal prompt in characters.

**pause reason max** = 1000: The largest trimmed Goal pause reason in characters.

**decompose child max** = 50: The largest number of children in one decompose request.

**decompose root key max** = 162: The root key character ceiling that leaves room for the child prefix, separators and largest index.

**decompose child prefix** = "goal\_decompose": The prefix of each child request key, followed by the root key and zero-based index.

**carried history** = \[heads, revisions, lineage, beforeFacts, endedWaits, starts, forgotten, forest]: An owner import judges the owner it imports, and a schema evolution each owner it touches, by these checks in this order, the first refusal refusing the whole: the heads exactly, and the history the rows carry by checks necessary for some order of commits to have left them, the ended waits judged only once the heads passed; a refusal proves no order of commits leaves the rows, and a pass certifies neither an order nor that a store wrote them. An evolution first checks every Goal's parent and lifecycle, and that no open head stands under a closed one, over the whole store, a precondition beside these per-owner checks.

**change note max** = 1000: The largest trimmed note on an achieve or an abandon in characters.

**change record** = "goal.change\_kind": Each Goal version records the change that wrote it, with a pause's disposition and reason and a closing note, in its own row and in the transaction that writes it, whether or not a change Fact is published, so its history needs no event consumer. A version stored before this rule reads as unrecorded: its change is not guessed and no text is copied into it from elsewhere.

**evidence declaration** = "goal.evidence\_t": Each Goal version's row pins only the evidence its own request declared, as `Causa.goal_evidence` and `Causa.goalDeclaredTargetIds` project it; a read of a version shows `Causa.replayEvidence` over its series up to that version.

**motivation declaration** = "goal.motivated\_by": The authoritative field behind the reverse index, with targets governed by `Causa.goal_motivations_valid`.

**operator authorship** = "system\_operator": Operators use their authorship category in the durable command and its replay identity.

**admission order** = \[fenceOwners, admitRelations, reserveFactIdentity, lockLifecycleUnion, lockGoalHeads, revalidateTargets]: Goal revision persistence steps, in order.

**default surroundings depth** = 1: The number of hops from a Goal when the reader omits depth. Explicit depths keep the walk bounds.

| goal state | is open | terminal | state label |
| --- | --- | --- | --- |
| Active | yes | no | "Active" |
| InProgress | yes | no | "InProgress" |
| Paused | yes | no | "Paused" |
| Achieved | no | yes | "Achieved" |
| Abandoned | no | yes | "Abandoned" |

- is open: Whether the series can take another version.
- terminal: Whether a Goal version requires a close Fact and ends its series.
- state label: The label projected on Goal reads.

**lifecycle**: Admission by existing head state, returning the new version state or the new child state for decomposition.

```mermaid
stateDiagram-v2
  state "Active" as s0
  state "InProgress" as s1
  state "Paused" as s2
  state "Achieved" as s3
  state "Abandoned" as s4
  s0 --> s0 : decompose
  s0 --> s0 : modify
  s0 --> s1 : start
  s0 --> s2 : pause (keep)
  s0 --> s2 : pause (discard)
  s0 --> s3 : achieve
  s0 --> s4 : abandon
  s1 --> s0 : decompose
  s1 --> s1 : modify
  s1 --> s0 : release
  s1 --> s2 : pause (keep)
  s1 --> s2 : pause (discard)
  s1 --> s3 : achieve
  s1 --> s4 : abandon
  s2 --> s0 : resume
  s2 --> s4 : abandon
```

| goal state | event | answer |
| --- | --- | --- |
| Active | set | refused: wrongState |
| Active | release | refused: wrongState |
| Active | resume | refused: wrongState |
| InProgress | set | refused: wrongState |
| InProgress | start | refused: wrongState |
| InProgress | resume | refused: wrongState |
| Paused | set | refused: wrongState |
| Paused | decompose | refused: wrongState |
| Paused | modify | refused: wrongState |
| Paused | start | refused: wrongState |
| Paused | release | refused: wrongState |
| Paused | pause (keep) | refused: wrongState |
| Paused | pause (discard) | refused: wrongState |
| Paused | achieve | refused: wrongState |
| Achieved | set | refused: wrongState |
| Achieved | decompose | refused: wrongState |
| Achieved | modify | refused: wrongState |
| Achieved | start | refused: wrongState |
| Achieved | release | refused: wrongState |
| Achieved | pause (keep) | refused: wrongState |
| Achieved | pause (discard) | refused: wrongState |
| Achieved | resume | refused: wrongState |
| Achieved | achieve | refused: wrongState |
| Achieved | abandon | refused: wrongState |
| Abandoned | set | refused: wrongState |
| Abandoned | decompose | refused: wrongState |
| Abandoned | modify | refused: wrongState |
| Abandoned | start | refused: wrongState |
| Abandoned | release | refused: wrongState |
| Abandoned | pause (keep) | refused: wrongState |
| Abandoned | pause (discard) | refused: wrongState |
| Abandoned | resume | refused: wrongState |
| Abandoned | achieve | refused: wrongState |
| Abandoned | abandon | refused: wrongState |

| event | command effect | prompt revision | parent revision | may carry note | follow revision | may declare evidence | change fields |
| --- | --- | --- | --- | --- | --- | --- | --- |
| set | additive (nonIdempotent) | replace | replace | no | replace | yes | plain |
| decompose | additive (nonIdempotent) | replace | replace | no | replace | yes | parent |
| modify | additive (nonIdempotent) | replace | carry | no | carry | yes | plain |
| start | additive (nonIdempotent) | carry | carry | no | carry | no | plain |
| release | additive (nonIdempotent) | carry | carry | no | carry | no | plain |
| pause (keep) | destructive (nonIdempotent) | carry | carry | no | carry | no | pause |
| pause (discard) | destructive (nonIdempotent) | carry | carry | no | carry | no | pause |
| resume | additive (nonIdempotent) | carry | carry | no | carry | no | plain |
| achieve | additive (nonIdempotent) | carry | carry | yes | carry | yes | plain |
| abandon | destructive (nonIdempotent) | carry | carry | yes | carry | no | plain |

- command effect: The effect each Goal command declares as its own tool action: pause may drop queued work and abandon ends the series, so both are destructive; none replays a keyless resend.
- prompt revision: Declaring writes supply a prompt and lifecycle changes carry the stored prompt byte for byte.
- parent revision: A child keeps the parent series chosen at birth alongside its exact parent dependency under `Causa.GoalStep`.
- may carry note: Only an achieve or an abandon may carry a note. The note belongs to the version that change writes; it names nothing, pins nothing and is never evidence.
- follow revision: A Goal follows up at most one Goal series, named at its set: a decomposition's child names none, and every later version keeps what the set named, so no change can add, move or drop it.
- may declare evidence: Which Goal operations can supply an evidence statement, always optional.
- change fields: Decomposition alone carries the parent revision and pause alone carries a pending disposition and reason.

| event | supplied | prerequisite revision | evidence statement |
| --- | --- | --- | --- |
| set | yes | replace | revise |
| set | no | replace | revise |
| decompose | yes | replace | revise |
| decompose | no | replace | revise |
| modify | yes | replace | revise |
| modify | no | carry | silent |
| start | yes | carry | silent |
| start | no | carry | silent |
| release | yes | carry | silent |
| release | no | carry | silent |
| pause (keep) | yes | carry | silent |
| pause (keep) | no | carry | silent |
| pause (discard) | yes | carry | silent |
| pause (discard) | no | carry | silent |
| resume | yes | carry | silent |
| resume | no | carry | silent |
| achieve | yes | carry | append |
| achieve | no | carry | append |
| abandon | yes | carry | silent |
| abandon | no | carry | silent |

- prerequisite revision: The Goal series a version waits on before it starts, named by stable series handles of its own owner: set and decomposition declare them at birth (none when omitted), a modify that supplies a list replaces them (`[]` clears), and a modify that omits them and every lifecycle change carry them.
- evidence statement: The statement each Goal change makes; `supplied` says the request carries an evidence list, an empty one included.

| prerequisite head | prerequisite readiness | prerequisite declarable | follow declarable |
| --- | --- | --- | --- |
| state (Active) | waiting | yes | no |
| state (InProgress) | waiting | yes | no |
| state (Paused) | waiting | yes | no |
| state (Achieved) | ready | yes | yes |
| state (Abandoned) | blocked | no | no |
| unreadable | blocked | no | no |

- prerequisite readiness: Only Achieved satisfies a prerequisite.
- prerequisite declarable: A declaration may name a series whose head is open or Achieved; an Abandoned, gone or unreadable one is refused, so only a deliberate revision removes or replaces it.
- follow declarable: A set may follow up a series of its own owner whose current head is Achieved, read in the set's admission before the series it waits on (`prerequisiteDeclarable`), so both hold at their later read; an open, Abandoned, gone or unreadable one is refused. Following up grants nothing, waits on nothing and reopens nothing.

| readiness | readiness | combine readiness |
| --- | --- | --- |
| ready | ready | ready |
| ready | waiting | waiting |
| ready | blocked | blocked |
| waiting | ready | waiting |
| waiting | waiting | waiting |
| waiting | blocked | blocked |
| blocked | ready | blocked |
| blocked | waiting | blocked |
| blocked | blocked | blocked |

- combine readiness: All-of readiness, folded from `ready` over each prerequisite's readiness: a blocked prerequisite outweighs a waiting one.

| readiness | start admitted | readiness label |
| --- | --- | --- |
| ready | yes | "Ready" |
| waiting | no | "Waiting" |
| blocked | no | "Blocked" |

- start admitted: `start` admits a Goal only when its prerequisites are ready, checked against current heads where the start commits; set, decompose, modify and the other changes ignore readiness.
- readiness label: The readiness label projected on Goal reads.

| prerequisite relation | prerequisite relation admitted |
| --- | --- |
| own | no |
| descendant | no |
| reachesWaiter | no |
| unrelated | yes |

- prerequisite relation admitted: A declaration names neither the Goal's own series, nor a series that reaches the Goal, which would close a cycle (an ancestor reaches it through its children), nor one through which the Goal, or a Goal already depending on it, would depend on its own descendant, directly or through other Goals (`Causa.Prerequisites.admitted_prerequisites_depend_on_no_descendant`); only an unrelated series is admitted.

| event | goal state | change leaves |
| --- | --- | --- |
| set | Active | yes |
| set | InProgress | no |
| set | Paused | no |
| set | Achieved | no |
| set | Abandoned | no |
| decompose | Active | yes |
| decompose | InProgress | no |
| decompose | Paused | no |
| decompose | Achieved | no |
| decompose | Abandoned | no |
| modify | Active | yes |
| modify | InProgress | yes |
| modify | Paused | no |
| modify | Achieved | no |
| modify | Abandoned | no |
| start | Active | no |
| start | InProgress | yes |
| start | Paused | no |
| start | Achieved | no |
| start | Abandoned | no |
| release | Active | yes |
| release | InProgress | no |
| release | Paused | no |
| release | Achieved | no |
| release | Abandoned | no |
| pause (keep) | Active | no |
| pause (keep) | InProgress | no |
| pause (keep) | Paused | yes |
| pause (keep) | Achieved | no |
| pause (keep) | Abandoned | no |
| pause (discard) | Active | no |
| pause (discard) | InProgress | no |
| pause (discard) | Paused | yes |
| pause (discard) | Achieved | no |
| pause (discard) | Abandoned | no |
| resume | Active | yes |
| resume | InProgress | no |
| resume | Paused | no |
| resume | Achieved | no |
| resume | Abandoned | no |
| achieve | Active | no |
| achieve | InProgress | no |
| achieve | Paused | no |
| achieve | Achieved | yes |
| achieve | Abandoned | no |
| abandon | Active | no |
| abandon | InProgress | no |
| abandon | Paused | no |
| abandon | Achieved | no |
| abandon | Abandoned | yes |

- change leaves: The states a version a change wrote can stand in: those the lifecycle admits that change into from some state, a decomposition's being its child's. A stored change and its version's state agree on this wherever the version comes from, a write, an import or a schema evolution, so a recorded `start` stands only on an InProgress version and a recorded `pause` only on a Paused one. An unrecorded version names no change and is held to nothing here.

| reads this | reads other | relation shown |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- relation shown: A relation between two Goal series reaches a reader only when the reader reads both ends: a read shows the other end of a follow-up, in either direction, only when it can read that series, and says nothing about one it cannot.

| goal state | head | children closed | closable |
| --- | --- | --- | --- |
| Active | yes | yes | yes |
| Active | yes | no | no |
| Active | no | yes | no |
| Active | no | no | no |
| InProgress | yes | yes | yes |
| InProgress | yes | no | no |
| InProgress | no | yes | no |
| InProgress | no | no | no |
| Paused | yes | yes | no |
| Paused | yes | no | no |
| Paused | no | yes | no |
| Paused | no | no | no |
| Achieved | yes | yes | no |
| Achieved | yes | no | no |
| Achieved | no | yes | no |
| Achieved | no | no | no |
| Abandoned | yes | yes | no |
| Abandoned | yes | no | no |
| Abandoned | no | yes | no |
| Abandoned | no | no | no |

- closable: Whether a Goal version can be closed by achievement now: it is its series' current head, Active or InProgress, and every child series is closed, those its reader cannot see included.

| closable | achieve route | admitted | grant works | completion offered |
| --- | --- | --- | --- | --- |
| yes | owner | yes | yes | yes |
| yes | owner | yes | no | yes |
| yes | owner | no | yes | no |
| yes | owner | no | no | no |
| yes | goal | yes | yes | yes |
| yes | goal | yes | no | no |
| yes | goal | no | yes | no |
| yes | goal | no | no | no |
| no | owner | yes | yes | no |
| no | owner | yes | no | no |
| no | owner | no | yes | no |
| no | owner | no | no | no |
| no | goal | yes | yes | no |
| no | goal | yes | no | no |
| no | goal | no | yes | no |
| no | goal | no | no | no |

- completion offered: A Goal read offers its reader the achievement of the exact version it shows when that version is closable and the route the write would take admits the reader: on the owner route the owner gate and, for a role held through stored Group membership, that membership met with the sealed role still administering the owner, as the write reads it again where it commits (`Proxiima.OwnerAuthority.recheckedAtCommit`); on the Goal route an admitted principal holding a current Goal grant that works the Goal. Nothing is read per Goal and no new right is made: `false` names no reason, no hidden child and no count, and `true` authorizes nothing, since the write checks every condition again where it commits.

| achieved | non empty | cleared | row statement |
| --- | --- | --- | --- |
| yes | yes | yes | append |
| yes | yes | no | append |
| yes | no | yes | append |
| yes | no | no | append |
| no | yes | yes | revise |
| no | yes | no | revise |
| no | no | yes | revise |
| no | no | no | silent |

- row statement: The statement a stored row makes, read from the row alone: an Achieved row appends; otherwise a non-empty list or a cleared mark revises, and anything else is silent.

| request match | request replay |
| --- | --- |
| fresh | freshAdmission |
| exact | returnOriginal |
| different | conflict |
| missingDeclaration | conflict |
| earlierRelease | refuse |

- request replay: Fresh requests enter admission, exact replays return the original, and differing or undeclared requests conflict. A declaration of the same verb an earlier release stored in another shape cannot be compared, so its request is refused: neither replayed nor a conflict. Another verb under the key is a different request.

| decompose replay | decompose replay |
| --- | --- |
| allFresh | freshAdmission |
| allExact | returnOriginal |
| mixed | conflict |
| conflicting | conflict |
| earlierRelease | refuse |

- decompose replay: Decomposition admits the whole request set or answers its whole replay; a child an earlier release stored refuses the set.

| replay field | replay identity |
| --- | --- |
| command | yes |
| expectedHead | yes |
| authorCategory | yes |
| sessionSelf | no |
| writeAct | no |

- replay identity: Replay seals the command, including any pause disposition and reason, and excludes attempt attribution.

| edit name | key stored | edited version |
| --- | --- | --- |
| version | yes | named |
| version | no | named |
| series | yes | ofStoredRequest |
| series | no | head |

- edited version: An edit that names a version is made from that one, and a request not stored before is refused unless that is the head. One that names the series is made from the head as it stands; where its key is stored for an edit of that series (`keyStored`), it is made from the version that request was, so that a repeated request meets its own answer and not a changed one.

| listenable | stamped | publish change fact |
| --- | --- | --- |
| yes | yes | publish |
| yes | no | missingStamp |
| no | yes | skip |
| no | no | skip |

- publish change fact: A listenable fresh revision emits a change Fact when stamped and is refused without a stamp.

| reads facts | reads goals | change fact read |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- change fact read: A goal-change Fact names Goal versions, so it is read where its owner's Facts and Goals both are; it is written at its Goal's owner and, like the Goal, never transfers. It is no pin target, so no row stored under this rule names it to a reader this rule refuses, after an erase or from another owner or store: an origin, reference, fork anchor or Goal evidence naming one is refused, whether declared, carried into a revision or copied by a fork or a migration, and a certified read of one is not kept. Only a row stored before this rule keeps such a pin, as that original row and in the field that held it.

| trimmed display length | display admitted |
| --- | --- |
| blank | no |
| withinBound | yes |
| oversized | no |

- display admitted: The Rust input boundary uses str::trim, counts the remaining Unicode scalar values and admits a title, prompt or pause reason with length from one through its field limit.

| explicit space | same owner | edit space matches |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | yes |
| no | no | yes |

- edit space matches: An edit uses the named Goal's owner and an explicit space can only narrow that selection.

| list text | full list rows |
| --- | --- |
| omitted | no |
| withoutText | no |
| withText | yes |

- full list rows: Of the same readable heads, only an explicit request for text gives the complete rows.

| filter omitted | in canonical set | state filter |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- state filter: Goal queries select every state when the filter is omitted, otherwise the union of the supplied labels.

| goal cue | live | recall goal |
| --- | --- | --- |
| question | yes | yes |
| question | no | yes |
| unassigned | yes | yes |
| unassigned | no | no |
| assigned | yes | yes |
| assigned | no | no |
| none | yes | no |
| none | no | no |

- recall goal: Besides its subjects, a recall includes a Goal the question finds in any state, and the others only while they are Active or InProgress.

| head cause | prior | current | head move shape |
| --- | --- | --- | --- |
| write (set) | yes | yes | no |
| write (set) | yes | no | no |
| write (set) | no | yes | yes |
| write (set) | no | no | no |
| write (decompose) | yes | yes | no |
| write (decompose) | yes | no | no |
| write (decompose) | no | yes | yes |
| write (decompose) | no | no | no |
| write (modify) | yes | yes | yes |
| write (modify) | yes | no | no |
| write (modify) | no | yes | no |
| write (modify) | no | no | no |
| write (start) | yes | yes | yes |
| write (start) | yes | no | no |
| write (start) | no | yes | no |
| write (start) | no | no | no |
| write (release) | yes | yes | yes |
| write (release) | yes | no | no |
| write (release) | no | yes | no |
| write (release) | no | no | no |
| write (pause (keep)) | yes | yes | yes |
| write (pause (keep)) | yes | no | no |
| write (pause (keep)) | no | yes | no |
| write (pause (keep)) | no | no | no |
| write (pause (discard)) | yes | yes | yes |
| write (pause (discard)) | yes | no | no |
| write (pause (discard)) | no | yes | no |
| write (pause (discard)) | no | no | no |
| write (resume) | yes | yes | yes |
| write (resume) | yes | no | no |
| write (resume) | no | yes | no |
| write (resume) | no | no | no |
| write (achieve) | yes | yes | yes |
| write (achieve) | yes | no | no |
| write (achieve) | no | yes | no |
| write (achieve) | no | no | no |
| write (abandon) | yes | yes | yes |
| write (abandon) | yes | no | no |
| write (abandon) | no | yes | no |
| write (abandon) | no | no | no |
| import | yes | yes | no |
| import | yes | no | no |
| import | no | yes | yes |
| import | no | no | no |
| evolution | yes | yes | yes |
| evolution | yes | no | yes |
| evolution | no | yes | yes |
| evolution | no | no | no |
| erasure | yes | yes | no |
| erasure | yes | no | yes |
| erasure | no | yes | no |
| erasure | no | no | no |

- head move shape: Whether a head move of a cause may name a prior head and a current head. A set or a decomposition starts a series and an import brings one in, so neither has a prior; every other write moves a head that stays; an erasure removes whole series only, so it never leaves a head; an evolution replaces a head, starts a target series or retires a source one. No move names neither.

| head step | head port called |
| --- | --- |
| moved | yes |
| replay | no |
| refused | no |

- head port called: The goal-head port runs once for a step that moved a head, on that step's own transaction after its guards and before its commit, so a refusal, inserts the engine cannot run or a later failure roll back the move and the host's rows together (`Proxiima.Goals.headPortEnd`); a replay or a guard's refusal never asks it, while a port's refusal ends a step that had moved, and no outbox, delivery or clock stands between the move and the host. Moves of one series commit in a chain, each naming as prior the head the one before it left, so a host orders each against its own log by comparing its prior with the head it keeps (`Causa.HeadMoves.chained_append`, `Causa.HeadMoves.swapped_moves_do_not_chain`).

| head port answer | head port end | head recording runs |
| --- | --- | --- |
| recorded | committed | step |
| rolledBack | failed | step |
| unrecorded | failed | step |
| refused | refused | — |

- head port end: A step commits only when the port accepted, the engine ran every insert and nothing after it failed; a refusal ends it refused; inserts the engine could not run, or a later failure, fail it. A lost reply to the commit leaves the outcome unknown to the caller and is outside this decision.
- head recording runs: The engine runs an accepted answer's inserts itself, on the transaction that moves the head; a refusal runs none.

| head step end | commits |
| --- | --- |
| committed | yes |
| refused | no |
| failed | no |

- commits: Whether a step's end commits its head move.

| head transaction | step commits | survives step |
| --- | --- | --- |
| step | yes | yes |
| step | no | no |
| elsewhere | yes | yes |
| elsewhere | no | yes |

- survives step: Whether a write is durable once the step ends: on the step's transaction it shares the step's fate, elsewhere it outlives a rollback.

| head cause | head refusal answer |
| --- | --- |
| write (set) | rule |
| write (decompose) | rule |
| write (modify) | rule |
| write (start) | rule |
| write (release) | rule |
| write (pause (keep)) | rule |
| write (pause (discard)) | rule |
| write (resume) | rule |
| write (achieve) | rule |
| write (abandon) | rule |
| import | importRefusal |
| evolution | rule |
| erasure | rule |

- head refusal answer: A port's refusal reaches the caller of every head-moving step by name: an import names it among its own refusals, and a Goal write, a schema evolution and an erasure answer the storage rule.

✗ **achieve needs an achieved child**, rejected: An abandoned child leaves the parent free to close.

`Proxiima.Goals.GoalState.Abandoned.isOpen = false`

✓ **abandoned prerequisite never starts**: An Abandoned prerequisite keeps its dependent from starting whatever the others say.

`∀ (r : Proxiima.Goals.Readiness), Proxiima.Goals.startAdmitted (Proxiima.Goals.combineReadiness r (Proxiima.Goals.prerequisiteReadiness (Proxiima.Goals.PrerequisiteHead.state Proxiima.Goals.GoalState.Abandoned))) = false`

✓ **noted changes are terminal**: A note closes its series: only a terminal change carries one.

`∀ (e : Proxiima.Goals.Event), Proxiima.Goals.mayCarryNote e = true → e = Proxiima.Goals.Event.achieve ∨ e = Proxiima.Goals.Event.abandon`

✓ **change leaves is lifecycle**: The table is the lifecycle's: a set stands where a series starts, and any other change in a state exactly when some state admits it into that one.

`∀ (e : Proxiima.Goals.Event) (s : Proxiima.Goals.GoalState), Proxiima.Goals.changeLeaves e s = true ↔ e = Proxiima.Goals.Event.set ∧ s = Proxiima.Goals.birthState ∨ Proxiima.Goals.lifecycle Proxiima.Goals.GoalState.Active e = Except.ok s ∨ Proxiima.Goals.lifecycle Proxiima.Goals.GoalState.InProgress e = Except.ok s ∨ Proxiima.Goals.lifecycle Proxiima.Goals.GoalState.Paused e = Except.ok s ∨ Proxiima.Goals.lifecycle Proxiima.Goals.GoalState.Achieved e = Except.ok s ∨ Proxiima.Goals.lifecycle Proxiima.Goals.GoalState.Abandoned e = Except.ok s`

✓ **start never leaves active**: A recorded `start` never stands on an Active version.

`Proxiima.Goals.changeLeaves Proxiima.Goals.Event.start Proxiima.Goals.GoalState.Active = false`

✓ **follow declarable outlasts lifecycle**: A follow-up read declarable stays so through any change its series can take, since Achieved takes none: a set that reads it before its prerequisites holds both where they are read.

`∀ (s s' : Proxiima.Goals.GoalState) (e : Proxiima.Goals.Event), Proxiima.Goals.followDeclarable (Proxiima.Goals.PrerequisiteHead.state s) = true → Proxiima.Goals.lifecycle s e = Except.ok s' → Proxiima.Goals.followDeclarable (Proxiima.Goals.PrerequisiteHead.state s') = true`

✓ **closable admits achieve**: A closable version is one the lifecycle lets an achieve close.

`∀ (s : Proxiima.Goals.GoalState), Proxiima.Goals.closable s true true = true → Proxiima.Goals.lifecycle s Proxiima.Goals.Event.achieve = Except.ok Proxiima.Goals.GoalState.Achieved`

✓ **paused never closable**: A paused Goal is never closable, whatever its children.

`∀ (head childrenClosed : Bool), Proxiima.Goals.closable Proxiima.Goals.GoalState.Paused head childrenClosed = false`

✓ **offered only when closable**: Completion is offered only for a closable version.

`∀ (c : Bool) (r : Proxiima.Goals.AchieveRoute) (a g : Bool), Proxiima.Goals.completionOffered c r a g = true → c = true`

✓ **evidence stated only where declarable**: Only a change that may declare evidence states any.

`∀ (e : Proxiima.Goals.Event) (supplied : Bool), Proxiima.Goals.evidenceStatement e supplied ≠ Proxiima.Goals.EvidenceStatement.silent → Proxiima.Goals.mayDeclareEvidence e = true`

✓ **short reads by default**: By default the list leaves out detail and surroundings reach direct neighbours only. A deeper walk remains available.

`Proxiima.Goals.fullListRows Proxiima.Goals.ListText.omitted = false ∧ Proxiima.Goals.defaultSurroundingsDepth = 1 ∧ Proxiima.Goals.defaultSurroundingsDepth < Proxiima.Edges.maxWalkDepth`

✓ **every head move names a head**: No admitted move names neither a prior nor a current head.

`∀ (c : Proxiima.Goals.HeadCause), Proxiima.Goals.headMoveShape c false false = false`

✓ **head recording stays on the step**: The recording never leaves the step's transaction.

`∀ (a : Proxiima.Goals.HeadPortAnswer), Proxiima.Goals.headRecordingRuns a ≠ some Proxiima.Goals.HeadTransaction.elsewhere`

✓ **only a head refusal records nothing**: Every accepted answer's inserts run; only a refusal runs none.

`∀ (a : Proxiima.Goals.HeadPortAnswer), Proxiima.Goals.headRecordingRuns a = none ↔ a = Proxiima.Goals.HeadPortAnswer.refused`

✓ **head recording shares the moves fate**: What the host's inserts wrote is durable exactly when the head move is, so nothing of them survives a refused or failed step.

`∀ (a : Proxiima.Goals.HeadPortAnswer) (t : Proxiima.Goals.HeadTransaction), Proxiima.Goals.headRecordingRuns a = some t → Proxiima.Goals.survivesStep t (Proxiima.Goals.headPortEnd a).commits = (Proxiima.Goals.headPortEnd a).commits`

✓ **a write elsewhere outlives a rolled back step**: A write elsewhere would outlive a step that rolled back after recording, which is what the theorems above exclude.

`Proxiima.Goals.survivesStep Proxiima.Goals.HeadTransaction.elsewhere (Proxiima.Goals.headPortEnd Proxiima.Goals.HeadPortAnswer.rolledBack).commits = true`

✓ **a head step commits only recorded**: A step commits exactly when the port accepted, every insert ran and nothing after it failed.

`∀ (a : Proxiima.Goals.HeadPortAnswer), (Proxiima.Goals.headPortEnd a).commits = true ↔ a = Proxiima.Goals.HeadPortAnswer.recorded`

✓ **only a head refusal ends refused**: The caller is refused by name exactly when the port refused: a store failure never reads as the host's refusal, and the host's refusal never as a store failure.

`∀ (a : Proxiima.Goals.HeadPortAnswer), Proxiima.Goals.headPortEnd a = Proxiima.Goals.HeadStepEnd.refused ↔ a = Proxiima.Goals.HeadPortAnswer.refused`

✓ **no head refusal is internal**: No step answers a port's refusal as an internal fault.

`∀ (c : Proxiima.Goals.HeadCause), Proxiima.Goals.headRefusalAnswer c ≠ Proxiima.Goals.HeadRefusalAnswer.internal`

✓ **only an import names the refusal its own**: An import, and only an import, answers in the import's own refusals.

`∀ (c : Proxiima.Goals.HeadCause), Proxiima.Goals.headRefusalAnswer c = Proxiima.Goals.HeadRefusalAnswer.importRefusal ↔ c = Proxiima.Goals.HeadCause.import`

## Holder caps

**Space kind**: The kind of owner whose space holds a memory.

- personal
- group

**Writer role**: Whether the writer of a series' current version is a registered person with a role in the group, read from the flat role projection, so a member of a group below counts as a member above; a role held by an id that is no registered person is no role here.

- member
- notMember

**Group account**: Whether the host named an account for the group.

- named
- unnamed

**Holder**: Whom a live memory counts against.

- spaceOwner: The person whose own space holds it.
- writer: The writer of the series' current version.
- account: The person the host named as the group's account.
- nobody: No one: the group names no account.

**Admin row write**: A write to the direct membership row of a person in a group.

- endOrLowerAdmin: Deleting the person's direct `admin` row, or replacing it with a lower relation.
- other: Any other row write.

**Cap change**: A change of one holder's or one space's cap.

- firstCap: The store's first cap, of a holder or a space.
- furtherCap: A cap set while another holder or space has one.
- lastLift: Lifting the store's last cap.
- furtherLift: Lifting a cap while another holder or space keeps one.

**Counter work**: What a cap change does to the counters.

- census: Count the whole store, with every write excluded.
- none
- dropCounters: Delete every counter.

**Write lock**: The locks a memory write takes at commit, in order.

- capRegime: The cap regime, shared.
- series: The series' head row, so two reconciles of one series run one after the other.
- spaceTree: The group tree of each space the series is in or leaves, shared: membership writers and the naming of an account hold it exclusively, so who holds the transaction's own series cannot change between its check and its commit.
- counters: The counters: the total of each space the series leaves or enters, in id order, before its pairs and blobs, so two changes in one space wait on its total and never on each other; then a note of the change for the check.
- holders: At the check, once for the transaction: each capped holder it raised, resolved then, exclusively and in id order. A change of roles and the naming of an account hold the holders they move counts between, so what the check reads of a holder cannot change before the commit.
- check: The commit-time check of each holder the transaction raised.

**Batch lock**: The locks a host's call that changes several membership rows at once takes before its first row changes: an emptying of a group, whose members, subgroups and account go in one call, and a move of a group from its parent to another.

- tree: The trees the rows sit in, and the tree a move enters, in id order.
- ownerKinds: The owner kind of each direct member and subgroup an emptying ends, or of the moved group and the group it enters, in id order.
- projections: The role projection key of each person with a role in the emptied or moved group, in id order.
- holders: In one batch in id order: each of those people as a holder, and the account of every group they hold a role in before or after the change, which it moves counts between.
- rows: The member rows, the subgroup edges and the account, which take no new key.

**Holding range**: The index ranges a holder's holdings are read from; none grows with memories or with departed writers.

- ownSpace: The total of the holder's own space.
- asMember: The counters of the holder as a writer, in groups where they have a role.
- asAccount: Each group the holder is the account of: its total minus the counters of its current members.

**Byte charge**: What a file's bytes are charged to.

- perSpaceAndWriter: Each space and writer whose live memories cite it, once per pair.
- perHolder: Once per holder.

**Holder event**: How a transaction's events reached one holder.

- adds: A new version, a restore, a transfer in or a repointed file.
- settles: A forget, an erase, a handle move, a repointed head, or anything a schema evolution writes.

**Committed by**: Who commits a transaction that changed what a holder holds.

- theEnginesCommit: The engine's own commit, and a host's that goes through `commit_with_holder_caps`.
- theHostsOwnCommit: A host's own commit of its own transaction.

**Commit does**: What a commit does with what a holder holds.

- counts: The counters follow the rows.
- refuses over cap: A holder the transaction raised and leaves over its cap is refused.

**write lock order** = \[capRegime, series, spaceTree, counters, holders, check]: Every memory write takes its locks in this order.

**batch lock order** = \[tree, ownerKinds, projections, holders, rows]: A batch takes every key its row changes need, a kind at a time in this order, before the first row changes. One row change after another would take each one's keys a batch at a time: holding one person as a holder, it would wait for the next, while a writer whose one edge names both in the other order holds the next and waits for the first. A move would hold its people while it waits for the accounts of the groups it enters.

**holding ranges** = \[ownSpace, asMember, asAccount]: A holder's holdings are the sum of the three ranges.

**byte charge** = perSpaceAndWriter: A file cited by two writers in one space is charged to each pair, so a departure moves bytes as it moves memories and a space's total is the sum of its pairs.

| space kind | writer role | group account | holder of |
| --- | --- | --- | --- |
| personal | member | named | spaceOwner |
| personal | member | unnamed | spaceOwner |
| personal | notMember | named | spaceOwner |
| personal | notMember | unnamed | spaceOwner |
| group | member | named | writer |
| group | member | unnamed | writer |
| group | notMember | named | account |
| group | notMember | unnamed | nobody |

- holder of: A person's own space counts against that person whoever wrote. In a group a series counts against the writer of its current version while the writer has a role there, and otherwise against the group's account: a departed member, a writer that is a group and one that is no registered owner alike. A revision moves the series to the reviser (`Proxiima.Identity.versionWriter`).

**admin row write admitted**: An account holds a direct `admin` row in its group: the host names one only among them, and while a person is the account, ending or lowering that row is refused, both by the name `group_account_admin`, so no edit of a role moves a count. Naming another account first, or clearing it, lets the row write through.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s1 : endOrLowerAdmin
  s0 --> s0 : other
  s1 --> s0 : endOrLowerAdmin
  s1 --> s0 : other
```

| cap change | counter work |
| --- | --- |
| firstCap | census |
| furtherCap | none |
| lastLift | dropCounters |
| furtherLift | none |

- counter work: A store with no cap writes no counter; a capped store keeps counters per space and writer and a total per space, so a write costs two counter updates whatever its holder holds. The store's first cap counts the store and its last lift drops the counters, with the transaction's own notes of them. Every cap change holds the cap regime exclusively, so a census never runs beside a write that saw an uncapped store and no cap changes between a write's reconcile and its check.

| holder event | raised | over cap | holder cap refuses |
| --- | --- | --- | --- |
| adds | yes | yes | yes |
| adds | yes | no | no |
| adds | no | yes | no |
| adds | no | no | no |
| settles | yes | yes | no |
| settles | yes | no | no |
| settles | no | yes | no |
| settles | no | no | no |

- holder cap refuses: The commit-time check refuses a holder only when the transaction added for it, its own changes raised the holder's count, and the holder ends over the cap; a holder over a lowered cap can still shrink, and a departure that puts an account over its cap refuses its next adding write and no forget. A space cap, which bounds the live memories one space holds whoever holds them, refuses a capped space by the same rule, read from the space's total. The check takes no lock for it: the transaction holds that total since its `counters` step, so concurrent writers of one space count one after the other and a batch is counted whole, and neither leaves a space over its cap.

| committed by | commit does |
| --- | --- |
| theEnginesCommit | counts: yes, refuses over cap: yes |
| theHostsOwnCommit | counts: yes, refuses over cap: no |

- commit does: The counters follow the rows at every commit; only the engine's commit refuses. A host that redoes a state it had already accepted commits it itself: the holder then stands over its cap as after a departure, and its next adding write is refused.

✓ **every commit counts**: Whoever commits, the counters equal what the rows hold.

`∀ (by_ : Proxiima.HolderCaps.CommittedBy), (Proxiima.HolderCaps.commitDoes by_).counts = true`

✓ **a hosts own commit refuses nothing**: A host that commits its own transaction is refused by no cap.

`(Proxiima.HolderCaps.commitDoes Proxiima.HolderCaps.CommittedBy.theHostsOwnCommit).refusesOverCap = false`

## Host state

**Registration**: Participant registration accumulated across runtime configuration layers.

- absent
- single
- duplicate

**Unit kind**: The unit's authority at the ordinary host-state entry point.

- ordinary
- maintenance
- goalWork
- system

**Admission**: The gate used by the ordinary host-state entry point.

- factWrite
- fixedOwner
- erasedOwner
- refuse

**Dispatch result**: Results of dispatch after the write session has opened.

- permitted
- alreadyApplied
- refused
- storageFault
- invalidReply
- cancelled

**Unit session step**: Where a unit meets the database.

- begin
- write
- readOrLock
- hostStateCallback
- commit

**unit retried whole** = \[begin, write, readOrLock, hostStateCallback, commit]: A unit commits once and cannot replay its writes, so a transient conflict the database detects on its session, a deadlock (`40P01`), a serialization failure (`40001`) or a lock wait past its bound (`55P03`), answers `capacity_exhausted` at every one of these steps, a series erase's write included; the unit itself is not run again, and a fresh unit runs the work again only if the caller retries. Any other storage failure keeps the step's own answer. A unit that two lock orders cross, such as a first registration after an authority read (`Proxiima.SchemaEvolution.eraseFenceOrder`) or an origin check after the unit's own fence (`Proxiima.Publication.originCheckOrder`), costs its caller one such retry.

| registration | registration | merge registration |
| --- | --- | --- |
| absent | absent | absent |
| absent | single | single |
| absent | duplicate | duplicate |
| single | absent | single |
| single | single | duplicate |
| single | duplicate | duplicate |
| duplicate | absent | duplicate |
| duplicate | single | duplicate |
| duplicate | duplicate | duplicate |

- merge registration: A participant is optional, and a second registration anywhere is a duplicate.

| unit kind | command admission |
| --- | --- |
| ordinary | factWrite |
| maintenance | fixedOwner |
| goalWork | refuse |
| system | erasedOwner |

- command admission: Ordinary commands require Fact-write authority, maintenance commands require the fixed owner, and goal work uses its own verbs. A system unit admits commands only after its series erase kept its transaction, and only of the owner it erased, so a host deletes its own rows about the erased series in the erase's transaction.

| dispatch result | dispatch leaves unit usable |
| --- | --- |
| permitted | yes |
| alreadyApplied | yes |
| refused | yes |
| storageFault | no |
| invalidReply | no |
| cancelled | no |

- dispatch leaves unit usable: Business outcomes leave the shared unit usable; storage faults, a malformed reply or cancellation poison it.

## Identity

**Series kind**: The kind of series whose versions align with its head.

- memory
- goal

**Head field**: The catalog fields shared by all versions of a series.

- handle
- owner
- kind
- schema

**Schema record**: Records whose stored schema selects the typed shape.

- memoryVersion
- goalVersion
- blob

**Schema authority**: The source of a record's schema tag.

- memoryCatalog
- goalCatalog
- blob

**Writer attribution**: An admission stores the attested writer separately from its owner and credential subject.

- by: The attested principal UUID.
- via: An optional attested caller UUID.

**Writer event**: Events that capture or retain writer attribution.

- admission
- revision
- replay
- transfer
- forget
- restore

**Writer source**: Whether an event takes its writer from the request or the version.

- attested
- stored

**Owner scoped content**: The owner, schema and hash that key Content.

- owner
- schema
- hash

**Content reference**: Which admissions still name a Content row.

- live
- forgottenOnly
- absent

**Receipt field**: The ordered components of a Fact receipt digest.

- source
- owner
- payload

**Mint clock**: The clock relative to the greater of the last mint and the supplied revision floor.

- aheadOrUnbound
- atOrBehind

**Counter space**: Whether another counter fits in the chosen logical millisecond.

- available
- exhausted

**Mint step**: Where the shared generator mints the next admission.

- reseedAtClock
- incrementCounter
- reseedNextMillisecond

**Mint range**: Range of the clock or the logical millisecond selected for admission.

- fits
- overflow

**Mint refusal**: The refusal of a timestamp outside the admission ID range.

- timestampOverflow

**Imported id**: An ID an owner import brings, including a pin target absent from the stream.

- memoryVersion
- goalVersion
- conversationEraseBound
- pinEndpoint

**Store number state**: The persisted store number relative to the configured number.

- absent
- matching
- different

**Store number event**: Operations that open a numbered store.

- migrate
- validate

**Store number action**: The result of applying the configured number.

- persist
- useExisting
- requireMigration
- refuseMismatch

**receipt fields** = \[source, owner, payload]: The ordered components of a Fact receipt digest.

**uuid timestamp bits** = 48: Timestamp width in the time-ordered UUIDv8 layout, in milliseconds since the Unix epoch.

**uuid counter bits** = 12: Counter width in the time-ordered UUIDv8 layout.

| memory | goal | erased | admission id available |
| --- | --- | --- | --- |
| yes | yes | yes | no |
| yes | yes | no | no |
| yes | no | yes | no |
| yes | no | no | no |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | yes |

- admission id available: An admission ID is available only when absent from both spines and the retained erase witnesses.

| series kind | series contract |
| --- | --- |
| memory | \[handle, owner, schema, kind] |
| goal | \[handle, owner, schema] |

- series contract: The fields shared by the versions and head of each series kind.

| schema record | schema authority |
| --- | --- |
| memoryVersion | memoryCatalog |
| goalVersion | goalCatalog |
| blob | blob |

- schema authority: Memory validates its version's schema against the catalog, Goal stamps or validates it there, and Blob carries its own schema.

| writer event | version writer |
| --- | --- |
| admission | attested |
| revision | attested |
| replay | stored |
| transfer | stored |
| forget | stored |
| restore | stored |

- version writer: Each new version captures its own writer, and replay, transfer, forget and restore keep stored authorship.

| content reference | collect content |
| --- | --- |
| live | no |
| forgottenOnly | no |
| absent | yes |

- collect content: Collect Content only once no live or forgotten admission names it.

| mint clock | counter space | mint range | monotonic mint |
| --- | --- | --- | --- |
| aheadOrUnbound | available | fits | reseedAtClock |
| aheadOrUnbound | available | overflow | refused: timestampOverflow |
| aheadOrUnbound | exhausted | fits | reseedAtClock |
| aheadOrUnbound | exhausted | overflow | refused: timestampOverflow |
| atOrBehind | available | fits | incrementCounter |
| atOrBehind | available | overflow | refused: timestampOverflow |
| atOrBehind | exhausted | fits | reseedNextMillisecond |
| atOrBehind | exhausted | overflow | refused: timestampOverflow |

- monotonic mint: A mint advances past the revision floor and the last mint, even when the clock stalls.

| imported id | past bound | import id time allowed |
| --- | --- | --- |
| memoryVersion | yes | no |
| memoryVersion | no | yes |
| goalVersion | yes | no |
| goalVersion | no | yes |
| conversationEraseBound | yes | no |
| conversationEraseBound | no | yes |
| pinEndpoint | yes | yes |
| pinEndpoint | no | yes |

- import id time allowed: An owner import is refused before any of its rows is written if a mint floor it brings lies more than `Proxiima.Memory.futureOccurrenceMinutes` ahead of the database clock, and the refusal names the greatest one. An absent pin target sets no floor.

| store number state | store number event | store number lifecycle |
| --- | --- | --- |
| absent | migrate | persist |
| absent | validate | requireMigration |
| matching | migrate | useExisting |
| matching | validate | useExisting |
| different | migrate | refuseMismatch |
| different | validate | refuseMismatch |

- store number lifecycle: The first migration persists the number and subsequent migrations, serving and maintenance require agreement.

| same handle | nondecreasing | publication counter update |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- publication counter update: Publication counters retain their series handle and never regress.

## Memory

**Kind**: The three layers of the Memory spine.

- Fact: An admitted observation.
- Abstraction: A typed pattern derived from admitted inputs.
- Perspective: A derived stance or an interpretation.

**Entity kind**: The layers of Memory and the separate Goal spine.

- Fact
- Abstraction
- Perspective
- Goal

**Version change**: The lifecycle surfaces that can change a stored admission or its equivalent storage pointers.

- observationOrRevision
- forgetOrRestore
- ownerTransfer
- capturedSchemaEvolution

**Version action**: How each operation acts on the stored admission.

- appendVersion
- updateLifecycle
- updateOwnerAndEquivalentPointers
- applyCapturedMapping

**Revision action**: What a revision that names a version of its series does.

- replayStoredVersion
- refuseMovedHead: Write nothing and name the version that is the head.
- appendVersion

**Derived head action**: The action for a deterministic derived-series head probe.

- replayStoredVersion
- refuseReferenceDrift
- appendVersion
- probeForgotten

**Occurrence source**: Where an admission's occurrence time comes from when it has one.

- supplied
- admissionTime

**Conversation tool**: The tool a conversation turn was typed in.

- claudeCode
- codex
- grok
- t3Code
- unknown

**Conversation prefix**: What stands before the first slash of a conversation ID.

- claudeCode
- codex
- grok
- t3Code
- unlisted: A name that `conversationTools` does not list.
- absent: The ID has no slash.

**Stateful version**: Version states in the caller's readable view of a series.

- latestReadable
- latestReadableTombstone
- forgotten
- olderReadable

**Interpretation key field**: The ordered components of the deterministic interpretation handle.

- destinationNamespace
- operatorLabel
- claim
- confidence
- localSubjectVersions
- sortedRemoteSubjectHandles

**Operator phase**: Stages that derive a Memory or a Goal from admitted inputs.

- ToA
- AtoP
- AtoGoal

**conversation tools** = \["claude-code", "codex", "grok", "t3-code"]: The prefixes that name a tool, spelled as the senders of its conversations write them.

**future occurrence minutes** = 5: The greatest allowed future occurrence offset, in minutes relative to the admission clock.

**occurrence quantum nanoseconds** = 1000: The UTC occurrence precision in nanoseconds per stored tick.

**title max** = 240: The largest trimmed title in characters for remembered notes and core derivations.

**body max** = 20000: The largest trimmed body in characters for remembered notes, core derivations and recorded utterances.

**claim max** = 1000: The largest trimmed interpretation claim in characters.

**subject max** = 64: The largest raw interpretation subject list.

**confidence max** = 100: The highest admitted confidence on the inclusive interpretation scale.

**confidence default** = 80: The interpretation confidence used when the tool receives no score.

**interpretation key** = \[destinationNamespace, operatorLabel, claim, confidence, localSubjectVersions, sortedRemoteSubjectHandles]: The ordered components of the deterministic interpretation handle.

| entity kind | memory kind |
| --- | --- |
| Fact | Fact |
| Abstraction | Abstraction |
| Perspective | Perspective |
| Goal | — |

- memory kind: The Memory layer of an entity, with Goals on their own spine.

| version change | version action |
| --- | --- |
| observationOrRevision | appendVersion |
| forgetOrRestore | updateLifecycle |
| ownerTransfer | updateOwnerAndEquivalentPointers |
| capturedSchemaEvolution | applyCapturedMapping |

- version action: Observations and revisions append, and in-place changes are limited to the lifecycle, transfer and captured-evolution paths.

| key committed | requires head | named is head | revision action |
| --- | --- | --- | --- |
| yes | yes | yes | replayStoredVersion |
| yes | yes | no | replayStoredVersion |
| yes | no | yes | replayStoredVersion |
| yes | no | no | replayStoredVersion |
| no | yes | yes | appendVersion |
| no | yes | no | refuseMovedHead |
| no | no | yes | appendVersion |
| no | no | no | appendVersion |

- revision action: A committed request key replays its answer, whatever the head is now. Otherwise a revision that requires the head is refused when the version it names is not the head, and every other revision appends. The head is compared under its lock.

| origins match | references match | guidance matches | derived head action |
| --- | --- | --- | --- |
| yes | yes | yes | replayStoredVersion |
| yes | yes | no | appendVersion |
| yes | no | yes | refuseReferenceDrift |
| yes | no | no | refuseReferenceDrift |
| no | yes | yes | probeForgotten |
| no | yes | no | probeForgotten |
| no | no | yes | probeForgotten |
| no | no | no | probeForgotten |

- derived head action: Equal origins and references replay the stored version when guidance agrees, while changed origins permit a new revision after the forgotten-version probe.

| kind | supplied | occurrence source |
| --- | --- | --- |
| Fact | yes | supplied |
| Fact | no | admissionTime |
| Abstraction | yes | — |
| Abstraction | no | — |
| Perspective | yes | — |
| Perspective | no | — |

- occurrence source: Facts use the supplied occurrence or the write time encoded by their admission ID, and derived Memory has no occurrence time.

| occurrence source | said at |
| --- | --- |
| supplied | supplied |
| admissionTime | — |

- said at: When a stored Fact was said: the supplied time, and unknown where the store filled in the time of storing.

| conversation prefix | conversation tool |
| --- | --- |
| claudeCode | claudeCode |
| codex | codex |
| grok | grok |
| t3Code | t3Code |
| unlisted | unknown |
| absent | unknown |

- conversation tool: The tool a conversation ID names by its prefix.

| stateful version | stateful head visible |
| --- | --- |
| latestReadable | yes |
| latestReadableTombstone | yes |
| forgotten | no |
| olderReadable | no |

- stateful head visible: Stateful reads select the latest readable version, including a tombstone.

| operator phase | entity kind | operator admits input |
| --- | --- | --- |
| ToA | Fact | yes |
| ToA | Abstraction | yes |
| ToA | Perspective | no |
| ToA | Goal | no |
| AtoP | Fact | no |
| AtoP | Abstraction | yes |
| AtoP | Perspective | no |
| AtoP | Goal | no |
| AtoGoal | Fact | no |
| AtoGoal | Abstraction | yes |
| AtoGoal | Perspective | no |
| AtoGoal | Goal | no |

- operator admits input: The admissible input layers for an operator invocation.

| operator phase | operator output |
| --- | --- |
| ToA | Abstraction |
| AtoP | Perspective |
| AtoGoal | Goal |

- operator output: The layer or spine of each operator phase's output.

✓ **a committed key replays**: A lost reply is safe to repeat: the key answers however far the head has moved.

`∀ (requiresHead namedIsHead : Bool), Proxiima.Memory.revisionAction true requiresHead namedIsHead = Proxiima.Memory.RevisionAction.replayStoredVersion`

✓ **only a required head refuses**: A revision is refused only when it requires the head and names another version.

`∀ (keyCommitted requiresHead namedIsHead : Bool), Proxiima.Memory.revisionAction keyCommitted requiresHead namedIsHead = Proxiima.Memory.RevisionAction.refuseMovedHead → requiresHead = true ∧ namedIsHead = false`

✓ **storing time is never a said time**: A reader is never told the time of storing as the time something was said.

`∀ (source : Proxiima.Memory.OccurrenceSource), Proxiima.Memory.saidAt source ≠ some Proxiima.Memory.OccurrenceSource.admissionTime`

✓ **no prefix is unknown**: An ID without a prefix names no tool.

`Proxiima.Memory.conversationTool Proxiima.Memory.ConversationPrefix.absent = Proxiima.Memory.ConversationTool.unknown`

✓ **unlisted prefix is unknown**: A prefix that is not listed names no tool, so a host's own IDs are never read as one of the listed tools.

`Proxiima.Memory.conversationTool Proxiima.Memory.ConversationPrefix.unlisted = Proxiima.Memory.ConversationTool.unknown`

## Migrations

**Schema entry**: Which entry points can apply migration DDL.

- explicitMigrate
- serving
- maintenance
- pendingPlan

**Schema work**: The schema operation performed by each entry point.

- apply
- validate
- plan

**Preflight check**: The checks required before a validating preflight succeeds.

- ledgerIntegrity
- coreBaselineAndDefinitions
- allNonCoreMigrationsApplied
- sidecarOwnerRls
- candidateDefinitions
- schemaEvolutions

**Core history**: The possible identities of the core ledger at admission.

- blankWithoutSchema
- baselineWithoutEarlierRows
- exactPreviousHead
- unreconciled

**Core admission**: How core proceeds after classifying its ledger.

- install
- continueFromBaseline
- adoptInMigrationTransaction
- requireReset

**Missing version policy**: How the host handles a recorded version missing from its composed sources.

- reject
- allow

**Private lane history**: The private lane's relationship to unknown history when work is pending.

- pendingRootBesideUnknown
- laterPendingBeforeUnknown
- compatible

**Lineage conflict**: A private lane conflict that admitting unknown versions cannot waive.

- replaced
- diverged

**Definition record**: The relation of the recorded definitions to the running binary.

- missingOrChangedChecksum
- matchingChecksum
- newerRelease
- malformedRelease

**Definition work**: How the definitions pass treats its recorded state.

- reinstall
- keep
- refuse

**Vector lane**: The two core schema lanes selected by where a store keeps its vectors.

- local
- hostIndex

**Source order**: The order and direction of a composed migration run.

- coreFirst
- linkedSourcesInCompositionOrder
- upMigrationsInMigratorOrder

**Ledger selection**: Placement of migration ledgers.

- coreDefault
- spiiceDefault
- explicitlyConfigured

**Ledger placement**: The table selected by a migration source's configuration.

- publicCoreLedger
- publicIdDerivedLedger
- configuredLedger

**Session disposal**: How migrations dispose of session state on completion or cancellation.

- markCloseOnDropBeforeChangingState
- closeAndReleaseSessionState

**Migration transaction**: The transaction boundaries of source migration and final schema installation.

- requireTransactionalSource
- sourceSqlAndLedger
- finalCandidateDefinitionsAndPolicies

**Ledger protection**: The steps that prepare a private ledger in the migration transaction.

- createFromCoreTrackingShape
- revokeNonOwnerWrites
- refuseResidualWriteGrants

**History check**: What the repository migration check requires of a lane.

- preserveReleasedBlobsInActiveLanes
- retireOnlyEmptySpiiceLanes
- requireVersionedSqlFilenames
- newVersionsAboveReleasedLaneHead
- distinctVersionsWithinLane
- excludeMutableDefinitions
- pendingEpochOnlyForNextRelease

**Inspection step**: What the schema inspection tool does with its temporary database and output.

- createDisposableDatabase
- replayEmbeddedSources
- dumpSeparatedSchemasWithoutLedgers
- normalizeDumpPreamble
- dropDisposableDatabaseOnExit

**Dev database source**: Sources in order for the development CLI's database URL.

- databaseUrlFlag
- databaseUrlSetting

**Reset check**: Required checks for the development database reset.

- exactConfirmation
- localConnection
- unprotectedDatabase
- censusForeignDependents
- deletePermissionForDependentLedgersOnOptIn

**Reset work**: Work committed together by the development database reset.

- dropProxiimaSchemas
- dropCompiledSpiiceLedgers
- deleteUnattributedAndDependentRowsOnOptIn
- deleteAttributableSharedVersions

**Readiness failure**: Decisions on preflight failures requiring operator action.

- unreconciledCoreHistory
- pendingCoreOrLinkedMigration
- missingRequiredSidecarState

**Readiness refusal**: Admission errors that distinguish reset from migration.

- requireReset
- requireMigration

**Catalog failure**: Shared-catalog retry classifications.

- concurrentTupleChange
- uniqueViolationOnRoleCatalog
- other

**Step answer**: How one step on the migration transaction answers.

- done: The step ran; the transaction stays open for the next step or the commit.
- refused: The step refused, with or without a failed statement.

**Transaction state**: Whether the caller of a migration transaction may still run a step on it or commit it.

- open: Every step so far ran; the caller may run another step or commit.
- closed: A step refused: the caller holds nothing to run a step on or to commit. The step asked for the rollback before it answered; a retry begins a new transaction.

**preflight checks** = \[ledgerIntegrity, coreBaselineAndDefinitions, allNonCoreMigrationsApplied, sidecarOwnerRls, candidateDefinitions, schemaEvolutions]: Schema readiness checks.

**core version ceiling** = 9999: The largest sequential version attributable to the core lane.

**missing version default** = "reject": The declared environment default for missing recorded versions.

**source order** = \[coreFirst, linkedSourcesInCompositionOrder, upMigrationsInMigratorOrder]: Core precedes linked sources and each source applies only up migrations in migrator order.

**max ledger id bytes** = 40: Maximum byte length of a spiice id in a derived ledger name.

**lock key** = 8102661242615326578: The advisory lock key shared by migration sessions and source transactions.

**lock wait millis** = 5000: The default wait for migration locks in milliseconds.

**session disposal** = \[markCloseOnDropBeforeChangingState, closeAndReleaseSessionState]: Mark the connection for close before it can retain session state.

**migration transactions** = \[requireTransactionalSource, sourceSqlAndLedger, finalCandidateDefinitionsAndPolicies]: Refuse nontransactional source work, and commit the final catalog installation with its policies.

**catalog retry attempts** = 5: The maximum attempts for a source transaction encountering shared-catalog contention.

**catalog retry delay millis** = 100: The per-attempt multiplier of the shared-catalog retry delay, in milliseconds.

**ledger protection** = \[createFromCoreTrackingShape, revokeNonOwnerWrites, refuseResidualWriteGrants]: Private ledgers are prepared with writes confined to their owner.

**history checks** = \[preserveReleasedBlobsInActiveLanes, retireOnlyEmptySpiiceLanes, requireVersionedSqlFilenames, newVersionsAboveReleasedLaneHead, distinctVersionsWithinLane, excludeMutableDefinitions, pendingEpochOnlyForNextRelease]: Released migration history, filenames and numbering are checked per lane.

**inspection steps** = \[createDisposableDatabase, replayEmbeddedSources, dumpSeparatedSchemasWithoutLedgers, normalizeDumpPreamble, dropDisposableDatabaseOnExit]: Inspection replays into an isolated database and drops that database when finished.

**dev database sources** = \[databaseUrlFlag, databaseUrlSetting]: The development migration CLI prefers its URL flag over the environment.

**reset checks** = \[exactConfirmation, localConnection, unprotectedDatabase, censusForeignDependents, deletePermissionForDependentLedgersOnOptIn]: The development reset inspects dependencies and requires opt-in before clearing other lanes.

**reset commit** = \[dropProxiimaSchemas, dropCompiledSpiiceLedgers, deleteUnattributedAndDependentRowsOnOptIn, deleteAttributableSharedVersions]: The reset drops schemas and compiled ledgers, then clears opted-in dependent rows before attributable shared versions.

| schema entry | schema work |
| --- | --- |
| explicitMigrate | apply |
| serving | validate |
| maintenance | validate |
| pendingPlan | plan |

- schema work: Only the explicit migration entry point applies schema changes.

| core history | core admission |
| --- | --- |
| blankWithoutSchema | install |
| baselineWithoutEarlierRows | continueFromBaseline |
| exactPreviousHead | adoptInMigrationTransaction |
| unreconciled | requireReset |

- core admission: Only a blank store, the baseline or the exact previous head can enter core migration.

| missing version policy | shipped | recorded version admitted |
| --- | --- | --- |
| reject | yes | yes |
| reject | no | no |
| allow | yes | yes |
| allow | no | yes |

- recorded version admitted: Whether a recorded version is admitted by the source union's missing-version check.

| private lane history | private lineage |
| --- | --- |
| pendingRootBesideUnknown | replaced |
| laterPendingBeforeUnknown | diverged |
| compatible | — |

- private lineage: A pending root beside unknown history means replacement and later pending work before unknown history means divergence.

| definition record | missing version policy | definition work |
| --- | --- | --- |
| missingOrChangedChecksum | reject | reinstall |
| missingOrChangedChecksum | allow | reinstall |
| matchingChecksum | reject | keep |
| matchingChecksum | allow | keep |
| newerRelease | reject | refuse |
| newerRelease | allow | keep |
| malformedRelease | reject | refuse |
| malformedRelease | allow | refuse |

- definition work: Newer definitions stay in place only under Allow, and an absent or changed checksum calls for reinstallation.

| vector lane | pgvector only | applies core migration |
| --- | --- | --- |
| local | yes | yes |
| local | no | yes |
| hostIndex | yes | no |
| hostIndex | no | yes |

- applies core migration: Whether the lane applies a core migration given its pgvector requirement.

| ledger selection | ledger placement |
| --- | --- |
| coreDefault | publicCoreLedger |
| spiiceDefault | publicIdDerivedLedger |
| explicitlyConfigured | configuredLedger |

- ledger placement: Spiices derive a durable public ledger unless they configure their own.

| readiness failure | readiness refusal |
| --- | --- |
| unreconciledCoreHistory | requireReset |
| pendingCoreOrLinkedMigration | requireMigration |
| missingRequiredSidecarState | requireMigration |

- readiness refusal: Boot preserves typed migration and reset refusals.

| catalog failure | retry catalog |
| --- | --- |
| concurrentTupleChange | yes |
| uniqueViolationOnRoleCatalog | yes |
| other | no |

- retry catalog: Only shared-catalog contention is eligible for the migration retry budget.

**transaction after**: A refused step closes the migration transaction to its caller, so no later step or commit runs on it; only a step that ran leaves it open. A run of steps stays open exactly when none refused (`Causa.migration_stays_open_iff_no_step_refused`).

```mermaid
stateDiagram-v2
  state "open" as s0
  state "closed" as s1
  s0 --> s0 : done
  s0 --> s1 : refused
  s1 --> s1 : done
  s1 --> s1 : refused
```

✓ **transaction open only past a step that ran**: A migration transaction is open after a step only when it was open before and the step ran.

`∀ (s : Proxiima.Migrations.TransactionState) (a : Proxiima.Migrations.StepAnswer), Proxiima.Migrations.transactionAfter s a = Proxiima.Migrations.TransactionState.open ↔ s = Proxiima.Migrations.TransactionState.open ∧ a = Proxiima.Migrations.StepAnswer.done`

## ObjectMaintenance

**Pass step**: Steps of a leased object-maintenance pass.

- sweep
- drain

**Storage actions**: Which maintenance command action flags were selected.

- none
- retry
- sweep
- both

**Action refusal**: Why the selected action flags are refused.

- missingAction
- sweepDryRun

**Upload cadence**: The state of the configured cadence when S3 is wired.

- disabled
- withinTtl
- exceedsTtl

**Purge step**: The ordered boundaries of object debt discharge.

- persistUnclaimedDebt
- commit
- readCurrentVersion
- deleteExactKey
- settleObservedVersion

**Provider result**: The outcome of deleting the exact key and its versions.

- removed
- absent
- failed

**Settlement**: Whether to retire the observed debt or schedule its retry.

- clear
- backOff

**Upload key**: Which provider keys an unstaged upload can imply.

- transfer
- canonical

**Version delete step**: The phases of checking and deleting a provider page.

- checkCursor
- collectExactVersionIds
- deleteVersions
- checkAcknowledgements

**Canonical claim**: Whether a listed key is owed, unclaimed (within or past an import's lease) or still claimed by a live upload.

- existingDebt
- endedOnly
- unclaimed
- unclaimedPastLease
- live

**Canonical finding**: How reconciliation classifies a listed canonical key.

- owed
- recordDebt
- orphan
- retained

**Unnamed objects**: What the caller asks reconciliation to do with a key named by nothing for longer than an import's lease.

- keep
- owe

**Drain step**: Steps taken by a leased debt drain.

- renewLease
- selectDueForStore
- tryBatch
- reportCounts

**Claim phase**: Whether an upload row claims a listed object of each key class.

- inFlight
- expiredPending
- completed
- ended

**S3 admission**: The outcome of consuming the S3 settings block.

- disabled
- configured
- refuse

**Locator finding**: The finding made when comparing the ordinary read winner with this store.

- foreign
- present
- missing

**Expiry state**: The state of one upload at the expiry decision.

- pendingUnstaged
- pendingStaged
- terminal

**Cited object transfer**: Transfer's disposition of the cited object's metadata.

- reuseDestination
- moveRows
- mountSource

**Worker step**: The boundary at which the purge worker checks for quiesce.

- checkpoint
- pass
- wait

**Persisted store form**: Classification of a stored object identity at the read boundary.

- knownCanonical
- knownMalformed
- externalScheme
- malformedEnvelope

**Missing sample sort key**: Deterministic ordering keys for samples of missing live uploads.

- completionNewestFirst
- uploadIdDescending

**Endpoint transport**: Transport and host classes distinguished by S3 endpoint validation.

- https
- loopbackHttp
- admittedHttp
- otherHttp
- invalidOrUnsupported

**Command completion**: Completion of an operator maintenance command.

- completed
- leaseContended
- foreignDebtLeft
- failed

**Receipt shape**: How a receipt came to name its bytes: it staged its own object, a transfer mounted another receipt's object, or it staged its own object and completed as a mount of an earlier upload of the same file by the same owner in the same store.

- prepared
- transferMount
- reused

**Receipt key**: A key relative to one receipt: the canonical object of its mint, its own canonical object, and its own transfer key. For a prepared receipt the first two are one key.

- mintCanonical
- ownCanonical
- ownTransfer

**Drain decision**: What one drain does with a debt under its lock.

- defer
- keep
- contest
- delete

**store id max bytes** = 512: Maximum bytes in a stored object-store identity.

**operator id max bytes** = 64: Maximum ASCII bytes in an operator-selected object-store name.

**memory store id** = "memory:": The persisted sentinel for the in-process purge store.

**purge error max bytes** = 1024: Maximum UTF-8 bytes in a stored purge diagnostic.

**stuck sample max** = 32: Maximum stuck debts included in a maintenance sample.

**foreign store sample max** = 8: Maximum foreign stores included in a maintenance sample.

**purge batch default** = 100: Default maximum due debts selected by one drain batch.

**purge dry run default** = no: Whether a default drain is a preview.

**purge backoff base seconds** = 30: Default delay in seconds after the first failed delete.

**purge backoff max seconds** = 21600: Default ceiling in seconds on a failed delete's retry delay.

**purge stuck after** = 8: Default failure count at which a debt is reported as stuck.

**purge backoff exponent max** = 40: Maximum exponent applied to the initial delay.

**purge interval seconds** = 60: Default worker cadence in seconds when an object store is configured.

**runtime sweep batch** = 500: Expired uploads one runtime sweep batch can decide.

**runtime sweep batches** = 20: Maximum sweep batches in one runtime maintenance pass.

**runtime purge batches** = 100: Maximum drain batches in one runtime maintenance pass.

**cli batch default** = 1000: Default batch size for the one-shot storage command.

**stages per store** = 8: Maximum concurrent stages for one store instance and its clones.

**force path style default** = no: Default S3 path style setting.

**upload ttl default seconds** = 900: Default upload URL lifetime in seconds.

**upload ttl max seconds** = 604800: Maximum upload URL lifetime in seconds supported by signing.

**blob max bytes default** = 104857600: Default ceiling in bytes for a cited object.

**reconcile sample max** = 100: Maximum examples per reconciliation divergence class.

**reconcile row page** = 1000: Maximum reconciliation rows fetched per page.

**maintenance order** = \[sweep, drain]: When a pass does both, expired uploads are swept before due debt is drained.

**purge order** = \[persistUnclaimedDebt, commit, readCurrentVersion, deleteExactKey, settleObservedVersion]: Liveness and debt commit together before provider I/O, with settlement limited to the observed debt version.

**terminal upload debt** = \[transfer, canonical]: The two implied keys owed when an upload ends.

**exact version deletion** = \[checkCursor, collectExactVersionIds, deleteVersions, checkAcknowledgements]: Check the cursor, collect exact version IDs, delete those versions, then check acknowledgements.

**drain order** = \[renewLease, selectDueForStore, tryBatch, reportCounts]: Renew the lease, select due rows of the wired store, try the batch, then report counts.

**worker cycle** = \[checkpoint, pass, wait]: The worker starts with a checkpoint and pass, then waits between passes.

**missing sample order** = \[completionNewestFirst, uploadIdDescending]: Missing samples are newest first, breaking completion ties by descending upload identity.

**secret debug marker** = "\[REDACTED]": Text substituted for the private S3 secret in debug output.

**storage actions**: The command requires an action and forbids a dry run of the expiry sweep.

```mermaid
stateDiagram-v2
  state "none" as s0
  state "retry" as s1
  state "sweep" as s2
  state "both" as s3
  s1 --> s1 : yes
  s1 --> s1 : no
  s2 --> s2 : no
  s3 --> s3 : no
```

| storage actions | dry run | answer |
| --- | --- | --- |
| none | yes | refused: missingAction |
| none | no | refused: missingAction |
| sweep | yes | refused: sweepDryRun |
| both | yes | refused: sweepDryRun |

| upload cadence | cadence admitted |
| --- | --- |
| disabled | yes |
| withinTtl | yes |
| exceedsTtl | no |

- cadence admitted: A configured worker interval at or below the upload TTL is admissible, as is a disabled worker.

| provider result | settle purge |
| --- | --- |
| removed | clear |
| absent | clear |
| failed | backOff |

- settle purge: Absence discharges debt like deletion, and failure retains it with backoff.

| unnamed objects | canonical claim | reconcile canonical |
| --- | --- | --- |
| keep | existingDebt | owed |
| keep | endedOnly | recordDebt |
| keep | unclaimed | orphan |
| keep | unclaimedPastLease | orphan |
| keep | live | retained |
| owe | existingDebt | owed |
| owe | endedOnly | recordDebt |
| owe | unclaimed | orphan |
| owe | unclaimedPastLease | recordDebt |
| owe | live | retained |

- reconcile canonical: A key implied solely by an ended upload acquires new debt, and one named by nothing for longer than an import's lease only when the caller asks for that sweep: after a PostgreSQL-only restore it would delete every object uploaded since.

| claim phase | upload key | claims key |
| --- | --- | --- |
| inFlight | transfer | yes |
| inFlight | canonical | yes |
| expiredPending | transfer | no |
| expiredPending | canonical | yes |
| completed | transfer | no |
| completed | canonical | yes |
| ended | transfer | no |
| ended | canonical | no |

- claims key: Pending and completed rows claim canonical objects, and only in-flight rows claim transfer objects.

| host policy valid | bucket set | companions valid | optional s3 |
| --- | --- | --- | --- |
| yes | yes | yes | configured |
| yes | yes | no | refuse |
| yes | no | yes | disabled |
| yes | no | no | disabled |
| no | yes | yes | refuse |
| no | yes | no | refuse |
| no | no | yes | refuse |
| no | no | no | refuse |

- optional s3: Plaintext host policy is parsed even without a bucket, which otherwise opts in and requires its companion settings.

| local locator | present | reconcile locator |
| --- | --- | --- |
| yes | yes | present |
| yes | no | missing |
| no | yes | foreign |
| no | no | foreign |

- reconcile locator: A foreign locator is counted separately from a missing local object.

| expiry state | past ttl | may expire |
| --- | --- | --- |
| pendingUnstaged | yes | yes |
| pendingUnstaged | no | no |
| pendingStaged | yes | no |
| pendingStaged | no | no |
| terminal | yes | no |
| terminal | no | no |

- may expire: Only an unstaged pending upload past its TTL may be expired by the sweep.

| destination has bytes | shared | cited object transfer |
| --- | --- | --- |
| yes | yes | reuseDestination |
| yes | no | reuseDestination |
| no | yes | mountSource |
| no | no | moveRows |

- cited object transfer: Reuse identical destination metadata first, move unshared rows in place, or mount shared bytes with independent metadata. An object is shared while a memory that does not move with it, outside the destination, cites it; a group move asks once for every series it moves.

| changed | nonzero | warn stuck |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- warn stuck: Inputs that determine whether a stuck-debt warning is emitted.

| persisted store form | persisted store admitted |
| --- | --- |
| knownCanonical | yes |
| knownMalformed | no |
| externalScheme | yes |
| malformedEnvelope | no |

- persisted store admitted: Built-in scheme bodies must reconstruct canonically and external schemes retain their bounded syntax.

| endpoint transport | endpoint admitted |
| --- | --- |
| https | yes |
| loopbackHttp | yes |
| admittedHttp | yes |
| otherHttp | no |
| invalidOrUnsupported | no |

- endpoint admitted: Allow HTTPS and plaintext HTTP to a loopback or explicitly named host.

| command completion | command succeeded |
| --- | --- |
| completed | yes |
| leaseContended | yes |
| foreignDebtLeft | no |
| failed | no |

- command succeeded: Completion and lease contention exit successfully. Foreign debt left by a drain and command failures exit non-zero.

| receipt shape | receipt key | owes at end | claims |
| --- | --- | --- | --- |
| prepared | mintCanonical | yes | yes |
| prepared | ownCanonical | yes | yes |
| prepared | ownTransfer | yes | yes |
| transferMount | mintCanonical | yes | yes |
| transferMount | ownCanonical | no | no |
| transferMount | ownTransfer | no | no |
| reused | mintCanonical | yes | yes |
| reused | ownCanonical | yes | no |
| reused | ownTransfer | yes | no |

- owes at end: The keys a receipt owes when it ends, each only if no other receipt claims it. A reused receipt still owes the two keys it signed and published here: a late stage or the presigned transfer can put bytes there after their debt drained.
- claims: The keys a live receipt claims, which keep another receipt's debt on them from being owed: its mint's canonical object, and a prepared receipt's own keys. A mount claims nothing by its own id.

| due | lease running | lease ended on named key | live claim | drain debt |
| --- | --- | --- | --- | --- |
| yes | yes | yes | yes | defer |
| yes | yes | yes | no | defer |
| yes | yes | no | yes | defer |
| yes | yes | no | no | defer |
| yes | no | yes | yes | keep |
| yes | no | yes | no | keep |
| yes | no | no | yes | contest |
| yes | no | no | no | delete |
| no | yes | yes | yes | defer |
| no | yes | yes | no | defer |
| no | yes | no | yes | defer |
| no | yes | no | no | defer |
| no | no | yes | yes | defer |
| no | no | yes | no | defer |
| no | no | no | yes | defer |
| no | no | no | no | defer |

- drain debt: A debt not yet due, or under a running import lease, waits. An import's lease that ended on a key a receipt names is cleared and the object kept. A debt whose key a live receipt still claims is deferred and reported: the enqueue that wrote it was wrong, and deleting would remove readable bytes. Only then is the key deleted.

✓ **a reused receipt owes but does not claim its own key**: A reused receipt owes its own canonical object when it ends and does not keep it while it lives, so the copy it gave up is reclaimed.

`Proxiima.ObjectMaintenance.owesAtEnd Proxiima.ObjectMaintenance.ReceiptShape.reused Proxiima.ObjectMaintenance.ReceiptKey.ownCanonical = true ∧ Proxiima.ObjectMaintenance.claims Proxiima.ObjectMaintenance.ReceiptShape.reused Proxiima.ObjectMaintenance.ReceiptKey.ownCanonical = false`

✓ **a claimed key is owed at end**: Every key a receipt claims is a key it owes when it ends: no claimed object outlives its last receipt unowed.

`∀ (shape : Proxiima.ObjectMaintenance.ReceiptShape) (key : Proxiima.ObjectMaintenance.ReceiptKey), Proxiima.ObjectMaintenance.claims shape key = true → Proxiima.ObjectMaintenance.owesAtEnd shape key = true`

✓ **a claimed key is not deleted**: A drain never deletes a key a live receipt claims.

`∀ (due leaseRunning leaseEnded : Bool), Proxiima.ObjectMaintenance.drainDebt due leaseRunning leaseEnded true ≠ Proxiima.ObjectMaintenance.DrainDecision.delete`

## Operations

**Commit outcome**: Whether a storage transaction has finished successfully.

- committed
- failed
- pending

**Gate status**: The statuses of a claim gate.

- running
- quiescing
- quiescent
- stopped

**Gate event**: The gate events a host or its sole worker can initiate.

- quiesce
- resume
- checkpoint
- workerEnds

**Pause epoch**: What a pause observes about the epoch it joined.

- closing
- parked
- overtaken
- reopened
- stopped

**Pause action**: What a waiting pause returns or does next.

- wait
- complete
- refuseResumed
- refuseStopped

**Claim boundary**: Whether a worker may proceed at a claim boundary.

- opened
- closed
- cancelled

**Pass**: The outcome of a background pass.

- worked
- idle
- failed

**Pass wait**: How the next worker pass is scheduled.

- immediate
- idleBackoff
- failureBackoff

**Backoff case**: Whether the bounds are reversed or where the doubled interval fits between them.

- reversedBounds
- belowFloor
- withinBounds
- aboveCeiling

**Backoff interval**: Which interval survives the backoff bounds.

- floor
- doubled
- ceiling

**Lease state**: Maintenance lease state at the instant another holder tries to acquire it.

- missing
- expired
- live

**Lease holder**: Who holds the lease a caller is releasing.

- caller
- other
- missing

**Feature**: Runtime features in the vocabulary shared by startup and control.

- mcp
- spiiceWorkers
- embeddingWorker
- outboxPublisher
- publishedRecordPrune
- objectPurge

**Start requirement**: The configuration or contribution needed to start a feature.

- bindAddress
- linkedWorker
- embeddingRouter
- outboxConsumer
- retention
- objectStore
- positivePurgeInterval

**Serve mode**: The listener choice for a runtime with MCP configured.

- build
- run

**Worker exit report**: How an observed worker exit is reported.

- degraded
- joinDiagnostic
- normal

**Ended worker field**: Fields projected for an ended worker in anonymous readiness.

- labelInFirstExitOrder
- multiplicity

**Shutdown step**: Ordered responsibilities when a runtime explicitly shuts down.

- cancel
- drainListener
- joinWorkers

**Meter step**: Stages of the stock host's metric provider lifetime.

- installProvider
- serveRuntime
- shutdownProvider

**Service name source**: The order in which the stock host chooses its service name.

- explicit
- resourceAttributes
- stock

**Sample outcome**: Possible outcomes of an in-flight metric read.

- success
- failure
- shutdown

**Sample action**: The action taken on the in-flight metric read.

- store
- clear
- cancelRead

**Stage event**: The stage events recorded when stage timing is enabled.

- start
- finish
- cancel

**Stage end**: The possible results of dropping a timed future's guard.

- finished
- cancelled

**backoff multiplier** = 2: A worker's backoff multiplies the previous interval by this factor before applying its bounds.

**maintenance lease seconds** = 60: Seconds a maintenance lease lasts since the last database renewal.

**maintenance renew seconds** = 20: Seconds between renewals of a maintenance lease.

**boot report order** = \[mcp, spiiceWorkers, embeddingWorker, outboxPublisher, publishedRecordPrune, objectPurge]: The fixed order of the feature decisions reported per boot.

**ended worker projection** = \[labelInFirstExitOrder, multiplicity]: The fields anonymous readiness projects for ended workers.

**shutdown order** = \[cancel, drainListener, joinWorkers]: Cancellation propagates to child workers and listener before explicit shutdown finishes joining workers.

**worker shutdown grace seconds** = 5: Seconds a contributed worker has to finish after runtime cancellation.

**meter lifecycle** = \[installProvider, serveRuntime, shutdownProvider]: The meter provider wraps the runtime lifetime.

**service name precedence** = \[explicit, resourceAttributes, stock]: An explicit service name takes precedence over resource attributes and then the stock name.

**default service name** = "proxiima-mcp": The stock host's service name when the environment supplies none.

**stage timing target** = "proxiima::stage\_timing": The tracing target for opt-in stage timing.

| commit outcome | wake after commit |
| --- | --- |
| committed | yes |
| failed | no |
| pending | no |

- wake after commit: Wake local drains only once a transaction commits.

**gate transition**: A pause closes the gate, the worker parks at a checkpoint, resume opens it and worker exit stops it.

```mermaid
stateDiagram-v2
  state "running" as s0
  state "quiescing" as s1
  state "quiescent" as s2
  state "stopped" as s3
  s0 --> s1 : quiesce
  s0 --> s0 : resume
  s0 --> s0 : checkpoint
  s0 --> s3 : workerEnds
  s1 --> s1 : quiesce
  s1 --> s0 : resume
  s1 --> s2 : checkpoint
  s1 --> s3 : workerEnds
  s2 --> s2 : quiesce
  s2 --> s0 : resume
  s2 --> s2 : checkpoint
  s2 --> s3 : workerEnds
  s3 --> s3 : quiesce
  s3 --> s3 : resume
  s3 --> s3 : checkpoint
  s3 --> s3 : workerEnds
```

| pause epoch | pause outcome |
| --- | --- |
| closing | wait |
| parked | complete |
| overtaken | refuseResumed |
| reopened | refuseResumed |
| stopped | refuseStopped |

- pause outcome: A pending pause waits for its own epoch and distinguishes a resumed gate from a stopped one.

| claim boundary | proceed with claim |
| --- | --- |
| opened | yes |
| closed | no |
| cancelled | no |

- proceed with claim: A worker proceeds only through an open gate while it is active.

| pass | pass wait |
| --- | --- |
| worked | immediate |
| idle | idleBackoff |
| failed | failureBackoff |

- pass wait: Progress retries immediately, while idle and failed passes back off.

| pass | subscribed | commit ends wait |
| --- | --- | --- |
| worked | yes | no |
| worked | no | no |
| idle | yes | yes |
| idle | no | no |
| failed | yes | no |
| failed | no | no |

- commit ends wait: A commit interrupts only an idle wait of a worker subscribed to local writes.

| backoff case | backoff bound |
| --- | --- |
| reversedBounds | floor |
| belowFloor | floor |
| withinBounds | doubled |
| aboveCeiling | ceiling |

- backoff bound: The floor takes precedence over the ceiling when the bounds are reversed.

| lease state | acquire lease |
| --- | --- |
| missing | yes |
| expired | yes |
| live | no |

- acquire lease: A maintenance family permits one live lease and can replace an expired lease.

**renew lease**: Renewal requires a live lease owned by the caller.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s1 : missing
  s0 --> s1 : expired
  s0 --> s0 : live
  s1 --> s1 : missing
  s1 --> s1 : expired
  s1 --> s1 : live
```

| lease holder | release lease |
| --- | --- |
| caller | yes |
| other | no |
| missing | no |

- release lease: Release deletes a lease only when it belongs to the caller.

| feature | feature requirements |
| --- | --- |
| mcp | \[bindAddress] |
| spiiceWorkers | \[linkedWorker] |
| embeddingWorker | \[embeddingRouter] |
| outboxPublisher | \[outboxConsumer] |
| publishedRecordPrune | \[outboxConsumer, retention] |
| objectPurge | \[objectStore, positivePurgeInterval] |

- feature requirements: The inputs each runtime feature requires to start.

| feature | started | claim control |
| --- | --- | --- |
| mcp | yes | no |
| mcp | no | no |
| spiiceWorkers | yes | no |
| spiiceWorkers | no | no |
| embeddingWorker | yes | yes |
| embeddingWorker | no | no |
| outboxPublisher | yes | yes |
| outboxPublisher | no | no |
| publishedRecordPrune | yes | no |
| publishedRecordPrune | no | no |
| objectPurge | yes | yes |
| objectPurge | no | no |

- claim control: Only started embedding, outbox and object purge features hand out a pause control.

| gate status | gate status | joint gate status |
| --- | --- | --- |
| running | running | running |
| running | quiescing | quiescing |
| running | quiescent | quiescing |
| running | stopped | stopped |
| quiescing | running | quiescing |
| quiescing | quiescing | quiescing |
| quiescing | quiescent | quiescing |
| quiescing | stopped | stopped |
| quiescent | running | quiescing |
| quiescent | quiescing | quiescing |
| quiescent | quiescent | quiescent |
| quiescent | stopped | stopped |
| stopped | running | stopped |
| stopped | quiescing | stopped |
| stopped | quiescent | stopped |
| stopped | stopped | stopped |

- joint gate status: A stopped drain dominates, uniform running or parked drains agree and other combinations are quiescing.

| serve mode | configured | binds listener |
| --- | --- | --- |
| build | yes | no |
| build | no | no |
| run | yes | yes |
| run | no | no |

- binds listener: Only run binds a listener, and only when MCP is configured.

| shutting down | database available | ready |
| --- | --- | --- |
| yes | yes | no |
| yes | no | no |
| no | yes | yes |
| no | no | no |

- ready: A running listener is ready while its runtime is active and the database answers.

| shutting down | failed join | report worker exit |
| --- | --- | --- |
| yes | yes | joinDiagnostic |
| yes | no | normal |
| no | yes | degraded |
| no | no | degraded |

- report worker exit: Premature exit is degraded and a failed join during shutdown is diagnostic.

| collected | outstanding | request sample |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- request sample: A collection starts a sample only if no read is outstanding.

| sample outcome | finish sample |
| --- | --- |
| success | store |
| failure | clear |
| shutdown | cancelRead |

- finish sample: A successful metrics read stores the new sample, failure clears it and shutdown cancels the read.

| mandatory | selected | served read |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- served read: A declared read or a selected key is served.

| stage end | stage timing |
| --- | --- |
| finished | \[start, finish] |
| cancelled | \[start, cancel] |

- stage timing: Dropping the timing guard ends the trace whether the awaited future finished or was cancelled.

## Owner authority

**Access ceiling**: The highest memory kind a role can read or write.

- none
- fact
- abstraction
- perspective

**Goal access**: Goal access is independent of memory access.

- none
- reads
- works

**Role preset**: The role's memory ceilings, Goal access and independent administration and management bits.

- read
- write
- goals
- administers
- manages
- ok

**Relation**: The names accepted for direct membership relations.

- admin
- editor
- viewer
- ingest

**Member add relation**: Whether member-add supplies a relation.

- omitted
- supplied

**Preset**: How a personal role or one of the group presets is acquired.

- personal
- member

**Space key**: A space key labels the actual row owner, with the current key reserved for the session's bound owner.

- current
- ownerUuid

**Space write step**: Write selection resolves the space and narrows to its owner before the concrete verb checks its own authority.

- resolve
- narrow
- authorizeVerb

**Acts for**: Whom a request acts for, as its verified credential and the owner registry say.

- principal: A person's own sign-in, a delegated one and a runner's act for their principal.
- forwardedPerson
- forwardedGroup

**Own space**: The space a request may call the caller's own.

- ofPrincipal
- ofForwardedPerson
- none

**Owner kind**: A stored owner reference is classified by the owner registry.

- personal
- group

**Registration**: Ordinary admission registers unknown owners as personal, and groups require explicit registration.

- admit
- createGroup

**Registration state**: The registration state of an owner ID.

- unregistered
- registered

**Claimed kind**: What a forwarding credential says its owner is.

- person
- group
- unstated: The credential names the owner's id alone.

**Group forest invariant**: The invariants checked when an edge is written to the group forest.

- singleParent: A subgroup has at most one parent.
- distinctEndpoints: A group cannot contain itself.
- acyclic: A parent cannot be a descendant of its own child.

**Authority fact**: Authorization facts obtained without changing the caller's transaction or treating the facts as permits.

- currentPersonRole
- directRelations
- registeredOwnerKind
- containment

**Authority fence step**: The steps that protect a declared membership authority footprint in a caller-owned read-committed transaction.

- lockGroupTrees
- verifyRoots: Verify that the captured roots still match after locking the trees.
- lockOwnerKinds
- lockPersonProjections
- verifyDirectGroupRoots: Re-read direct groups and refuse any root outside the locked footprint.

**Membership change**: The closed effects of group membership administration.

- bootstrapFirstAdmin: Host-only bootstrap with an atomic refusal when an Admin already exists.
- add: Insert the requested person relation or attach a subgroup under its cap.
- removeAll: Remove all direct relations for the member.
- removeOne: Remove only the named relation, succeeding on absence.
- replace: Require the old relation and run remove then add vetoes before replacing it atomically.

**Membership consent**: The role gates for a membership change once the member kind is resolved.

- hostBootstrap
- parent
- bothGroups: Administration and management on the parent, and management on the subgroup.
- eitherGroup: Administration and management on the selected endpoint, with the parent tried first.

**Member page key**: The components of a member-page cursor.

- memberId
- relation

**Owner gate step**: A resolved owner gate checks the effect before running ordered host vetoes and observing the decision.

- resolve
- checkEffect
- hostVeto
- observe

**Goal work path**: The request paths with different owner Goal-work requirements.

- hostBearer
- delegated
- system

**Owner list key**: Owner lists put the subject's owner first and then sort by owner ID.

- personalFirst
- ownerId

**Transfer endpoint**: The endpoint whose role gives consent to an owner transfer.

- source
- destination

**Transfer role source**: The source of the role offered for transfer consent.

- personalRole
- groupRole

**Transfer consent**: Consent needed at one endpoint of an owner transfer.

- administer
- administerAndManage
- refuse

**Destination authority**: Request authority considered when a transfer looks up destination consent.

- rolePresent
- eligibleSubjectWithoutRole
- ineligibleSubjectWithoutRole: Delegated and verified forwarded requests cannot use stored destination membership.

**Destination route**: The role route used for destination consent.

- requestRole
- storedMembership
- refuse

**Write role source**: Where the role a write was admitted on comes from.

- personalSpace: The subject's own personal space.
- bearerMembership: A direct bearer's role on a Group, from the subject's stored membership.
- delegatedMembership: A redeemed delegation's role on a Group: its issuer's stored membership met with the grant's ceiling.
- forwardedOrSystem: A verified forwarded owner's or a system context's role, which no stored membership supplies.

**Transfer step**: A memory transfer may reach these admission checks in order.

- checkEntityKind
- refuseOwnPersonalDestination
- findVisibleSource: Find the source among the caller's readable owners, including a selected forgotten version.
- authorizeSource
- authorizeDestination
- checkSchema
- refuseSameOwner
- applyVetoes
- resolveDestinationEmbeddings
- moveSeries: Ensure the destination owner row and move the series in the same transaction.
- withholdSentences: In the same transaction, blank the sentences of a decision that leaves a personal space (`Proxiima.Decisions.afterMove`).
- recheckCurrentRoles: Re-read the caller's stored Group roles on both endpoints under the membership fences before commit (`recheckedAtCommit`).

**Transfer class**: The Memory series eligibility checked by transfer admission.

- schemaRefuses
- linkedToGoal
- eligibleMemory

**Transfer fence**: The storage checks that keep a captured transfer bound to its original series.

- lockBothOwners
- lockSeriesVersions
- requireSelectedVersion
- compareHeadOwner

**Named group**: The group a share names, as the caller stands to it.

- writesIn: `shareConsent` holds.
- readsAlone
- notIn
- doesNotExist

**Share step**: The steps of sharing a decision with a group. The preview runs the steps before `applyVetoes` and asks the vetoes too, and writes nothing.

- findOwnDecision: The decision is in the caller's own space, and the version named is the one to share.
- authorizeDestination: `shareConsent`, by the request's role or the stored membership (`destinationRoute`).
- checkSentences: Every sentence named is the caller's and can be given (`Proxiima.Decisions.give`).
- applyVetoes
- resolveDestinationEmbeddings
- moveOrJoin: Move the series, or join the correction of a group's decision to that decision (`Proxiima.Decisions.joinOrder`).
- withholdSentences: Blank every sentence the caller has in the decision that is not named.
- giveNamed: Fill the named sentences from their originals.
- recheckCurrentRole: `recheckedAtCommit`, for the consent of the destination.

**Group move step**: The admission checks of moving a group's memories into its caller's own personal space. No argument names the destination, so the call is the receiving side's consent.

- authorizeSource: Administration and management on the source group, which a personal space never has.
- applyVetoes
- resolveDestinationEmbeddings
- vetoEachTransfer: Under both fences, the host's veto on each version's transfer, as a transfer of that memory asks it, for every series `transferAdmitted` admits; one refusal moves nothing.
- moveAdmittedSeries: In the same transaction, move every series `transferAdmitted` admits, and count the rest and the group's Goals, which stay.
- recheckCurrentRole: Re-read a caller's stored Group role for administration and management under the membership fences before commit.

**Host group move lock**: The locks of a host's transaction that runs a complete group move.

- destinationRoute: The destination's embedding route revision lock, then its floor-write lock.
- ownerFences: The group's and the destination's owner fences, exclusive.
- hostsOwn: The host's own locks, its cap regime and group trees among them.
- roleRecheck: The membership trees, then the caller's owner-kind and person-projection keys, exclusive.

**current space key** = "current": The key selecting the session's current memory space.

**space write order** = \[resolve, narrow, authorizeVerb]: The admission order of a write into a selected space.

**group forest** = \[singleParent, distinctEndpoints, acyclic]: The invariants of a group containment edge.

**authority facts** = \[currentPersonRole, directRelations, registeredOwnerKind, containment]: An authority session fences the declared targets before returning role, registry and topology facts.

**authority fence order** = \[lockGroupTrees, verifyRoots, lockOwnerKinds, lockPersonProjections, verifyDirectGroupRoots]: Membership authority fence steps, in order.

**member page order** = \[memberId, relation]: The ordered key of a member page.

**owner gate order** = \[resolve, checkEffect, hostVeto, observe]: Owner gate steps, in order.

**owner list order** = \[personalFirst, ownerId]: Ordering across read, write and Goal owner lists.

**transfer order** = \[checkEntityKind, refuseOwnPersonalDestination, findVisibleSource, authorizeSource, authorizeDestination, checkSchema, refuseSameOwner, applyVetoes, resolveDestinationEmbeddings, moveSeries, withholdSentences, recheckCurrentRoles]: Owner transfer admission steps, in order.

**captured transfer** = \[lockBothOwners, lockSeriesVersions, requireSelectedVersion, compareHeadOwner]: A stale capture cannot transfer a replacement series at the same handle.

**share order** = \[findOwnDecision, authorizeDestination, checkSentences, applyVetoes, resolveDestinationEmbeddings, moveOrJoin, withholdSentences, giveNamed, recheckCurrentRole]: Share steps, in order.

**group move order** = \[authorizeSource, applyVetoes, resolveDestinationEmbeddings, vetoEachTransfer, moveAdmittedSeries, recheckCurrentRole]: Group move admission steps, in order.

**host group move order** = \[authorizeSource, applyVetoes, resolveDestinationEmbeddings, recheckCurrentRole, vetoEachTransfer, moveAdmittedSeries]: A host-owned complete move checks the current Group role under the membership fences before it reads the census. It refuses records that cannot transfer. The host may end membership after the move in that same transaction.

**group move fences** = \[lockBothOwners, compareHeadOwner]: Both owner fences, held exclusively, keep every writer off both owners' rows, so a group move takes no series lock and each head still moves by compare-and-set.

**host group move lock order** = \[destinationRoute, ownerFences, hostsOwn, roleRecheck]: The transaction begins with the move's first locks, a memory write's own first two, so waiting for them it holds nothing a write waits for, and the host's own locks cross no write admitted into either owner. One crossing stays: a write held through Group membership by the caller holds the caller's owner-kind keys shared while it waits for a cap regime the host holds, and the role recheck asks them exclusively. PostgreSQL aborts one side as a deadlock, or the host's lock timeout refuses its wait first; either answers retryable, and the host runs its whole transaction again (`Proxiima.Admission.retryTransaction`).

| access ceiling | rank |
| --- | --- |
| none | 0 |
| fact | 1 |
| abstraction | 2 |
| perspective | 3 |

- rank: The ordinal of a ceiling, with zero covering no memory.

| kind | covering ceiling |
| --- | --- |
| Fact | fact |
| Abstraction | abstraction |
| Perspective | perspective |

- covering ceiling: The lowest ceiling covering each of the three memory kinds.

| access ceiling | kind | covers |
| --- | --- | --- |
| none | Fact | no |
| none | Abstraction | no |
| none | Perspective | no |
| fact | Fact | yes |
| fact | Abstraction | no |
| fact | Perspective | no |
| abstraction | Fact | yes |
| abstraction | Abstraction | yes |
| abstraction | Perspective | no |
| perspective | Fact | yes |
| perspective | Abstraction | yes |
| perspective | Perspective | yes |

- covers: A direction-specific ceiling covers the selected memory kind and every lower kind.

| goal access | rank | can read | can work |
| --- | --- | --- | --- |
| none | 0 | no | no |
| reads | 1 | yes | no |
| works | 2 | yes | yes |

- rank: The ordering used to cap or join Goal access.
- can read: An owner role with Goal access reads the owner's Goals.
- can work: Only the work capability admits owner Goal work.

| read | write | ceiling admitted |
| --- | --- | --- |
| none | none | yes |
| none | fact | no |
| none | abstraction | no |
| none | perspective | no |
| fact | none | yes |
| fact | fact | yes |
| fact | abstraction | no |
| fact | perspective | no |
| abstraction | none | yes |
| abstraction | fact | yes |
| abstraction | abstraction | yes |
| abstraction | perspective | no |
| perspective | none | yes |
| perspective | fact | yes |
| perspective | abstraction | yes |
| perspective | perspective | yes |

- ceiling admitted: An owner role cannot write above its read ceiling.

| relation | relation label |
| --- | --- |
| admin | "admin" |
| editor | "editor" |
| viewer | "viewer" |
| ingest | "ingest" |

- relation label: The lowercase storage label of a membership relation.

| member add relation | member add relation |
| --- | --- |
| omitted | viewer |
| supplied (admin) | admin |
| supplied (editor) | editor |
| supplied (viewer) | viewer |
| supplied (ingest) | ingest |

- member add relation: Member-add uses the supplied relation and defaults an omitted relation to Viewer.

| preset | role presets |
| --- | --- |
| personal | read: perspective, write: perspective, goals: works, administers: yes, manages: no |
| member (admin) | read: perspective, write: perspective, goals: works, administers: yes, manages: yes |
| member (editor) | read: perspective, write: perspective, goals: works, administers: no, manages: no |
| member (viewer) | read: perspective, write: none, goals: works, administers: no, manages: no |
| member (ingest) | read: fact, write: fact, goals: none, administers: no, manages: no |

- role presets: The derived personal role and the available group membership presets.

| acts for | in scope | own space |
| --- | --- | --- |
| principal | yes | ofPrincipal |
| principal | no | none |
| forwardedPerson | yes | ofForwardedPerson |
| forwardedPerson | no | none |
| forwardedGroup | yes | none |
| forwardedGroup | no | none |

- own space: The caller's own space: the personal space of the person the request acts for, where the request has a role there. In a forwarded request its `owner` says whose space it is, not the writer it names in `by`.

| own space | writes facts | writes own space |
| --- | --- | --- |
| ofPrincipal | yes | yes |
| ofPrincipal | no | no |
| ofForwardedPerson | yes | yes |
| ofForwardedPerson | no | no |
| none | yes | no |
| none | no | no |

- writes own space: Whether a request may write to the caller's own space. A tool that writes there is listed, taught and run exactly then.

| registration state | registration | register owner |
| --- | --- | --- |
| unregistered | admit | personal |
| unregistered | createGroup | group |
| registered (personal) | admit | personal |
| registered (personal) | createGroup | — |
| registered (group) | admit | group |
| registered (group) | createGroup | group |

- register owner: The first owner registration fixes the kind. Explicit group creation refuses a personal ID.

| registration state | claimed kind | forwarded registration |
| --- | --- | --- |
| unregistered | person | admit |
| unregistered | group | createGroup |
| unregistered | unstated | — |
| registered (personal) | person | — |
| registered (personal) | group | — |
| registered (personal) | unstated | — |
| registered (group) | person | — |
| registered (group) | group | — |
| registered (group) | unstated | — |

- forwarded registration: What a forwarded call registers before it is bound to its owner. An owner the store holds is what the store holds them as, whatever the credential says. An owner it does not hold is registered as what the credential says, so a new person or group needs no visit of their own first. An owner nobody describes is not registered, and the call is refused.

| membership change | owner kind | membership consent |
| --- | --- | --- |
| bootstrapFirstAdmin | personal | hostBootstrap |
| bootstrapFirstAdmin | group | hostBootstrap |
| add | personal | parent |
| add | group | bothGroups |
| removeAll | personal | parent |
| removeAll | group | eitherGroup |
| removeOne | personal | parent |
| removeOne | group | eitherGroup |
| replace | personal | parent |
| replace | group | bothGroups |

- membership consent: Adding or changing a group edge needs both groups. Detaching needs either group, and person edits need the parent.

| had manager | has manager | preserves manager |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | yes |
| no | no | yes |

- preserves manager: An engine membership removal or replacement preserves a previously managed group.

| goal work path | works | administers | goal work admitted |
| --- | --- | --- | --- |
| hostBearer | yes | yes | yes |
| hostBearer | yes | no | yes |
| hostBearer | no | yes | no |
| hostBearer | no | no | no |
| delegated | yes | yes | yes |
| delegated | yes | no | no |
| delegated | no | yes | no |
| delegated | no | no | no |
| system | yes | yes | yes |
| system | yes | no | no |
| system | no | yes | no |
| system | no | no | no |

- goal work admitted: Goal work requires its own capability, with administration also required for delegated and system work.

| write | works | goal forget admitted |
| --- | --- | --- |
| none | yes | no |
| none | no | no |
| fact | yes | yes |
| fact | no | no |
| abstraction | yes | yes |
| abstraction | no | no |
| perspective | yes | yes |
| perspective | no | no |

- goal forget admitted: Whether a role that works an owner's Goals forgets and restores them. The Facts that tell of a Goal go and come back with it, so the role also writes the owner's Facts. The request path is asked by `goalWorkAdmitted`.

| transfer endpoint | transfer role source | transfer consent |
| --- | --- | --- |
| source | personalRole | administer |
| source | groupRole | administerAndManage |
| destination | personalRole | refuse |
| destination | groupRole | administerAndManage |

- transfer consent: A source administers and group endpoints must also manage. Receiving consent requires the group role.

| destination authority | destination route |
| --- | --- |
| rolePresent | requestRole |
| eligibleSubjectWithoutRole | storedMembership |
| ineligibleSubjectWithoutRole | refuse |

- destination route: Stored membership supplies destination consent only for an eligible subject whose request carries no destination role.

| write role source | rechecked at commit |
| --- | --- |
| personalSpace | no |
| bearerMembership | yes |
| delegatedMembership | yes |
| forwardedOrSystem | no |

- rechecked at commit: A role held through stored Group membership is read again under the membership fences in the transaction that commits the write; the write commits only if the stored role, met with the sealed one, still gives what the write needs. A transfer reads its Group destination's receiving consent the same way.

| transfer class | transfer admitted |
| --- | --- |
| schemaRefuses | no |
| linkedToGoal | no |
| eligibleMemory | yes |

- transfer admitted: A Memory series with Goal causality or a refusal in its schema cannot transfer.

| acts for | confined | hands over |
| --- | --- | --- |
| principal | yes | no |
| principal | no | yes |
| forwardedPerson | yes | no |
| forwardedPerson | no | no |
| forwardedGroup | yes | no |
| forwardedGroup | no | no |

- hands over: Whether a request may share a decision with a group or give the group a sentence, and is shown a preview of that. It takes the person's own role in two spaces. A forwarded request carries a role in one and no memberships, and a confined one may use one alone.

| owner kind | access ceiling | share consent |
| --- | --- | --- |
| personal | none | no |
| personal | fact | no |
| personal | abstraction | no |
| personal | perspective | no |
| group | none | no |
| group | fact | no |
| group | abstraction | no |
| group | perspective | yes |

- share consent: Whether a space takes a decision its writer shares, by the write ceiling the writer has there. The writer needs no administration, and the decision comes from their own space.

| named group | looks into |
| --- | --- |
| writesIn | yes |
| readsAlone | no |
| notIn | no |
| doesNotExist | no |

- looks into: Whether anything about the group is looked at, as whether it has room, and told by a preview or a share. The role is settled before.

✓ **a forwarders space is never the callers**: A forwarded request never reaches the space of the forwarder.

`∀ (acts : Proxiima.OwnerAuthority.ActsFor) (inScope : Bool), Proxiima.OwnerAuthority.ownSpace acts inScope = Proxiima.OwnerAuthority.OwnSpace.ofPrincipal → acts = Proxiima.OwnerAuthority.ActsFor.principal`

✓ **a request for a group has no own space**: A request for a group has no own space, and neither has a sign-in confined to a group, although its principal is a person. So neither writes to one.

`∀ (acts : Proxiima.OwnerAuthority.ActsFor) (inScope writesFacts : Bool), acts = Proxiima.OwnerAuthority.ActsFor.forwardedGroup ∨ inScope = false → Proxiima.OwnerAuthority.writesOwnSpace (Proxiima.OwnerAuthority.ownSpace acts inScope) writesFacts = false`

✓ **a new owner is registered as the credential says**: A forwarded call registers a new owner as exactly what its credential says.

`(∃ registration, Proxiima.OwnerAuthority.forwardedRegistration Proxiima.OwnerAuthority.RegistrationState.unregistered Proxiima.OwnerAuthority.ClaimedKind.person = some registration ∧ Proxiima.OwnerAuthority.registerOwner Proxiima.OwnerAuthority.RegistrationState.unregistered registration = some Proxiima.OwnerAuthority.OwnerKind.personal) ∧ ∃ registration, Proxiima.OwnerAuthority.forwardedRegistration Proxiima.OwnerAuthority.RegistrationState.unregistered Proxiima.OwnerAuthority.ClaimedKind.group = some registration ∧ Proxiima.OwnerAuthority.registerOwner Proxiima.OwnerAuthority.RegistrationState.unregistered registration = some Proxiima.OwnerAuthority.OwnerKind.group`

✓ **a credential never changes a registered owner**: A credential never changes what a registered owner is: the call registers nothing.

`∀ (kind : Proxiima.OwnerAuthority.OwnerKind) (claim : Proxiima.OwnerAuthority.ClaimedKind), Proxiima.OwnerAuthority.forwardedRegistration (Proxiima.OwnerAuthority.RegistrationState.registered kind) claim = none`

✓ **an editor forgets a goal and a viewer does not**: An editor of a group forgets its closed Goals, and a viewer works them and forgets none.

`Proxiima.OwnerAuthority.goalForgetAdmitted (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.editor)).write (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.editor)).goals.canWork = true ∧ (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.viewer)).goals.canWork = true ∧ Proxiima.OwnerAuthority.goalForgetAdmitted (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.viewer)).write (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.viewer)).goals.canWork = false`

✓ **membership roles rechecked**: Every role a membership removal can take away is read again at commit, the delegated one included.

`∀ (source : Proxiima.OwnerAuthority.WriteRoleSource), source = Proxiima.OwnerAuthority.WriteRoleSource.bearerMembership ∨ source = Proxiima.OwnerAuthority.WriteRoleSource.delegatedMembership → Proxiima.OwnerAuthority.recheckedAtCommit source = true`

✓ **only a persons own sign in hands over**: Nobody hands anything over for somebody else, and a sign-in confined to one space hands nothing out of it.

`∀ (acts : Proxiima.OwnerAuthority.ActsFor) (confined : Bool), Proxiima.OwnerAuthority.handsOver acts confined = true ↔ acts = Proxiima.OwnerAuthority.ActsFor.principal ∧ confined = false`

✓ **an editor shares and a viewer does not**: A member who writes in a group hands it a decision, and a member who only reads there does not.

`Proxiima.OwnerAuthority.shareConsent Proxiima.OwnerAuthority.OwnerKind.group (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.editor)).write = true ∧ Proxiima.OwnerAuthority.shareConsent Proxiima.OwnerAuthority.OwnerKind.group (Proxiima.OwnerAuthority.rolePresets (Proxiima.OwnerAuthority.Preset.member Proxiima.OwnerAuthority.Relation.viewer)).write = false`

✓ **only a writer shares**: Nothing less than the write ceiling of an editor takes a decision into a group.

`∀ (ceiling : Proxiima.OwnerAuthority.AccessCeiling), Proxiima.OwnerAuthority.shareConsent Proxiima.OwnerAuthority.OwnerKind.group ceiling = true ↔ ceiling = Proxiima.OwnerAuthority.AccessCeiling.perspective`

✓ **a share never reaches a person**: No role lets anybody put a decision into a person's space.

`∀ (ceiling : Proxiima.OwnerAuthority.AccessCeiling), Proxiima.OwnerAuthority.shareConsent Proxiima.OwnerAuthority.OwnerKind.personal ceiling = false`

✓ **a foreign group answers like none**: Somebody who only holds the id of a group is answered as if there were none.

`∀ (group : Proxiima.OwnerAuthority.NamedGroup), Proxiima.OwnerAuthority.looksInto group = true ↔ group = Proxiima.OwnerAuthority.NamedGroup.writesIn`

## Payloads

**Display source**: The sources for a projected Memory body.

- typedProjection
- readFallback

**Receipt field part**: The parts of a declared receipt field in byte order.

- nameLength
- nameBytes
- tag
- value

**Receipt presence**: An optional receipt field distinguishes omission, explicit absence and each present value.

- omitted
- absent
- present

**Content hash part**: The components of the durable Content hash input.

- domainLabel
- utf8SchemaId
- zeroByte
- durableLengthU64Le
- canonicalDurableBytes

**Content hash frame**: The opening frame and the frame repeated for each durable payload.

- header
- per payload

**Key text**: The text kinds available to a typed natural key.

- text
- paddedText

**Key scalar**: The registered scalar shapes projected into a natural key in field declaration order.

- uuid
- text
- i16
- i32
- i64
- bool

**Ingress shape**: The registered payload ingress shapes.

- typed
- opaqueCitedObject

**Schema name part**: The components of a schema contract's rendered ID.

- spiice
- name
- version

**Inventory filter**: How the schema catalog filters the registered payload inventory.

- allKinds
- selectedKind

**Inventory source**: Payload and resource sources of the schema inventory.

- allPayloadKinds
- selectedPayloadKind
- resourceAnswers

**Surface export**: Whether a surface export carries rows, obtains them from a declared source, or excludes them.

- rows
- allowlist
- derivedFromCarried
- unresolvedDerivation
- excluded

**Surface owner**: How a carried surface reaches its owner.

- ownColumn
- keyHome
- unreachable

**Sidecar owner mode**: The owner relation of a Memory sidecar.

- none
- pinned
- follows

**Pinned traversal**: The inverse scope affecting a pinned Memory sidecar.

- memoryFollowing
- wholeOwner
- sourceErase

**Pinned inverse target**: How an inverse targets a pinned row.

- skip
- stampedOwner
- stampedOwnerAndSource

**Stamp check**: The timing and direction of the inverse check for a stamped sidecar.

- sidecarInsert
- sidecarRepoint
- sidecarDelete
- memoryCommit

**Installation part**: What the installer records for a Memory sidecar.

- memoryForeignKey
- declaredSurface
- integrityTriggers
- ownerPolicy

**Existing reference**: How a reference installation resolves an existing key.

- none
- compatible
- incompatible
- secondCascadingMemoryParent

**Reference installation**: The result of installing a declared reference.

- add
- reuse
- refuse

**Loader primitive**: The ways a sidecar loader can provide a primitive.

- batch
- single
- neither

**Loader dispatch**: The three dispatch outcomes for sidecar loads.

- callBatch
- fanOutSingle
- internalError

**Stored key**: The source of decoded sidecar key values.

- supportedScalar
- paddedText
- null
- unsupported

**Stored key decode**: How a stored sidecar key is decoded.

- preserveType
- trimPadding
- refuse

**Schema spelling**: Text shape checked by the repository schema ID gate.

- lowercaseWithoutWhitespace
- notLowercase
- containsWhitespace

**Head request step**: The checks that resolve a typed sidecar head request before storage.

- positiveLimit
- registeredFact
- declaredNaturalKey
- declaredMemoryKey
- typedPrefixInContractOrder

**Storage schema source**: The sources of schema names in the composed database census.

- core
- activeSurface
- registeredSidecar
- retiredSurface

**Transfer refusal part**: The contract checks required before a pending transfer refusal can be used.

- reason
- enforcementSite

**Registration check**: The identifiers and behavior reconciled against core when binding a storage registration.

- schemaKind
- typedPayload
- naturalKey
- sidecarTable
- memoryKey
- ownerMode
- writeCapabilities

**Sidecar session filter**: A scoped sidecar session derives the owner from its permit and admits only narrower declared-table predicates.

- ownerFromPermit
- additionalPredicate

**Scope admission step**: The held prerequisites of a scoped payload admission.

- canonicalDistinctScopes
- fenceAndProbeEachScope
- lockSeries

**Sidecar write leg**: The writes coordinated by a permitted typed sidecar insertion.

- typedRow
- derivedProjection

**Fact table**: What a Fact schema declares about a table of its own, against what storage has registered.

- registered
- unregistered
- none
- noneButNeeded

**Fact payload write**: What storage does with the typed payload of a Fact write.

- writeRow
- admitWithoutRow
- refuse

**Export projection**: The data a surface contributes to an owner export.

- allFields
- declaredFields
- noRows

**Owned head column**: The columns available from the owned current sidecar head.

- handle
- exactVersion

**Fork copy check**: The checks on a typed fork copy.

- abstractionOrPerspective
- explicitCopyPolicy
- unpinnedSidecar

**display sources** = \[typedProjection, readFallback]: The sources for a Memory display body in priority order.

**receipt marker** = \[80, 75, 69, 89, 49, 0]: The opening marker of a receipt key.

**receipt string tag** = 115: Tag for a UTF-8 string.

**receipt bool tag** = 98: Tag for a one-byte Boolean.

**receipt u8 tag** = 49: Tag for an unsigned byte.

**receipt u32 tag** = 52: Tag for a big-endian unsigned 32-bit integer.

**receipt i32 tag** = 73: Tag for a big-endian signed 32-bit integer.

**receipt i64 tag** = 76: Tag for a big-endian signed 64-bit integer.

**receipt u64 tag** = 56: Tag for a big-endian unsigned 64-bit integer, also used by platform-sized counts.

**receipt uuid tag** = 117: Tag for 16 raw UUID bytes.

**receipt bytes tag** = 66: Tag for a length-framed byte sequence.

**receipt time tag** = 116: Tag for signed, big-endian, 128-bit epoch nanoseconds.

**receipt optional string tag** = 83: Tag for an optional UTF-8 string.

**receipt optional bool tag** = 79: Tag for an optional Boolean.

**receipt optional u8 tag** = 50: Tag for an optional unsigned byte.

**receipt optional u32 tag** = 53: Tag for an optional unsigned 32-bit integer.

**receipt optional i32 tag** = 105: Tag for an optional signed 32-bit integer.

**receipt optional i64 tag** = 108: Tag for an optional signed 64-bit integer.

**receipt optional u64 tag** = 57: Tag for an optional unsigned 64-bit integer or platform-sized count.

**receipt optional uuid tag** = 85: Tag for an optional UUID.

**receipt optional bytes tag** = 67: Tag for an optional byte sequence.

**receipt optional time tag** = 84: Tag for optional epoch nanoseconds.

**receipt list tag** = 91: Tag for a list preceded by its element count.

**receipt field order** = \[nameLength, nameBytes, tag, value]: A receipt field frames its UTF-8 name before its type tag and value.

**content hash bytes** = 32: The byte width of durable and kind-scoped Content digests.

**durable hash domain** = "proxiima-content-v1": The domain label of a durable Content hash input.

**durable hash order** = header: \[domainLabel, zeroByte], per payload: \[utf8SchemaId, zeroByte, durableLengthU64Le, canonicalDurableBytes, zeroByte]: The bytes hashed for the header and for each durable payload, in frame order.

**natural key scalars** = \[uuid, text (text), text (paddedText), i16, i32, i64, bool]: The scalar kinds available to a stateful Fact natural key.

**schema name order** = \[spiice, name, version]: A rendered schema ID places the spiice before the schema name and its version.

**core ordinal** = 0: The ordinal reserved for the core contract.

**projection table** = "projection": Projection relation name.

**projection memory column** = "memory\_id": Projection's Memory key column.

**projection memory foreign key** = "projection\_memory\_id\_fkey": Projection's Memory foreign key name.

**sidecar head page max** = 1000: The largest authorized page of typed sidecar heads.

**install memory sidecar** = \[memoryForeignKey, declaredSurface, integrityTriggers, ownerPolicy]: The Memory sidecar installer installs the key, declaration, integrity and owner policy together.

**resolve head request** = \[positiveLimit, registeredFact, declaredNaturalKey, declaredMemoryKey, typedPrefixInContractOrder]: A head page resolves SQL identifiers and prefix types from the frozen Fact contract.

**storage schema census** = \[core, activeSurface, registeredSidecar, retiredSurface]: The sorted storage schema census includes every schema reached from these sources.

**transfer refusal parts** = \[reason, enforcementSite]: A schema-declared transfer refusal carries its reason and its enforcement site.

**sidecar agreement** = \[schemaKind, typedPayload, naturalKey, sidecarTable, memoryKey, ownerMode, writeCapabilities]: PostgreSQL-side registration must agree with the frozen core registration and contract.

**session read filters** = \[ownerFromPermit, additionalPredicate]: The mandatory leading filter and optional narrowing inputs of a session read.

**scope admission order** = \[canonicalDistinctScopes, fenceAndProbeEachScope, lockSeries]: A scoped admission checks liveness under the shared scope fence before the series locks.

**sidecar write** = \[typedRow, derivedProjection]: The two legs of a sidecar write.

**owned head columns** = \[handle, exactVersion]: The columns read from the owned current sidecar head.

**fork copy checks** = \[abstractionOrPerspective, explicitCopyPolicy, unpinnedSidecar]: The sidecar loader requires an opted-in unpinned Abstraction or Perspective schema.

| declared | has scope id | scope selection |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- scope selection: The scope is present only when its kind is declared and its row ID is supplied.

| receipt presence | receipt presence |
| --- | --- |
| omitted | — |
| absent | 0 |
| present | 1 |

- receipt presence: The presence byte written after a declared optional field's tag.

| inventory filter | list schema inventory |
| --- | --- |
| allKinds | \[allPayloadKinds, resourceAnswers] |
| selectedKind | \[selectedPayloadKind, resourceAnswers] |

- list schema inventory: The kind filter controls payload entries while the resource schema inventory is independent.

| registered | has json schema | versioned schema available |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- versioned schema available: The schema resource replies only for a registered exact version with published JSON Schema.

| surface export | erase exportable | export projection |
| --- | --- | --- |
| rows | yes | allFields |
| allowlist | yes | declaredFields |
| derivedFromCarried | yes | noRows |
| unresolvedDerivation | no | noRows |
| excluded | no | noRows |

- erase exportable: The export policy of an erased surface must end at rows or an allowlist.
- export projection: The direct bundle projection follows the surface's declared export policy.

| surface owner | export owner |
| --- | --- |
| ownColumn | yes |
| keyHome | yes |
| unreachable | no |

- export owner: A carried surface serves an owner through its own column or its key's single home.

| sidecar owner mode | stamps owner |
| --- | --- |
| none | no |
| pinned | yes |
| follows | yes |

- stamps owner: Pinned and Follows sidecars stamp their Memory's owner into their own column at insertion.

| pinned traversal | pinned inverse |
| --- | --- |
| memoryFollowing | skip |
| wholeOwner | stampedOwner |
| sourceErase | stampedOwnerAndSource |

- pinned inverse: Memory-following traversal skips pinned rows; owner inverses select by stamped owner.

| sidecar owner mode | retired retain at source | enforce stamp |
| --- | --- | --- |
| none | yes | \[sidecarInsert, sidecarRepoint] |
| none | no | \[sidecarInsert, sidecarRepoint, sidecarDelete, memoryCommit] |
| pinned | yes | \[sidecarInsert, sidecarRepoint] |
| pinned | no | \[sidecarInsert, sidecarRepoint] |
| follows | yes | \[sidecarInsert, sidecarRepoint] |
| follows | no | \[sidecarInsert, sidecarRepoint, sidecarDelete, memoryCommit] |

- enforce stamp: Inserts and repoints require a declaration; reverse checks exempt pinned and retired retain-at-source sidecars.

| declared field | memory target | payload subjects |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- payload subjects: An emitted reference can ground payload-only provenance when its field and target are eligible.

| existing reference | install reference |
| --- | --- |
| none | add |
| compatible | reuse |
| incompatible | refuse |
| secondCascadingMemoryParent | refuse |

- install reference: Identical keys are reusable; conflicting keys and a second cascading Memory parent are refused.

| loader primitive | dispatch loader |
| --- | --- |
| batch | callBatch |
| single | fanOutSingle |
| neither | internalError |

- dispatch loader: A batch override serves directly; the default calls a single override or reports the missing primitive.

| stored key | decode stored key |
| --- | --- |
| supportedScalar | preserveType |
| paddedText | trimPadding |
| null | refuse |
| unsupported | refuse |

- decode stored key: PostgreSQL type identity drives decoding and null or unsupported keys are refused.

| schema spelling | schema id spelling |
| --- | --- |
| lowercaseWithoutWhitespace | yes |
| notLowercase | no |
| containsWhitespace | no |

- schema id spelling: A declared schema ID must be lowercase without whitespace.

| fact table | composes fact schema | fact payload write |
| --- | --- | --- |
| registered | yes | writeRow |
| unregistered | no | refuse |
| none | yes | admitWithoutRow |
| noneButNeeded | no | refuse |

- composes fact schema: A Fact schema composes with a registered table, or without a table when nothing it declares needs one; a natural key and a search projection both read the table.
- fact payload write: A Fact without a table is admitted and its typed fields are not stored; a declared table without a registration refuses the write. A schema evolution gives the same answer for the payload type of each target, before it changes a row of the Owner.

✓ **composes iff written**: Composition and write give one answer: a Fact schema composes exactly when storage does not refuse its typed payload.

`∀ (table : Proxiima.Payloads.FactTable), Proxiima.Payloads.composesFactSchema table = true ↔ Proxiima.Payloads.factPayloadWrite table ≠ Proxiima.Payloads.FactPayloadWrite.refuse`

## Publication

**Capture admission**: Whether a Fact is a new admission and carries a publication plan.

- replay
- quiet
- listenable

**Capture stage**: The possible capture stages before a listenable write can commit.

- capacity
- seal
- insert
- commit

**Capture failure**: The failures that prevent a Fact from capturing its event.

- payloadTooLarge
- capacity
- exportFailed
- sourceUnbound
- untypedWrite

**Capture refusal**: The engine's stable capture refusal categories.

- invalidArgument
- backpressure
- internal

**Envelope provenance**: The provenance fields of a captured envelope.

- deploymentSource
- admittedOwner
- authorizedModel
- hostBoundExtensions

**Envelope section**: The sections of a structured envelope.

- substrate
- extensions
- data

**Position attributes**: The spelling or presence of the subject and position attributes.

- neither
- subjectOnly
- sequenceOnly
- bothCanonical
- bothMalformed

**Forget delivery**: The delivery evidence on a record being forgotten.

- noDeliveredLane
- deliveredWithDebt
- deliveredWithoutDebt

**Retirement debt**: The debts on a record when removing a consumer.

- lastDebt
- otherDebt
- noDebtToConsumer

**Retention state**: The state of a retained record relative to the pruning horizon.

- pending
- publishedRecent
- publishedOld

**Lane event**: A lifecycle operation with the record state relevant to its decision.

- forget
- retire
- retain
- hardErase

**Record effect**: The lifecycle effect on the aggregate record.

- keep
- settle
- delete

**Lane effect**: The aggregate record effect and whether its origin survives.

- record
- preserves origin

**Lane state**: A consumer's current lease and delivery status.

- pending
- claimLive
- claimExpired
- published

**Mark result**: The mark result observed after a fenced batch update.

- published
- alreadyPublished
- staleClaim

**Origin evidence**: The storage evidence examined for an exact physical publication origin.

- retained
- erased
- missing

**Origin check lock**: The locks an origin check takes inside its caller's transaction.

- ownerFences
- versionLock

**Intake outcome**: The outcome of attempting intake for one claimed event.

- accepted
- rejected
- malformed
- intakeError
- panic
- timeout

**Http status class**: The relevant classes of HTTP response status.

- success
- badRequest
- unprocessable
- other

**Lane debt**: The remaining delivery debt of a captured record.

- none
- pending
- leased

**Sealed part**: The fixed metadata and bytes after the envelope is sealed.

- physicalFactId
- unversionedSchema
- versionedSchemaUri
- occurrenceTime
- bytes
- blake3Digest

**Queue evidence**: Which path proves full-queue backpressure.

- zeroLimit
- freshBelowLimit
- probedBelowLimit
- probedAtLeastLimit

**Mark timing**: When captured records become due for a mark batch.

- continuing
- leaseDeadline
- passEnds
- handBack

**Outbox capability**: The independent capabilities held by the host runtime.

- delivery
- registration
- retention
- exactOriginCheck

**Outbox operation**: Which publication calls a host-held capability grants.

- claim
- renew
- mark
- release
- register
- list
- retire
- prune
- checkOrigin

**Immutable publication field**: The recorded attribution and bytes reuse frozen at capture.

- physicalFact
- originalOwner
- originalSource
- eventId
- envelope
- digest

**Retention batch result**: The remaining work after a bounded retention delete.

- full
- short
- failed
- cancelled

**Delivery pass evidence**: The visible result of the records attempted in a pass.

- progress
- noProgressWithFailure
- noFailure

**default max pending** = 100000: The default pending-record ceiling.

**default max payload bytes** = 524288: The default serialized envelope ceiling in bytes.

**default retention seconds** = 604800: The default published-body retention in seconds.

**min retention seconds** = 60: The minimum positive published-body retention in seconds.

**retention off seconds** = 0: The configured retention value that disables pruning.

**min lease seconds** = 1: The minimum duration of a publication claim in seconds.

**backlog fresh seconds** = 30: The publication backlog estimate freshness window in seconds.

**backlog refresh seconds** = 10: The shortest interval in seconds between backlog estimate refreshes.

**cloud events spec version** = "1.0": The structured CloudEvents specification version.

**data content type** = "application/json": The media type of the typed payload.

**max extension name chars** = 20: The longest CloudEvents extension name.

**max extension value bytes** = 256: The longest string extension value in bytes.

**first sequence** = 1: The initial positive sequence allocated to a series.

**sequence digits** = 20: Series positions are padded to this many decimal digits.

**default consumer** = "default": The default durable consumer lane seeded by the installation.

**max consumer name bytes** = 63: The longest consumer name in bytes.

**max publisher id bytes** = 128: The longest publisher label in bytes.

**drain batch** = 64: The number of records a drain leases at once.

**drain lease seconds** = 30: The default duration of a drain's claim in seconds.

**poll floor millis** = 500: The first poll wait of an idle or failed drain in milliseconds.

**poll ceiling seconds** = 30: The maximum wait in seconds before polling again.

**intake timeout seconds** = 5: The deadline in seconds for one intake attempt.

**flush lease divisor** = 2: Dispatch a pending mark by this divisor of the renewed claim duration.

**retention batch** = 1000: The maximum records in one retention transaction.

**retention interval seconds** = 60: The interval between complete retention passes in seconds.

**http consumer** = "http": The name of the built-in HTTP consumer lane.

**http request timeout millis** = 4500: The HTTP request deadline in milliseconds.

**http content type** = "application/cloudevents+json": The structured CloudEvents HTTP media type.

**http delivery count header** = "Proxiima-Delivery-Count": The HTTP header carrying the count of delivery claims.

**http reason chars** = 512: The maximum characters retained from a receiver rejection reason.

**capture order** = \[capacity, seal, insert, commit]: The capture pipeline checks capacity, seals the envelope, inserts it before committing.

**stamped provenance** = \[deploymentSource, admittedOwner, authorizedModel, hostBoundExtensions]: The capture plan stamps source, owner and authorized host provenance.

**envelope section order** = \[substrate, extensions, data]: The serialization order of structured event sections.

**origin check order** = \[ownerFences, versionLock]: The shared fences of the argued original owner and of the Fact's owner the caller can see, sorted together, then the Fact's version lock. The order is not canonical across the caller's unit: a host-state unit holds its own owner's fence before its callback asks, so the check can take another owner's fence after it, the reverse of a transfer between the two. PostgreSQL then aborts one of them as a deadlock, a transient conflict: an aborted transfer reruns whole (`Proxiima.Admission.retryTransaction`), and an aborted unit answers `capacity_exhausted` (`Proxiima.HostState.unitRetriedWhole`); a fresh unit runs only if the caller retries.

**sealed event identity** = \[physicalFactId, unversionedSchema, versionedSchemaUri, occurrenceTime, bytes, blake3Digest]: The envelope identity binds the physical Fact, schema, occurrence, bytes and digest.

**immutable publication** = \[physicalFact, originalOwner, originalSource, eventId, envelope, digest]: Publication identity, attribution and envelope bytes survive transfer unchanged.

| capture admission | atomic capture |
| --- | --- |
| replay | no |
| quiet | no |
| listenable | yes |

- atomic capture: Only a fresh listenable admission captures an outbox event in its transaction.

| capture failure | capture refusal |
| --- | --- |
| payloadTooLarge | invalidArgument |
| capacity | backpressure |
| exportFailed | invalidArgument |
| sourceUnbound | internal |
| untypedWrite | invalidArgument |

- capture refusal: Export and payload defects are invalid input, queue exhaustion is backpressure and missing source is internal.

| has listenable | source bound | composition admitted |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | yes |
| no | no | yes |

- composition admitted: A frozen registry needs a producer source exactly when it has at least one listenable schema.

| listenable | has json schema | schema freeze admitted |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | yes |
| no | no | yes |

- schema freeze admitted: A listenable schema must resolve to a typed JSON schema before freeze.

| position attributes | subject position admitted |
| --- | --- |
| neither | no |
| subjectOnly | no |
| sequenceOnly | no |
| bothCanonical | yes |
| bothMalformed | no |

- subject position admitted: A stored event must carry a canonical pair of subject and position attributes.

| lane event | lane lifecycle |
| --- | --- |
| forget (noDeliveredLane) | record: delete, preserves origin: yes |
| forget (deliveredWithDebt) | record: settle, preserves origin: yes |
| forget (deliveredWithoutDebt) | record: keep, preserves origin: yes |
| retire (lastDebt) | record: settle, preserves origin: yes |
| retire (otherDebt) | record: keep, preserves origin: yes |
| retire (noDebtToConsumer) | record: keep, preserves origin: yes |
| retain (pending) | record: keep, preserves origin: yes |
| retain (publishedRecent) | record: keep, preserves origin: yes |
| retain (publishedOld) | record: delete, preserves origin: yes |
| hardErase | record: delete, preserves origin: no |

- lane lifecycle: Decide the aggregate record and origin effects of a lifecycle operation.

| lane state | lane claimable |
| --- | --- |
| pending | yes |
| claimLive | no |
| claimExpired | yes |
| published | no |

- lane claimable: Claim only pending work and expired claims of the selected consumer.

| exact live claim | origin eligible | can mark |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- can mark: A live exact claim may mark only if the retained origin remains eligible.

| changed | published | mark verdict |
| --- | --- | --- |
| yes | yes | published |
| yes | no | published |
| no | yes | alreadyPublished |
| no | no | staleClaim |

- mark verdict: Report a newly updated lane first, then an already published lane, then a stale claim.

| origin evidence | origin eligible |
| --- | --- |
| retained | yes |
| erased | no |
| missing | no |

- origin eligible: Hand over and mark only when the publication origin is retained and eligible.

| intake outcome | owes mark |
| --- | --- |
| accepted | yes |
| rejected | yes |
| malformed | no |
| intakeError | no |
| panic | no |
| timeout | no |

- owes mark: The runtime owes a mark after either durable decision and retries failures.

| claim boundary | hand back |
| --- | --- |
| opened | no |
| closed | no |
| cancelled | yes |

- hand back: Cancellation hands back work in flight.

| http status class | http acknowledgement |
| --- | --- |
| success | accepted |
| badRequest | rejected |
| unprocessable | rejected |
| other | intakeError |

- http acknowledgement: Success and 400 or 422 settle a lane, while other HTTP statuses are retryable.

| lane debt | aggregate settled |
| --- | --- |
| none | yes |
| pending | no |
| leased | no |

- aggregate settled: A record is settled precisely when no delivery debt remains.

| queue evidence | within queue ceiling |
| --- | --- |
| zeroLimit | no |
| freshBelowLimit | yes |
| probedBelowLimit | yes |
| probedAtLeastLimit | no |

- within queue ceiling: A low fresh estimate or low exact probe permits capture; a zero or saturated ceiling refuses it.

| mark timing | flush accepted |
| --- | --- |
| continuing | no |
| leaseDeadline | yes |
| passEnds | yes |
| handBack | yes |

- flush accepted: Send outstanding marks when the lease-relative deadline arrives or the pass hands back or ends.

| outbox capability | host outbox operations |
| --- | --- |
| delivery | \[claim, renew, mark, release] |
| registration | \[register, list, retire] |
| retention | \[prune] |
| exactOriginCheck | \[checkOrigin] |

- host outbox operations: Delivery, administration, retention and origin eligibility use disjoint ports.

| retention batch result | prune again |
| --- | --- |
| full | yes |
| short | no |
| failed | no |
| cancelled | no |

- prune again: Only a full retention batch calls for another transaction in the same pass.

| delivery pass evidence | delivery pass failed |
| --- | --- |
| progress | no |
| noProgressWithFailure | yes |
| noFailure | no |

- delivery pass failed: Only a pass with a failure and no successful mark reports its first failure.

## Query

**Read at**: A point read selects the named admission or the newest readable admission of its series.

- version
- seriesHead

**History**: An ordered query can select only live heads or also live superseded admissions.

- headsOnly
- includeSuperseded

**Read owner**: Which stored owner a Memory projection can name in the current session.

- currentLocal
- otherLocal
- remote
- unknown

**Remote outcome**: The result of looking up a requested version through its issuing store.

- found
- absent
- erased
- unknownStore
- unanswered

**Batch answer**: The three outcomes of another store's UUID in the wire batch.

- found
- missing
- unanswered

**Remote identity**: How a remote admission compares with the requested admission.

- sameVersion
- otherVersionOfStore
- otherStore

**Implicit route**: The store route for a query without an explicit store selection.

- localOnly
- uniqueRemote
- allReadable

**Remote schema matches**: How many readable remote stores declare the selected schema.

- none
- one
- multiple

**Store selection**: The caller's selection when remote inventory fails to answer.

- implicit
- explicitLocal
- explicitRemote

**Inventory fallback**: How the query proceeds without a remote inventory answer.

- localWithUnanswered
- validateLocalSelection
- retryableRefusal

**Descending page key**: A page's ordered keys are compared newest first.

- seriesHandle
- createdAt
- observedAt
- admissionId

**Search time basis**: The clock of a search's window and of its order of recency: the day a memory is about, which is the default, or the day it was stored.

- observed
- created

**Clock time**: The time of a memory that a clock reads.

- occurrence: When a Fact happened or was said.
- storing: When the memory was stored.

**Ascending page key**: A page's ordered keys are compared oldest first.

- occurredAt
- admissionId

**Conversation start**: Where a read of one conversation starts. A turn names its own conversation and owner, so no caller can pair a turn with another conversation.

- beginning
- turn

**Cursor encoding**: The two wire encodings of a cursor envelope.

- json
- unpaddedBase64Url

**Cursor input**: Distinguish result shaping, position and presentation when minting a cursor.

- resultFilter
- resultOrder
- resumePosition
- pageSize
- presentation

**Cursor binding**: Where an input to a paged response belongs in the continuation.

- fingerprint
- keyset
- excluded

**Cursor check**: The fields checked before a cursor exposes its continuation.

- formatVersion
- queryFingerprint

**Cursor kind**: The two keysets used by ordered queries.

- memory
- goal

**Stream**: An ordered query over one entity kind or the mixed Memory stream.

- mixed
- fact
- abstraction
- perspective
- goal

**Exact filter**: A nonempty exact filter selects Goal handles, evidence or motivation pins, Fact references to Goals, tags, or the turns of one conversation.

- goalHandles
- goalMemoryPins
- referencedGoalHandles
- tags
- conversation

**Id stream**: The two row streams an exact-id read can name.

- memory
- goal

**Tag match**: Nonempty exact tag predicates check overlap or containment on one declared tag column.

- any
- all

**Owner page stage**: The stages of an ordered page assembled from indexed owner streams.

- filterVisibleRows
- limitPerOwner
- mergeAndLimit

**Motivation**: An unrestricted motivation filter, no motivations, or a set of matching Perspectives.

- any
- unmotivated
- matchingPerspectives

**Read surface**: The two authority gates used by row reads and the graph overview.

- rows
- graphOverview

**Entry authorization step**: Steps for authorizing a caller's explicit list of entry reads.

- loadVisibleEntriesTogether
- authorizeInRequestOrder

**Limit input**: A page limit before defaulting or clamping.

- omitted
- zero
- withinBound
- aboveBound

**Limit action**: The action for an ordered page limit.

- useDefault
- refuse
- keep
- clamp

**Trimmed length**: The lengths distinguished after trimming whitespace and counting characters.

- blank
- withinBound
- oversized

**Text admission**: The field can be accepted, refused as blank, or refused with an exceeded bound.

- accept
- blank
- tooLong

**Recall goal slot**: Which Perspective heads of the selected space can supply an assigned Goal for the remaining recall space; a Goal that is itself the last question match occupies it.

- available
- question
- occupied

**Turn place**: Where a search answers the conversation turns it matches.

- memories: Among the memories, paged with them.
- conversations: Apart from the memories, on the first page alone.
- absent: The request's own filters leave no turn, or its first page answered them.

**Said order**: How the time a turn was said compares with another turn's.

- later
- sameInstant
- earlier
- otherUnknown: Only this turn's time is known.
- unknown: Only the other turn's time is known.
- bothUnknown

**Recall declaration**: What a memory schema's search declaration says about recall's question search. Goals are searched by title and text whatever their schema declares.

- noSurface: No search surface: no search reads a memory of it.
- searched: A search surface recall's question search reads.
- leftOut: A search surface recall's question search leaves out.

**remote timeout seconds** = 2: The default per-store request timeout in seconds.

**remote batch deadline seconds** = 10: The shared deadline in seconds for an origin batch.

**max remote reads per store** = 8: The maximum concurrent origin reads per store in a batch.

**goal page keys** = \[seriesHandle, admissionId]: The Goal keyset puts its stable series handle before the version ID.

**conversation page keys** = \[occurredAt, admissionId]: One conversation is read in the order said: by occurrence, then by admission.

**conversation page default** = 20: Default size of a page of one conversation.

**conversation page max** = 50: Ceiling for a page of one conversation.

**cursor encoding** = \[json, unpaddedBase64Url]: Serialize the envelope as JSON and encode its bytes as unpadded base64url.

**cursor checks** = \[formatVersion, queryFingerprint]: Validate a decoded cursor's version and then its query fingerprint.

**cursor version** = 1: Initial version of the fingerprinted cursor envelope.

**cursor fingerprint hex chars** = 16: The query binding fingerprint width in hexadecimal characters.

**owner page stages** = \[filterVisibleRows, limitPerOwner, mergeAndLimit]: Apply visibility and query predicates before each owner limit, then merge and bound the page.

**entry authorization** = \[loadVisibleEntriesTogether, authorizeInRequestOrder]: Fetch visibility in one batch and then authorize each entry in request order.

**default page limit** = 50: Default size of a common ordered page when the caller omits its limit.

**max page limit** = 200: Ceiling for the common ordered-page limit.

**max batch memory ids** = 100: Maximum input UUIDs in one batch read, forget or restore, before deduplication.

**max query chars** = 512: Maximum accepted query length in characters after trimming.

**default recall limit** = 16: Default for the most sketches a recall returns, the Goals beyond it aside.

**max recall limit** = 32: The most sketches a recall may be asked for, the Goals beyond it aside.

**max recall subjects** = 16: Maximum number of subjects in a recall cue.

**sketch chars** = 160: Characters of a recall sketch cut from the start of a text. A turn's sketch is the passage nearest to the question where that reaches further, at most `Proxiima.Embeddings.passageChars`.

**recall text chars** = 240: Characters of a memory's own text beside its sketch in a recall. Of a longer text the passage nearest to the question is shown where it is known and this start does not hold it, at most `Proxiima.Embeddings.passageChars`.

**earlier versions max** = 4: The most earlier versions a memory read names beside the version it reads, the newest ones.

**recall named goals max** = 4: The most Goals a recall that also answers memories shows for its question, the best ones as the search of the memories finds and ranks them, and a second ranking after it where the host serves one (`Proxiima.Search.rerankedRead`). Where the limit is full they stand beyond it: the memories nearest to a question fill it however far they are, so a Goal waiting for a free place would never be shown. A recall of Goals alone shows as many as its limit.

| history | live | visible head | includes version |
| --- | --- | --- | --- |
| headsOnly | yes | yes | yes |
| headsOnly | yes | no | no |
| headsOnly | no | yes | no |
| headsOnly | no | no | no |
| includeSuperseded | yes | yes | yes |
| includeSuperseded | yes | no | yes |
| includeSuperseded | no | yes | no |
| includeSuperseded | no | no | no |

- includes version: Select a live row, and in a head-only window require that it is a visible head.

| local store | explicit space | validate read space |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- validate read space: Check the space on the local route or when a space is supplied explicitly.

| read owner | space label |
| --- | --- |
| currentLocal | current |
| otherLocal | ownerUuid |
| remote | ownerUuid |
| unknown | — |

- space label: Label the stored owner with its key, or use null when the owner is unknown.

| in own space | asker wrote it | written by another |
| --- | --- | --- |
| yes | yes | no |
| yes | no | no |
| no | yes | no |
| no | no | yes |

- written by another: An answer says of a memory that another member wrote it, so that its "I" and "my" are not taken for the asker's. What stands in the asker's own space is theirs, whoever stored it for them.

| remote outcome | batch answer |
| --- | --- |
| found | found |
| absent | missing |
| erased | missing |
| unknownStore | missing |
| unanswered | unanswered |

- batch answer: A batch separates answered absence from an unanswered, retryable read.

| read at | remote identity | accepts remote version |
| --- | --- | --- |
| version | sameVersion | yes |
| version | otherVersionOfStore | no |
| version | otherStore | no |
| seriesHead | sameVersion | yes |
| seriesHead | otherVersionOfStore | yes |
| seriesHead | otherStore | no |

- accepts remote version: Exact replies must echo the requested admission, and head replies must come from the requested store.

| local matches | remote schema matches | implicit route |
| --- | --- | --- |
| yes | none | localOnly |
| yes | one | allReadable |
| yes | multiple | allReadable |
| no | none | allReadable |
| no | one | uniqueRemote |
| no | multiple | allReadable |

- implicit route: A uniquely declared schema routes to its store; otherwise query all readable stores.

| includes local | duplicates | accepts inventory |
| --- | --- | --- |
| yes | yes | no |
| yes | no | no |
| no | yes | no |
| no | no | yes |

- accepts inventory: Reject a remote inventory containing the local number or repeated numbers.

| store selection | inventory fallback |
| --- | --- |
| implicit | localWithUnanswered |
| explicitLocal | validateLocalSelection |
| explicitRemote | retryableRefusal |

- inventory fallback: Preserve explicit local selection, flag implicit fallback, and refuse explicit remote selection.

| selected remote | continuation | asks remote stores |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- asks remote stores: A page past the newest row, a continuation that reuses the local cursor or a listing that skips its newest rows, asks no remote store; only the first page asks them for hits.

| search time basis | occurs | clock time |
| --- | --- | --- |
| observed | yes | occurrence |
| observed | no | storing |
| created | yes | storing |
| created | no | storing |

- clock time: The time a clock reads of a memory with or without an occurrence, which Facts alone have (`Proxiima.Memory.occurrenceSource`).

| search time basis | search recency keys |
| --- | --- |
| observed | \[observedAt, admissionId] |
| created | \[createdAt, admissionId] |

- search recency keys: A recency search resumes by the selected timestamp and then by admission ID.

| conversation start | owner readable | turn readable | conversation admitted |
| --- | --- | --- | --- |
| beginning | yes | yes | yes |
| beginning | yes | no | yes |
| beginning | no | yes | no |
| beginning | no | no | no |
| turn | yes | yes | yes |
| turn | yes | no | no |
| turn | no | yes | no |
| turn | no | no | no |

- conversation admitted: What admits the read is the owner's read gate, for either start. A read from a turn reads that turn first. That a Goal shows a turn to a reader admits that turn and not the conversation around it.

| cursor input | cursor binding |
| --- | --- |
| resultFilter | fingerprint |
| resultOrder | fingerprint |
| resumePosition | keyset |
| pageSize | excluded |
| presentation | excluded |

- cursor binding: Filters and order bind the fingerprint, the resume position forms the keyset, and page size and presentation are excluded.

| cursor kind | stream | cursor matches stream |
| --- | --- | --- |
| memory | mixed | no |
| memory | fact | yes |
| memory | abstraction | yes |
| memory | perspective | yes |
| memory | goal | no |
| goal | mixed | no |
| goal | fact | no |
| goal | abstraction | no |
| goal | perspective | no |
| goal | goal | yes |

- cursor matches stream: A continuation requires exactly one stream and its matching keyset kind.

| exact filter | stream | accepts exact filter |
| --- | --- | --- |
| goalHandles | mixed | no |
| goalHandles | fact | no |
| goalHandles | abstraction | no |
| goalHandles | perspective | no |
| goalHandles | goal | yes |
| goalMemoryPins | mixed | no |
| goalMemoryPins | fact | no |
| goalMemoryPins | abstraction | no |
| goalMemoryPins | perspective | no |
| goalMemoryPins | goal | yes |
| referencedGoalHandles | mixed | no |
| referencedGoalHandles | fact | yes |
| referencedGoalHandles | abstraction | no |
| referencedGoalHandles | perspective | no |
| referencedGoalHandles | goal | no |
| tags | mixed | no |
| tags | fact | yes |
| tags | abstraction | yes |
| tags | perspective | yes |
| tags | goal | no |
| conversation | mixed | no |
| conversation | fact | yes |
| conversation | abstraction | no |
| conversation | perspective | no |
| conversation | goal | no |

- accepts exact filter: Nonempty exact filters are accepted only on a stream that implements them.

| names memories | names goals | id stream | id read answers |
| --- | --- | --- | --- |
| yes | yes | memory | yes |
| yes | yes | goal | yes |
| yes | no | memory | yes |
| yes | no | goal | no |
| no | yes | memory | no |
| no | yes | goal | yes |
| no | no | memory | yes |
| no | no | goal | yes |

- id read answers: A read naming no id answers every stream its filters admit. An exact-id read answers only the streams it names ids for: memory ids or series handles name memories, Goal version ids name Goals.

| tag match | any match | all match | matches tags |
| --- | --- | --- | --- |
| any | yes | yes | yes |
| any | yes | no | yes |
| any | no | yes | no |
| any | no | no | no |
| all | yes | yes | yes |
| all | yes | no | no |
| all | no | yes | yes |
| all | no | no | no |

- matches tags: Any requires at least one matching tag, and All requires every requested tag on that row.

| stream | memory page extra rows |
| --- | --- |
| mixed | 0 |
| fact | 1 |
| abstraction | 1 |
| perspective | 1 |
| goal | 1 |

- memory page extra rows: Fetch one extra row for an exhaustion witness in single-stream ordered reads.

| motivation | has motivation | intersects | matches motivation |
| --- | --- | --- | --- |
| any | yes | yes | yes |
| any | yes | no | yes |
| any | no | yes | yes |
| any | no | no | yes |
| unmotivated | yes | yes | no |
| unmotivated | yes | no | no |
| unmotivated | no | yes | yes |
| unmotivated | no | no | yes |
| matchingPerspectives | yes | yes | yes |
| matchingPerspectives | yes | no | no |
| matchingPerspectives | no | yes | no |
| matchingPerspectives | no | no | no |

- matches motivation: Match the Goal's motivation against the selected filter and Perspective intersection.

| read surface | rows readable | owner admin | permits read surface |
| --- | --- | --- | --- |
| rows | yes | yes | yes |
| rows | yes | no | yes |
| rows | no | yes | no |
| rows | no | no | no |
| graphOverview | yes | yes | yes |
| graphOverview | yes | no | no |
| graphOverview | no | yes | yes |
| graphOverview | no | no | no |

- permits read surface: Row reads use row visibility and the graph overview requires owner administration.

| readable | lock | writable | permits owner version read |
| --- | --- | --- | --- |
| yes | yes | yes | yes |
| yes | yes | no | no |
| yes | no | yes | yes |
| yes | no | no | yes |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | no |

- permits owner version read: An ordered owner read needs read authority, and a row-locking read also needs write authority.

| live memory parent | goal parent | readable sketch |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- readable sketch: A requested sketch needs either a readable live Memory or a readable Goal parent.

| limit input | page limit |
| --- | --- |
| omitted | useDefault |
| zero | refuse |
| withinBound | keep |
| aboveBound | clamp |

- page limit: Default an omitted limit, refuse zero, keep a positive limit up to the ceiling, and clamp above it.

| trimmed length | admit trimmed text |
| --- | --- |
| blank | blank |
| withinBound | accept |
| oversized | tooLong |

- admit trimmed text: Reject blank or oversized trimmed text with distinct reasons.

| has question | has subjects | recall has cue |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | yes |
| no | yes | yes |
| no | no | no |

- recall has cue: Recall requires a nonblank question or at least one subject.

| recall goal slot | explicit subject | recall goal source |
| --- | --- | --- |
| available | yes | yes |
| available | no | yes |
| question | yes | yes |
| question | no | no |
| occupied | yes | no |
| occupied | no | no |

- recall goal source: Free slots accept any recalled head of the selected space. Only a supplied Perspective can displace the last question match.

| ranked | named | admitted | continuation | turn place |
| --- | --- | --- | --- | --- |
| yes | yes | yes | yes | memories |
| yes | yes | yes | no | memories |
| yes | yes | no | yes | absent |
| yes | yes | no | no | absent |
| yes | no | yes | yes | absent |
| yes | no | yes | no | conversations |
| yes | no | no | yes | absent |
| yes | no | no | no | absent |
| no | yes | yes | yes | memories |
| no | yes | yes | no | memories |
| no | yes | no | yes | absent |
| no | yes | no | no | absent |
| no | no | yes | yes | memories |
| no | no | yes | no | memories |
| no | no | no | yes | absent |
| no | no | no | no | absent |

- turn place: Turns stand apart from the memories in a search that has a query and does not name their schema, and a listing keeps them; `admitted` says that another schema, an exclusion, another kind or a tag does not leave them out.

| same owner | same tool | other conversation | same speaker | same text | both times known | same instant | same message |
| --- | --- | --- | --- | --- | --- | --- | --- |
| yes | yes | yes | yes | yes | yes | yes | yes |
| yes | yes | yes | yes | yes | yes | no | no |
| yes | yes | yes | yes | yes | no | yes | no |
| yes | yes | yes | yes | yes | no | no | no |
| yes | yes | yes | yes | no | yes | yes | no |
| yes | yes | yes | yes | no | yes | no | no |
| yes | yes | yes | yes | no | no | yes | no |
| yes | yes | yes | yes | no | no | no | no |
| yes | yes | yes | no | yes | yes | yes | no |
| yes | yes | yes | no | yes | yes | no | no |
| yes | yes | yes | no | yes | no | yes | no |
| yes | yes | yes | no | yes | no | no | no |
| yes | yes | yes | no | no | yes | yes | no |
| yes | yes | yes | no | no | yes | no | no |
| yes | yes | yes | no | no | no | yes | no |
| yes | yes | yes | no | no | no | no | no |
| yes | yes | no | yes | yes | yes | yes | no |
| yes | yes | no | yes | yes | yes | no | no |
| yes | yes | no | yes | yes | no | yes | no |
| yes | yes | no | yes | yes | no | no | no |
| yes | yes | no | yes | no | yes | yes | no |
| yes | yes | no | yes | no | yes | no | no |
| yes | yes | no | yes | no | no | yes | no |
| yes | yes | no | yes | no | no | no | no |
| yes | yes | no | no | yes | yes | yes | no |
| yes | yes | no | no | yes | yes | no | no |
| yes | yes | no | no | yes | no | yes | no |
| yes | yes | no | no | yes | no | no | no |
| yes | yes | no | no | no | yes | yes | no |
| yes | yes | no | no | no | yes | no | no |
| yes | yes | no | no | no | no | yes | no |
| yes | yes | no | no | no | no | no | no |
| yes | no | yes | yes | yes | yes | yes | no |
| yes | no | yes | yes | yes | yes | no | no |
| yes | no | yes | yes | yes | no | yes | no |
| yes | no | yes | yes | yes | no | no | no |
| yes | no | yes | yes | no | yes | yes | no |
| yes | no | yes | yes | no | yes | no | no |
| yes | no | yes | yes | no | no | yes | no |
| yes | no | yes | yes | no | no | no | no |
| yes | no | yes | no | yes | yes | yes | no |
| yes | no | yes | no | yes | yes | no | no |
| yes | no | yes | no | yes | no | yes | no |
| yes | no | yes | no | yes | no | no | no |
| yes | no | yes | no | no | yes | yes | no |
| yes | no | yes | no | no | yes | no | no |
| yes | no | yes | no | no | no | yes | no |
| yes | no | yes | no | no | no | no | no |
| yes | no | no | yes | yes | yes | yes | no |
| yes | no | no | yes | yes | yes | no | no |
| yes | no | no | yes | yes | no | yes | no |
| yes | no | no | yes | yes | no | no | no |
| yes | no | no | yes | no | yes | yes | no |
| yes | no | no | yes | no | yes | no | no |
| yes | no | no | yes | no | no | yes | no |
| yes | no | no | yes | no | no | no | no |
| yes | no | no | no | yes | yes | yes | no |
| yes | no | no | no | yes | yes | no | no |
| yes | no | no | no | yes | no | yes | no |
| yes | no | no | no | yes | no | no | no |
| yes | no | no | no | no | yes | yes | no |
| yes | no | no | no | no | yes | no | no |
| yes | no | no | no | no | no | yes | no |
| yes | no | no | no | no | no | no | no |
| no | yes | yes | yes | yes | yes | yes | no |
| no | yes | yes | yes | yes | yes | no | no |
| no | yes | yes | yes | yes | no | yes | no |
| no | yes | yes | yes | yes | no | no | no |
| no | yes | yes | yes | no | yes | yes | no |
| no | yes | yes | yes | no | yes | no | no |
| no | yes | yes | yes | no | no | yes | no |
| no | yes | yes | yes | no | no | no | no |
| no | yes | yes | no | yes | yes | yes | no |
| no | yes | yes | no | yes | yes | no | no |
| no | yes | yes | no | yes | no | yes | no |
| no | yes | yes | no | yes | no | no | no |
| no | yes | yes | no | no | yes | yes | no |
| no | yes | yes | no | no | yes | no | no |
| no | yes | yes | no | no | no | yes | no |
| no | yes | yes | no | no | no | no | no |
| no | yes | no | yes | yes | yes | yes | no |
| no | yes | no | yes | yes | yes | no | no |
| no | yes | no | yes | yes | no | yes | no |
| no | yes | no | yes | yes | no | no | no |
| no | yes | no | yes | no | yes | yes | no |
| no | yes | no | yes | no | yes | no | no |
| no | yes | no | yes | no | no | yes | no |
| no | yes | no | yes | no | no | no | no |
| no | yes | no | no | yes | yes | yes | no |
| no | yes | no | no | yes | yes | no | no |
| no | yes | no | no | yes | no | yes | no |
| no | yes | no | no | yes | no | no | no |
| no | yes | no | no | no | yes | yes | no |
| no | yes | no | no | no | yes | no | no |
| no | yes | no | no | no | no | yes | no |
| no | yes | no | no | no | no | no | no |
| no | no | yes | yes | yes | yes | yes | no |
| no | no | yes | yes | yes | yes | no | no |
| no | no | yes | yes | yes | no | yes | no |
| no | no | yes | yes | yes | no | no | no |
| no | no | yes | yes | no | yes | yes | no |
| no | no | yes | yes | no | yes | no | no |
| no | no | yes | yes | no | no | yes | no |
| no | no | yes | yes | no | no | no | no |
| no | no | yes | no | yes | yes | yes | no |
| no | no | yes | no | yes | yes | no | no |
| no | no | yes | no | yes | no | yes | no |
| no | no | yes | no | yes | no | no | no |
| no | no | yes | no | no | yes | yes | no |
| no | no | yes | no | no | yes | no | no |
| no | no | yes | no | no | no | yes | no |
| no | no | yes | no | no | no | no | no |
| no | no | no | yes | yes | yes | yes | no |
| no | no | no | yes | yes | yes | no | no |
| no | no | no | yes | yes | no | yes | no |
| no | no | no | yes | yes | no | no | no |
| no | no | no | yes | no | yes | yes | no |
| no | no | no | yes | no | yes | no | no |
| no | no | no | yes | no | no | yes | no |
| no | no | no | yes | no | no | no | no |
| no | no | no | no | yes | yes | yes | no |
| no | no | no | no | yes | yes | no | no |
| no | no | no | no | yes | no | yes | no |
| no | no | no | no | yes | no | no | no |
| no | no | no | no | no | yes | yes | no |
| no | no | no | no | no | yes | no | no |
| no | no | no | no | no | no | yes | no |
| no | no | no | no | no | no | no | no |

- same message: Two stored turns are one message, as a forked conversation leaves them, only when they agree in all of this and lie in two conversations; two unknown tools are not the same tool.

| said order | stands before |
| --- | --- |
| later | yes |
| sameInstant | yes |
| earlier | no |
| otherUnknown | yes |
| unknown | no |
| bothUnknown | yes |

- stands before: Recall shows the turns it found newest first and those without a known time last; two that may each stand before the other keep their relevance order.

| recall declaration | question reads schema |
| --- | --- |
| noSurface | no |
| searched | yes |
| leftOut | no |

- question reads schema: Recall's question search reads the memories of a schema only when it is a search surface declared searched.

✓ **every memory has a day**: What happened in a week includes what was concluded in it: a memory that did not happen counts on the day it was stored, so no kind is outside every window.

`Proxiima.Query.clockTime Proxiima.Query.SearchTimeBasis.observed false = Proxiima.Query.ClockTime.storing`

✓ **the storing clock reads no occurrence**: A reader who takes up what was stored since it last read asks for that clock, and no backdated Fact escapes it.

`∀ (occurs : Bool), Proxiima.Query.clockTime Proxiima.Query.SearchTimeBasis.created occurs = Proxiima.Query.ClockTime.storing`

✓ **search recency breaks ties**: Both clocks break timestamp ties by exact admission, including batched imports.

`∀ (basis : Proxiima.Query.SearchTimeBasis), ∃ stamp, Proxiima.Query.searchRecencyKeys basis = [stamp, Proxiima.Query.DescendingPageKey.admissionId]`

✓ **conversation order breaks ties**: Turns said at one instant, as the parts of one long turn are, are read in the order they were admitted.

`Proxiima.Query.conversationPageKeys = [Proxiima.Query.AscendingPageKey.occurredAt, Proxiima.Query.AscendingPageKey.admissionId]`

✓ **a shown turn does not open its conversation**: A turn the caller may read, in a space they may not, does not open its conversation.

`∀ (start : Proxiima.Query.ConversationStart), Proxiima.Query.conversationAdmitted start false true = false`

✓ **a read from a turn needs the turn**: A read from a turn the caller may not read is refused, though its space is theirs to read.

`∀ (ownerReadable : Bool), Proxiima.Query.conversationAdmitted Proxiima.Query.ConversationStart.turn ownerReadable false = false`

✓ **a conversation selects only facts**: A conversation holds turns, which are Facts, so its filter cannot widen to another stream.

`∀ (s : Proxiima.Query.Stream), Proxiima.Query.acceptsExactFilter Proxiima.Query.ExactFilter.conversation s = true ↔ s = Proxiima.Query.Stream.fact`

✓ **goal memory pins select only goals**: An evidence or motivation lookup cannot widen to memories or a mixed stream.

`∀ (s : Proxiima.Query.Stream), Proxiima.Query.acceptsExactFilter Proxiima.Query.ExactFilter.goalMemoryPins s = true ↔ s = Proxiima.Query.Stream.goal`

✓ **id read stays on named streams**: An exact-id read never widens to a stream it names no id for, so a Goal id read reads no memory row.

`∀ (namesMemories namesGoals : Bool), (namesMemories || namesGoals) = true → Proxiima.Query.idReadAnswers namesMemories namesGoals Proxiima.Query.IdStream.memory = namesMemories ∧ Proxiima.Query.idReadAnswers namesMemories namesGoals Proxiima.Query.IdStream.goal = namesGoals`

✓ **question yields only to subject**: A question match that is no Goal yields exactly to work motivated by a supplied Perspective.

`∀ (explicitSubject : Bool), Proxiima.Query.recallGoalSource Proxiima.Query.RecallGoalSlot.question explicitSubject = true ↔ explicitSubject = true`

✓ **protected recall slot**: A supplied subject or a cue-touch Perspective never yields its slot to a Goal.

`∀ (explicitSubject : Bool), Proxiima.Query.recallGoalSource Proxiima.Query.RecallGoalSlot.occupied explicitSubject = false`

✓ **ranked turn never takes a note place**: A search with a query that does not name the turns never answers one among the memories.

`∀ (admitted continuation : Bool), Proxiima.Query.turnPlace true false admitted continuation ≠ Proxiima.Query.TurnPlace.memories`

✓ **first page never drops turns**: A first page answers every turn its filters admit somewhere.

`∀ (ranked named : Bool), Proxiima.Query.turnPlace ranked named true false ≠ Proxiima.Query.TurnPlace.absent`

✓ **listing keeps turns**: A listing keeps its turns on every page, so it stays the exhaustive read of a time window.

`∀ (named continuation : Bool), Proxiima.Query.turnPlace false named true continuation = Proxiima.Query.TurnPlace.memories`

✓ **one conversation keeps both**: Two turns of one conversation both stay, whatever their words and times.

`∀ (owner tool speaker text known instant : Bool), Proxiima.Query.sameMessage owner tool false speaker text known instant = false`

✓ **another time keeps both**: The same words at another time are another remark.

`∀ (owner tool other speaker text known : Bool), Proxiima.Query.sameMessage owner tool other speaker text known false = false`

✓ **unknown time keeps both**: Turns without a known time are never taken for one message.

`∀ (owner tool other speaker text instant : Bool), Proxiima.Query.sameMessage owner tool other speaker text false instant = false`

✓ **unknown tool keeps both**: Turns of an unknown tool, or of two tools, are never taken for one message.

`∀ (owner other speaker text known instant : Bool), Proxiima.Query.sameMessage owner false other speaker text known instant = false`

✓ **another owner keeps both**: Turns of two owners are never taken for one message.

`∀ (tool other speaker text known instant : Bool), Proxiima.Query.sameMessage false tool other speaker text known instant = false`

✓ **later word stands first**: Among the turns a recall shows, a later word never stands below an earlier one.

`Proxiima.Query.standsBefore Proxiima.Query.SaidOrder.later = true ∧ Proxiima.Query.standsBefore Proxiima.Query.SaidOrder.earlier = false`

## Repository

**Changed paths**: Evidence used to decide which validation lanes run.

- relevant
- unrelated
- unknown

**Validation grant**: The validation job's token permissions.

- contentsRead
- pullRequestsRead

**Documentation lane**: The docs jobs and when they run.

- markdownLinks
- mkdocs
- leanLedger

**Postgres fixture client**: What uses the test pooler when it is configured.

- serving
- migration
- admin

**Verified ref**: The references that move together to the tested commit after CI passes.

- verifiedFastForward
- nightlyLightweightTag

**Release action**: The numbered-release action after a candidate reaches verified.

- refuseUnverified
- skip
- tagAndPublish

**Version step**: The candidate's stable SemVer relationship to the canonical released tags fetched by CI.

- initial
- unchanged
- nextPatch
- nextMinor
- nextMajor
- invalid

**Upgrade notes**: A complete set contains at least one Upgrade footer, each nonempty and retaining all written continuation lines.

- missing
- empty
- truncated
- complete

**Squash break**: What makes a pull request's squash breaking for the release parser: a `!` PR title, which becomes the squash subject, or a `BREAKING CHANGE:` footer in a commit's bullet. A `!` inside a bullet does not.

- title
- bulletFooter
- absent

**Dependency input**: Dependency input selected for the repository's allow or refuse decision.

- vulnerability
- yank
- unmaintainedWorkspaceDependency
- disallowedLicense
- unknownLicense
- registryWildcard
- repeatedVersion
- workspacePath
- cratesIo
- undeclaredRegistry
- undeclaredGit

**Dependency disposition**: Cargo-deny rejects forbidden inputs subject to its reviewed exceptions and warns about repeated versions.

- allow
- warn
- deny

**Admin configuration**: What the test database harness does when its only admin URL setting is present or absent.

- connect
- skip
- refuse

**Clone disposition**: The guard's decision on an isolated tracked test clone.

- drop
- keep
- keepWithRedactedDiagnostic

**clone grace seconds** = 300: Minimum age in seconds for stale test clones considered by the sweeper.

**database attempts** = 25: Attempt budget for test database operations retried because of connected clients.

**database retry millis** = 200: Delay in milliseconds between retryable test database attempts.

**template hash digits** = 16: Hex digits in a test template's fingerprint suffix.

**template store** = 0: The store number initialized in a migrated host template.

**example fixture pool size** = 4: Serving connections in the example engine fixture.

**mcp default database url** = "postgres://postgres@localhost/proxiima\_dev": The local development database URL used by the canonical CLI without explicit configuration.

| changed paths | validate lane |
| --- | --- |
| relevant | yes |
| unrelated | no |
| unknown | yes |

- validate lane: Relevant and unknown diffs run the lane.

| detect changes | validation grants |
| --- | --- |
| yes | \[contentsRead, pullRequestsRead] |
| no | \[contentsRead] |

- validation grants: Only change detection needs pull-request reads and every validation token has read-only permissions.

| documentation lane | changed paths | validate docs |
| --- | --- | --- |
| markdownLinks | relevant | yes |
| markdownLinks | unrelated | yes |
| markdownLinks | unknown | yes |
| mkdocs | relevant | yes |
| mkdocs | unrelated | no |
| mkdocs | unknown | yes |
| leanLedger | relevant | yes |
| leanLedger | unrelated | yes |
| leanLedger | unknown | yes |

- validate docs: Every uncancelled validation checks Markdown links and audits the Lean ledger, while MkDocs builds on relevant changes or an unknown diff.

| postgres fixture client | uses test pooler |
| --- | --- |
| serving | yes |
| migration | no |
| admin | no |

- uses test pooler: Only serving clients are retargeted to the transaction pooler, preserving database and role.

| main | extends verified | has merge | verify range |
| --- | --- | --- | --- |
| yes | yes | yes | no |
| yes | yes | no | yes |
| yes | no | yes | no |
| yes | no | no | no |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | no |

- verify range: Verify accepts a candidate from main only after checking that it extends the previously verified history without merge commits.

| ci passed | advance verified |
| --- | --- |
| yes | \[verifiedFastForward, nightlyLightweightTag] |
| no | \[] |

- advance verified: Failed CI leaves both references in place.

| verified | tag exists | numbered release |
| --- | --- | --- |
| yes | yes | skip |
| yes | no | tagAndPublish |
| no | yes | refuseUnverified |
| no | no | refuseUnverified |

- numbered release: A new workspace version cuts one immutable matching tag and GitHub Release when Verify reaches that candidate.

| verified | tag matches workspace | recover release |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- recover release: A matching verified tag can publish its notes through the same workflow for backfill or recovery.

| version step | version accepted |
| --- | --- |
| initial | yes |
| unchanged | yes |
| nextPatch | yes |
| nextMinor | yes |
| nextMajor | yes |
| invalid | no |

- version accepted: Stable versions use canonical ASCII components and stay at the latest release or take one valid SemVer step.

**render upgrade**: Only breaking commits contribute Upgrade notes, and the candidate check requires their full text.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s1 : missing
  s0 --> s1 : empty
  s0 --> s1 : truncated
  s0 --> s0 : complete
  s1 --> s1 : missing
  s1 --> s1 : empty
  s1 --> s1 : truncated
  s1 --> s1 : complete
```

**squash accepted**: A rebase lands the range's own commits, so the check cannot know the merge method: a range with a breaking commit merges only under a breaking squash.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s0 : title
  s0 --> s0 : bulletFooter
  s0 --> s1 : absent
  s1 --> s0 : title
  s1 --> s0 : bulletFooter
  s1 --> s0 : absent
```

| dependency input | dependency policy |
| --- | --- |
| vulnerability | deny |
| yank | deny |
| unmaintainedWorkspaceDependency | deny |
| disallowedLicense | deny |
| unknownLicense | deny |
| registryWildcard | deny |
| repeatedVersion | warn |
| workspacePath | allow |
| cratesIo | allow |
| undeclaredRegistry | deny |
| undeclaredGit | deny |

- dependency policy: Cargo-deny's configured enforcement for dependency inputs.

| configured | skippable | ci | admin configuration |
| --- | --- | --- | --- |
| yes | yes | yes | connect |
| yes | yes | no | connect |
| yes | no | yes | connect |
| yes | no | no | connect |
| no | yes | yes | refuse |
| no | yes | no | skip |
| no | no | yes | refuse |
| no | no | no | refuse |

- admin configuration: A blank or absent admin URL is a visible skip only in a local test that opts into skipping.

| keep | panics | clone guard |
| --- | --- | --- |
| yes | yes | keep |
| yes | no | keep |
| no | yes | keepWithRedactedDiagnostic |
| no | no | drop |

- clone guard: Explicit retention preserves a clone, as does panic, which otherwise reports its redacted URL.

| stale | live client | stale clone collectible |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- stale clone collectible: Only stale clones without live clients are collectible.

| lease available | live client | collect template |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- collect template: Template collection takes an exclusive lease and retains a database that has gained a client.

✓ **breaking upgrade requires complete notes**: Keeping a nonempty first line cannot make a truncated Upgrade note eligible.

`∀ (notes : Proxiima.Repository.UpgradeNotes), Proxiima.Repository.renderUpgrade true notes = true ↔ notes = Proxiima.Repository.UpgradeNotes.complete`

✓ **breaking range requires breaking squash**: A squash cannot drop a break from the release note: a breaking range is refused exactly when its squash is not breaking.

`∀ (squash : Proxiima.Repository.SquashBreak), Proxiima.Repository.squashAccepted true squash = true ↔ squash ≠ Proxiima.Repository.SquashBreak.absent`

## Schema evolution

**Schedule input**: The inputs checked before ordering the executable steps.

- owningMigrationAnchors
- explicitDependencies
- crossSchemaProducers
- earlierAnchorsInOwningLane

**Conversion input**: The inputs of an owner-scoped conversion.

- ownedSourceAdmissionsIncludingForgotten
- earlierMappingsForOwner
- earlierForeignMappingsForReferencedTargets

**Mapping check**: The obligations of the declared source-to-target relation.

- everySourceMapped
- everyTargetDeclaredAndMapped
- sameOwner
- sameAdmissionKind
- compatibleRetainedState
- goalSeriesWholeInOrder: `Causa.admitsGoalPlacement`.
- goalEvidenceGoesWithItsMemory: `Causa.admitsEvidencePins`.

**Goal pin role**: Goal fields carrying exact version targets during cutover.

- assignment
- dependency
- evidence
- motivation
- closeFact
- writeAct

**Identity route**: How retained identities are routed after transformation.

- retainAdmissionAndSeries
- primaryForHistoricalReplay
- everySuccessorForCaptureErase

**Collaboration check**: The Goal collaboration obligations of successor admissions.

- sameAuthorityOnEveryMergeContributor
- sameAuthorityOnEachSplitSuccessor
- compatibleGeneration

**Source fence**: The source lock sequence used before transformation.

- admissionTables
- sortedSourceSchemaKeys
- ownerRouteLocks
- sourceGoalHeads
- ownerRelationLocks

**Erase fence**: The fences acquired by erase where it serializes with evolution, with a purge batch and with every holder of the Owner's fence.

- evolutionTables
- routeRevisionLock
- ownerFence
- membershipLocks

**Cutover stage**: The cutover order from anchored SQL through the remaining lane SQL.

- runSqlThroughAnchor
- transformOwnerInputs
- checkpointStepConstraints
- retireSourcesAndFinishClosure
- runTrailingSql

**Closure stage**: Final actions of the cutover transaction after all conversions.

- rejectUnresolvedIncomingPins
- validateTargetsAndGraph
- enforceDeferredDataConstraints
- removePermits

**Rebuild part**: Which state a payload rewrite rebuilds or replaces.

- projections
- sketches
- embeddingJobsForMappedSpaces
- discardObsoleteVectorsAndClaims

**Retired drain step**: Steps in the boot-time inverse for a retired Fact.

- inventoryRawAdmissionsByAscendingOwnerPages
- commitEachOwnerPage
- resumeFromRemainingAdmissions

**Retired fact table**: What a retirement declares about the Fact's stamped table. A table that an active schema or another retirement declares is outside this rule. That declaration decides what happens to its rows.

- named
- neverHadOne
- leftOut

**Retired fact start**: What a host start does with a retired Fact.

- drain
- refuse

**schedule inputs** = \[owningMigrationAnchors, explicitDependencies, crossSchemaProducers, earlierAnchorsInOwningLane]: The inputs that order one composed host's evolution steps.

**conversion inputs** = \[ownedSourceAdmissionsIncludingForgotten, earlierMappingsForOwner, earlierForeignMappingsForReferencedTargets]: The transform receives one owner's historical admissions and only the earlier mappings it may inspect.

**mapping checks** = \[everySourceMapped, everyTargetDeclaredAndMapped, sameOwner, sameAdmissionKind, compatibleRetainedState, goalSeriesWholeInOrder, goalEvidenceGoesWithItsMemory]: Every source and target participates in an owner-preserving relation, including splits and merges. A Goal's target series holds each of its source series whole and in order (`Causa.admitsGoalPlacement`), and a Goal version's evidence pin goes only with its memory (`Causa.admitsEvidencePins`), so a read of a version shows the evidence it showed before the cutover, along the memories' new ids.

**goal pin roles** = \[assignment, dependency, evidence, motivation, closeFact, writeAct]: The exact Goal pins checked at cutover.

**identity routes** = \[retainAdmissionAndSeries, primaryForHistoricalReplay, everySuccessorForCaptureErase]: A target can retain its admission and series identity, replay follows the primary target, and capture erase follows every successor.

**collaboration checks** = \[sameAuthorityOnEveryMergeContributor, sameAuthorityOnEachSplitSuccessor, compatibleGeneration]: A cutover carries exact collaboration authority with its generation.

**source fence order** = \[admissionTables, sortedSourceSchemaKeys, ownerRouteLocks, sourceGoalHeads, ownerRelationLocks]: Evolution locks the admission tables, then the ordered source schema keys, then tries each source Owner's route revision lock shared in ascending order without waiting, then the head lifecycle lock of each series with a version in a source schema, then each such Goal Owner's relation lock exclusive, each in ascending order without waiting, before it reads an Owner's rows. A purge holding a route lock can wait on a transfer that waits on the admission tables, and a Goal writer holding a head's lock or a relation lock waits on them too. A held readiness read holds its head's lock, and a declaration of a prerequisite or a follow-up holds its Owner's relation lock from before it reads the heads it admits against, each until its transaction ends, so the evolution can neither move a held head nor retire a series a declaration in flight names. A lock not taken rolls the whole migration transaction back to retry.

**route lock retry attempts** = 5: The maximum attempts of a migration transaction whose schema evolution found a source Owner's route revision lock, a source Goal head's lifecycle lock or a source Goal Owner's relation lock held.

**route lock retry delay millis** = 100: The per-attempt multiplier of the route revision lock retry delay, in milliseconds.

**erase fence order** = \[evolutionTables, routeRevisionLock, ownerFence, membershipLocks]: Erase waits on the evolution tables, then takes the Owner's route revision lock shared, before its owner fence. Its membership tree and owner-kind locks come after the owner fence, as a holder of the Owner's shared fence takes them when it reads the Owner's authority, so neither waits for the other while holding what the other needs. The erase reads its admission once, under the membership tree lock of the Owner's id, and holds that lock to its commit. A first registration of the id as a person takes the same lock after the owner fence, so a person registered while a source-scope erase runs under the shared owner fence commits after the erase. A unit that read its subject's authority, which takes the owner-kind lock, and then registers the subject takes the tree lock after it, the reverse of a membership write; PostgreSQL aborts one of the two as a deadlock: an aborted transaction reruns whole (`Proxiima.Admission.retryTransaction`), and an aborted unit answers `capacity_exhausted`, which a caller that retries runs in a fresh unit (`Proxiima.HostState.unitRetriedWhole`).

**cutover order** = \[runSqlThroughAnchor, transformOwnerInputs, checkpointStepConstraints, retireSourcesAndFinishClosure, runTrailingSql]: Trailing SQL follows closure and source retirement.

**closure checks** = \[rejectUnresolvedIncomingPins, validateTargetsAndGraph, enforceDeferredDataConstraints, removePermits]: Final validation holds the conversion permits through deferred constraint checks.

**rebuild parts** = \[projections, sketches, embeddingJobsForMappedSpaces, discardObsoleteVectorsAndClaims]: Generated payload state is rebuilt and embedding spaces follow the mapping without carrying old vectors or claims. A memory keeps the search projection of its current schema and no other: the source schema's row goes also where the target has no projection or no table. Host vector publication and this rebuild serialize on the admission tables. A publication that follows the rebuild must still match the live schema before it commits its head.

**retired drain** = \[inventoryRawAdmissionsByAscendingOwnerPages, commitEachOwnerPage, resumeFromRemainingAdmissions]: Retired Fact drain uses raw admissions and resumes at committed page boundaries.

| retired fact table | retired fact start |
| --- | --- |
| named | drain |
| neverHadOne | drain |
| leftOut | refuse |

- retired fact start: A Fact that never had a table is retired by its schema alone. A declaration that leaves out a stamped table that no active schema or other retirement declares does not start, so no row of it stays behind.

✓ **retired fact drains iff complete**: A start drains exactly the declarations that leave no stamped table out.

`∀ (table : Proxiima.SchemaEvolution.RetiredFactTable), Proxiima.SchemaEvolution.retiredFactStart table = Proxiima.SchemaEvolution.RetiredFactStart.drain ↔ table ≠ Proxiima.SchemaEvolution.RetiredFactTable.leftOut`

## Search

### Why a listing has its own page size

A queryless recency listing pages by keyset and ranks nothing, so its page is
bounded by the response it builds, not by a candidate horizon. A client that
lists a whole window takes a few pages, not one per `pageSizeMax` rows.

### A turn answers for the day it was said

A search with a query is the question of what was said, so a turn whose time
nobody sent stands apart from the days it can be asked for. This holds for the
day a memory is about (`Proxiima.Query.SearchTimeBasis.observed`); by the day of
storing every turn has one.

### Why `spacesMax` bounds a list and not a reader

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

**Requested order**: Which order the caller requested, if any.

- omitted
- relevance
- recency

**Search order**: The order of an admitted search, or refusal of a ranking without a query.

- relevance
- recency
- refused

**Candidate bound**: What a candidate source can conclude about the search window.

- complete
- bounded
- unknown

**Rank comparison**: Comparison outcomes for a pair of ranked hits.

- lt
- eq
- gt

**Search mode**: The requested ranking mode and the effective mode on an owner lane.

- lexical
- semantic
- hybrid

**Lane route**: Search proceeds on a ready lane, or degrades or refuses an unavailable semantic leg.

- lexical
- semantic
- hybrid
- degradedLexical
- refuse

**Unrouted space**: What a semantic search does with a covered space that has no usable embedding route.

- leaveOut
- refuse

**Candidate stage**: The order of choosing candidates and presenting their snippet on a result page.

- restrictToAdmissible
- boundRankedWindow
- admitVisibleMemory
- selectPage
- hydrateSnippet

**Vector schema**: A vector's schema relative to the participating projections. An older host index may lack a schema label.

- participating
- excluded
- unknown

**Projection requirement**: The fields determining whether a ranked projection participates in the shared search.

- rendererBands
- comparableScale
- matchesRequestedKind
- matchesRequestedSchema
- supportsRequestedTags

**Render property**: The properties a shared lexical statement renders once for its spiice.

- language
- bands
- rankWeights

**Core band**: Rank windows known to the shared projection renderer.

- exact
- rescue
- substring

**Language policy**: Lexical configuration policy for a projected row.

- perRow
- pinned
- pinnedUnion

**Language stamp**: Which configuration a lexical projection stamps.

- rowConfig
- pinnedConfig
- firstPinnedConfig

**Relevance lanes**: The evidence that tells relevance paging how to merge the selected lanes.

- single
- equalScale
- unequalScale

**Relevance order**: The ordering space that also defines the continuation.

- score
- perLaneRank

**Statement key**: What owner lanes agree on to share one search statement and its query embedding.

- effectiveMode
- embeddingSpace
- queryWording: The instruction the query is rendered in before it is embedded.
- queryVector: The returned query vector itself, so one owner's vector is never substituted for another's.

**Relevance key**: Ordered keys carried by a relevance continuation.

- scoreBits
- admissionId
- consumedDepth

**Vector key field**: The fields used to advance the index's entry scan.

- entityId
- model
- dimension

**Vector operation**: A request that reaches the vector HTTP boundary.

- put
- delete
- owner
- head
- nearest
- entries

**Vector http result**: The branch that prices an index HTTP result.

- refused
- unavailable
- unknownStore

**Compared**: How an incoming generation or revision compares with the value the index holds for its key.

- older
- same
- newer

**Unsent indices**: The `unsent_indices` a refused `/put` body carries, measured against its request's entries.

- absent
- inRange
- outOfRange

**Unsent reading**: Which entries of a refused `/put` request the client treats as never dispatched.

- every
- listed
- uncertain: None: every entry keeps its fenced delete cleanup.

**Tag filter stage**: Search tag processing stages.

- capRawList
- trim
- foldAscii
- discardBlank
- sort
- deduplicate

**Hybrid stage**: The steps that turn admitted hybrid hits into a page.

- floorEachLeg
- rankEachLeg
- sumWeightedReciprocals
- pageFusedResults

**Candidate horizon**: Ranked search can retain a fixed horizon, widen with cursor depth or push the keyset into the candidate scan.

- fixed
- depthPlusPage
- recencyKeyset

**Iterative scan**: The lexical forms of pgvector's iterative index scan.

- off
- strictOrder
- relaxedOrder

**Hnsw setting**: The GUCs that a semantic search over the store's own pgvector index sets locally for its transaction.

- searchBreadth
- iterativeScan
- scanTupleCap

**Language declaration**: Shape of a lexical declaration at freeze.

- pinned
- emptyUnion
- nonemptyUnion
- emittedColumn
- otherColumn

**Lexical request**: The request classes at lexical configuration resolution.

- omitted
- reliableDetection
- unreliableDetection
- recognizedLanguage
- plausibleConfig
- malformed

**Lexical resolution**: What the lexical resolver hands to admission.

- deployment
- detectedConfig
- languageConfig
- explicitConfig
- refusal

**text max chars** = 8000: The shared ceiling in characters for tool text and hydrated search bodies.

**answer bytes max** = 32768: Maximum bytes of a serialized search answer.

**default page size** = 8: The default requested search page size.

**page size max** = 50: The maximum number of hits in a Memory search page.

**listing page size max** = 1000: The maximum number of memories in one page of a queryless recency listing.

**conversation hits max** = 8: The most conversation turns a search answers apart from the memories.

**recall turns max** = 12: The most conversation turns matching its question that a recall answers apart from its sketches. Its turns are cut short, so it can show more of them than a search.

**recall wordings** = 2: How many wordings of its question a recall takes: the query, and once the same in other words. People note a thing in the words of that day, and who asks later seldom uses them. Each wording is asked as the query alone would be. What they find stands in turn, the query's best first, each memory once, and shares the places one wording has. A second ranking orders it anew where the host serves one (`rerankedRead`).

**later turns max** = 2: The most turns a recall adds to those that were said later on the matter of the best one it found. A talk that changes a matter is often near the talk that opened it, not near the question.

**later memories max** = 2: The most places of a recall's sketches that go to memories newer than one of the first matches and near to it: the last ones, and never more than half. A note that changes a matter is often near the note it changes, not near the question.

**later memories of** = 2: How many of the first matches of a recall it looks for newer memories of, of those that keep their place: the best match is not always the note on the matter. The ones nearest to the question and their match, read as one text, take the places.

**same names max** = 2: The most places of a recall's sketches that go to memories holding a name that the best one holds and the question does not, the rarer the name the more it counts, the first `rescueWordsMax` distinct ones of them: the last places, and with those for newer memories never more than half. A name is a word with a capital letter or a digit from 0 to 9, `or` aside; one with a sign inside, as `atlas-42`, is found by a part of it too, and a piece of a longer word is none. What the best one names, another memory often says more about.

**related read** = 10: What a recall reads for the memories that belong to its first matches: for the newer ones of each of the first `laterMemoriesOf`, and for those with the best one's names, best first. What keeps its place is passed over, and so is what must be newer and is not.

**later turns read** = 24: Turns read for the later ones a recall shows, nearest first. More than for memories, since a talk continued in another place leaves copies of its turns: they are merged, and each takes a place of the read.

**named turns max** = 2: The most turns a recall adds because a turn it shows names them in `said_later_near_this`, nearest first and one of each talk it does not show. It has read them behind those it shows.

**said later percent** = 75: How near a later turn must be for a turn of a recall to name it in `said_later_near_this`: closer than this many percent of the median distance of the turns shown, taken over the pairs of one embedding model and of two conversations that were said at two known times. A share of the recall's own distances and no distance: how far apart texts lie differs from model to model.

**reranked read** = 48: What a wording of a recall's question reads of its turns, its memories and its Goals, at least, where the host serves a second ranking: a model that reads the question and a text together, and so ranks them better than the search, which reads each apart. It ranks what both wordings found by the query, one list at a time: the first `recallWordings` times this many of each, the rest stays behind them, so that a request has a bound.

**rerank weight** = 3: How many times the second ranking counts against the order of the search, where both are fused by reciprocal ranks (`rankOffset`). The search still counts: alone, the second ranking loses a few texts the search had among its first.

**rerank timeout ms** = 2000: The longest a recall waits for the second ranking, in milliseconds. After it, and where the ranking fails, the order of the search stands.

**copies read per hit** = 4: Turns read for each one shown, so that copies are merged before the list is cut.

**next turn line max chars** = 160: Maximum characters of each line a found turn carries of what was said around it.

**spaces max** = 16: The maximum number of search space selectors before deduplication.

**lane concurrency** = 8: The most per-space route lookups, query embeddings and vector statements one search runs at once. A recall runs the statements of both its wordings within it, and looks up and embeds each wording as a search of its own, so that neither waits for the other.

**relevance depth max** = 5000: The maximum consumed depth of a relevance cursor.

**continuation plan ttl seconds** = 300: Seconds a store keeps a search continuation plan after it was stored or last continued.

**continuation plan max entries** = 1024: Maximum search continuation plans a store keeps.

**continuation plan max bytes** = 16777216: Maximum bytes of search continuation plans a store keeps.

**unit score floor** = 0: The lower endpoint of the search score interval.

**unit score ceiling** = 1: The upper endpoint of the search score interval.

**rank offset** = 20: The denominator offset for hybrid and federated reciprocal ranks.

**hybrid semantic weight tenths** = 5: The default semantic weight on a ten-point scale.

**hybrid window** = 200: The fixed candidate horizon per hybrid leg.

**core projection cap** = 1000: The core projection candidate limit per statement.

**request overfetch factor** = 20: The non-hybrid budget multiplier before the projection cap.

**semantic scan cap** = 1000: The per-query cap for scanning semantic candidates.

**snippet bytes** = 480: The snippet budget in bytes.

**vector request seconds** = 10: The deadline in seconds on a vector index request.

**vector body bytes** = 33554432: The byte limit on a vector index request body.

**vector token min chars** = 32: The minimum character count for a vector index token.

**lexical auto** = "auto": The explicit automatic lexical configuration request.

**lexical deployment default** = "@deployment": The explicit deployment lexical configuration sentinel.

**weight classes** = \["D", "C", "B", "A"]: PostgreSQL text search weight classes in increasing weight order.

**postgres weight tenths** = \[1, 2, 4, 10]: Default PostgreSQL weights by increasing class on a ten-point scale.

**uniform weight** = 1: The declared relative weight of a uniformly weighted field.

**normalization none** = 0: The flag combination omitting normalization.

**normalization scale** = 32: The PostgreSQL rank scaling flag.

**normalization log length** = 1: The PostgreSQL logarithmic document length flag.

**band decimal places** = 2: The decimal precision of rendered band endpoints.

**exact floor percent** = 50: The exact match band floor as a percentage.

**exact ceiling percent** = 100: The exact match band ceiling as a percentage.

**rescue floor percent** = 25: The rescue band floor as a percentage.

**rescue ceiling percent** = 45: The rescue band ceiling as a percentage.

**rescue words max** = 32: How many of a query's words weigh a rescue match in relevance order. The rarer a word is among the rescue matches, the more it counts; a word after these selects a memory and adds nothing to its score.

**substring percent** = 25: The flat substring score as a percentage.

**hnsw ef search min** = 1: The minimum admitted HNSW search breadth.

**hnsw ef search max** = 1000: The maximum admitted HNSW search breadth.

**hnsw scan tuples min** = 1: The minimum admitted HNSW iterative scan tuple cap.

**candidate stages** = \[restrictToAdmissible, boundRankedWindow, admitVisibleMemory, selectPage, hydrateSnippet]: Restrict lexical and vector candidates before spending the ranked window. The store still admits visible Memories, or Goals where a search asks for them, before paging.

**projection requirements** = \[comparableScale, rendererBands, matchesRequestedKind, matchesRequestedSchema, supportsRequestedTags]: An unscoped search still requires the renderer's comparable bands and narrows only by supplied filters.

**uniform properties** = \[language, bands, rankWeights]: All projected schemas sharing the renderer agree on language, score windows and rank weights.

**required bands** = \[exact, rescue, substring]: The shared renderer resolves exact, rescue and substring windows by name.

**statement keys** = \[effectiveMode, embeddingSpace, queryWording, queryVector]: Owners share one statement when their lanes agree on the effective mode, the space, the query wording and the returned query vector; each statement is one lane of `relevanceOrder`.

**relevance cursor keys** = \[scoreBits, admissionId, consumedDepth]: Preserve the last emitted score exactly with its admission ID and consumed depth.

**vector entry keys** = \[entityId, model, dimension]: Page vector entries strictly after entity ID, model and dimension.

**vector operations** = \[put, delete, owner, head, nearest, entries]: The typed POST operations exposed by the vector index router.

**default mode** = hybrid: Default ranking mode when the search request omits it.

**tag filter stages** = \[capRawList, trim, foldAscii, discardBlank, sort, deduplicate]: Bound raw filters before normalizing them to distinct nonblank exact tags.

**hybrid stages** = \[floorEachLeg, rankEachLeg, sumWeightedReciprocals, pageFusedResults]: Apply each leg's raw floor before reciprocal ranking and then page the weighted sum.

**hnsw default breadth** = 100: Default HNSW search breadth.

**hnsw default tuple cap** = 20000: Default tuple limit for iterative HNSW scans.

**http candidate bound** = unknown: The HTTP response carries hits without the source's completeness claim.

**authorized candidate max** = 2000: Unique candidate IDs a spiice passes to the Query authority path in one request.

| entity kind | search kind |
| --- | --- |
| Fact | Fact |
| Abstraction | Abstraction |
| Perspective | Perspective |
| Goal | — |

- search kind: The kind a search of memories may ask for is a Memory layer. A Goal is none of them: a recall asks the same search for Goals by itself, so they never stand among the memories of a page.

| has query | requested order | effective order |
| --- | --- | --- |
| yes | omitted | relevance |
| yes | relevance | relevance |
| yes | recency | recency |
| no | omitted | recency |
| no | relevance | refused |
| no | recency | recency |

- effective order: Default to relevance with a query and recency without one. A listing cannot rank by relevance.

| ranked | windowed | time sent | window holds turn |
| --- | --- | --- | --- |
| yes | yes | yes | yes |
| yes | yes | no | no |
| yes | no | yes | yes |
| yes | no | no | yes |
| no | yes | yes | yes |
| no | yes | no | yes |
| no | no | yes | yes |
| no | no | no | yes |

- window holds turn: Whether a window of observed time can hold a turn. A turn sent without a time was said on no known day, so a search with a query and a window leaves it out rather than count the day it was stored.

| ranked | time sent | stands after dated turns |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- stands after dated turns: Whether a turn stands after every dated one when turns are listed newest first by observed time. A search with a query puts a turn sent without a time there, as a recall does (`Proxiima.Query.standsBefore`); a listing puts it on the day it was stored.

| ranked | owner readable | shows next turn |
| --- | --- | --- |
| yes | yes | yes |
| yes | no | no |
| no | yes | no |
| no | no | no |

- shows next turn: Whether a turn a search or a recall found carries the first line of the turn after it in its conversation, in the order `Proxiima.Query.conversationPageKeys`: the next one the caller reads there, so a turn that is gone is passed over. Where the agent said it, the person's next turn after it is their reply, and its first line comes with it. An agent's turn also carries the first line of the person's last turn before it, which it replies to. A turn from another store carries the turn after it alone.

| candidate bound | candidate bound | combine bounds |
| --- | --- | --- |
| complete | complete | complete |
| complete | bounded | bounded |
| complete | unknown | unknown |
| bounded | complete | bounded |
| bounded | bounded | bounded |
| bounded | unknown | bounded |
| unknown | complete | unknown |
| unknown | bounded | bounded |
| unknown | unknown | unknown |

- combine bounds: Any known cap dominates, and exhaustion needs confirmation from every leg.

| rank comparison | rank comparison | rank comparison | store hit order |
| --- | --- | --- | --- |
| lt | lt | lt | lt |
| lt | lt | eq | lt |
| lt | lt | gt | lt |
| lt | eq | lt | lt |
| lt | eq | eq | lt |
| lt | eq | gt | lt |
| lt | gt | lt | lt |
| lt | gt | eq | lt |
| lt | gt | gt | lt |
| eq | lt | lt | lt |
| eq | lt | eq | lt |
| eq | lt | gt | lt |
| eq | eq | lt | lt |
| eq | eq | eq | eq |
| eq | eq | gt | gt |
| eq | gt | lt | gt |
| eq | gt | eq | gt |
| eq | gt | gt | gt |
| gt | lt | lt | gt |
| gt | lt | eq | gt |
| gt | lt | gt | gt |
| gt | eq | lt | gt |
| gt | eq | eq | gt |
| gt | eq | gt | gt |
| gt | gt | lt | gt |
| gt | gt | eq | gt |
| gt | gt | gt | gt |

- store hit order: Compare federated scores first, then list position, then source rank.

| source survives | target survives | duplicate | neighbor edge eligible |
| --- | --- | --- | --- |
| yes | yes | yes | no |
| yes | yes | no | yes |
| yes | no | yes | no |
| yes | no | no | yes |
| no | yes | yes | no |
| no | yes | no | yes |
| no | no | yes | no |
| no | no | no | no |

- neighbor edge eligible: Keep a distinct edge when at least one endpoint survives the merged page.

| search mode | semantic ready | lane route |
| --- | --- | --- |
| lexical | yes | lexical |
| lexical | no | lexical |
| semantic | yes | semantic |
| semantic | no | refuse |
| hybrid | yes | hybrid |
| hybrid | no | degradedLexical |

- lane route: Hybrid falls back to lexical, while explicitly semantic search requires a ready vector leg.

| every readable space | another space searched | unrouted semantic space |
| --- | --- | --- |
| yes | yes | leaveOut |
| yes | no | refuse |
| no | yes | refuse |
| no | no | refuse |

- unrouted semantic space: A search over every readable space leaves out, and names, a space it cannot search by vector while another space is searched; a named space is refused, and so is a search whose every covered space would be left out; a refusal names every space it could not search, and so does the refusal of a search that left spaces out and then met its provider's failure on the query.

| search mode | supplied | keep semantic weight |
| --- | --- | --- |
| lexical | yes | no |
| lexical | no | no |
| semantic | yes | no |
| semantic | no | no |
| hybrid | yes | yes |
| hybrid | no | no |

- keep semantic weight: A supplied fusion weight follows only an effective hybrid search.

**vector schema eligible**: Before limiting the nearest, discard known schema or kind mismatches. A search ranks memories, of any layer or of one, or Goals: an entry of the other is a kind mismatch, and every entry says which of the two it is. Missing labels leave the decision to store admission.

```mermaid
stateDiagram-v2
  state "yes" as s0
  state "no" as s1
  s0 --> s0 : participating
  s0 --> s1 : excluded
  s0 --> s0 : unknown
  s1 --> s1 : participating
  s1 --> s1 : excluded
  s1 --> s1 : unknown
```

| turn place | turn vector |
| --- | --- |
| memories | participating |
| conversations | excluded |
| absent | excluded |

- turn vector: How the statement for the memories sees the turns' schema.

| language policy | language stamp |
| --- | --- |
| perRow | rowConfig |
| pinned | pinnedConfig |
| pinnedUnion | firstPinnedConfig |

- language stamp: Use the row's language, the pinned configuration, or the first member of a pinned union.

| declared | ranked hit | uses substring |
| --- | --- | --- |
| yes | yes | no |
| yes | no | yes |
| no | yes | no |
| no | no | no |

- uses substring: A substring leg is used only when the schema opted in and returned no ranked hits.

| relevance lanes | relevance order |
| --- | --- |
| single | score |
| equalScale | score |
| unequalScale | perLaneRank |

- relevance order: Compare scores on one scale and interleave ranks across unequal scales.

| vector http result | vector error status |
| --- | --- |
| refused | 400 |
| unavailable | 503 |
| unknownStore | 404 |

- vector error status: Dispatch distinguishes input or index refusal, backend unavailability and unknown stores.

| compared | put lands |
| --- | --- |
| older | no |
| same | no |
| newer | yes |

- put lands: A put lands only with a generation newer than the key's floor: its stored generation and its delete fence.

| stored vs fence | delete removes |
| --- | --- |
| older | yes |
| same | yes |
| newer | no |

- delete removes: A fenced delete removes a stored entry whose generation is not newer than the fence.

| target | revision | metadata lands |
| --- | --- | --- |
| older | older | no |
| older | same | no |
| older | newer | no |
| same | older | no |
| same | same | no |
| same | newer | yes |
| newer | older | no |
| newer | same | no |
| newer | newer | no |

- metadata lands: An owner or head update lands only on the exact stored generation, with a revision newer than that field's own stored revision.

| all unsent | unsent indices | put unsent reading |
| --- | --- | --- |
| yes | absent | every |
| yes | inRange | uncertain |
| yes | outOfRange | uncertain |
| no | absent | uncertain |
| no | inRange | listed |
| no | outOfRange | uncertain |

- put unsent reading: `all_unsent` alone marks every entry and in-range indices alone mark theirs; both together or an index out of range leave the request uncertain.

| search mode | no rows | has positive semantic score | warns on lexical degradation |
| --- | --- | --- | --- |
| lexical | yes | yes | no |
| lexical | yes | no | no |
| lexical | no | yes | no |
| lexical | no | no | no |
| semantic | yes | yes | no |
| semantic | yes | no | no |
| semantic | no | yes | no |
| semantic | no | no | no |
| hybrid | yes | yes | no |
| hybrid | yes | no | no |
| hybrid | no | yes | no |
| hybrid | no | no | yes |

- warns on lexical degradation: Warn a spiice caller when a nonempty hybrid page has no positive semantic score.

| search mode | recency | candidate horizon |
| --- | --- | --- |
| lexical | yes | recencyKeyset |
| lexical | no | depthPlusPage |
| semantic | yes | fixed |
| semantic | no | depthPlusPage |
| hybrid | yes | fixed |
| hybrid | no | fixed |

- candidate horizon: The effective mode determines which candidates can be sought before ranking.

| iterative scan | hnsw settings |
| --- | --- |
| off | \[searchBreadth, iterativeScan] |
| strictOrder | \[searchBreadth, iterativeScan, scanTupleCap] |
| relaxedOrder | \[searchBreadth, iterativeScan, scanTupleCap] |

- hnsw settings: Enabled iterative scans set the tuple cap in addition to the scan mode and breadth.

| empty | reached cap | chunk candidate bound |
| --- | --- | --- |
| yes | yes | complete |
| yes | no | complete |
| no | yes | bounded |
| no | no | unknown |

- chunk candidate bound: Index bounds distinguish a capped chunk scan from a proof of Memory exhaustion.

| floor in range | ceiling in range | ordered | admit comparable band |
| --- | --- | --- | --- |
| yes | yes | yes | yes |
| yes | yes | no | no |
| yes | no | yes | no |
| yes | no | no | no |
| no | yes | yes | no |
| no | yes | no | no |
| no | no | yes | no |
| no | no | no | no |

- admit comparable band: Accept a comparable band with ordered endpoints both inside the score interval.

| language declaration | admit language policy |
| --- | --- |
| pinned | yes |
| emptyUnion | no |
| nonemptyUnion | yes |
| emittedColumn | yes |
| otherColumn | no |

- admit language policy: A pinned union needs a first member and a per-row policy needs the emitted column.

| lexical request | lexical resolution |
| --- | --- |
| omitted | deployment |
| reliableDetection | detectedConfig |
| unreliableDetection | deployment |
| recognizedLanguage | languageConfig |
| plausibleConfig | explicitConfig |
| malformed | refusal |

- lexical resolution: Resolve detection and language codes, defer a plausible explicit name to the catalog and refuse malformed input.

| is default | referenced | retire configuration |
| --- | --- | --- |
| yes | yes | no |
| yes | no | no |
| no | yes | no |
| no | no | yes |

- retire configuration: The retirement routine may remove a non-default configuration without references.

✓ **goal is not a search kind**: A Goal is not a search kind.

`Proxiima.Search.searchKind Proxiima.Memory.EntityKind.Goal = none`

✓ **search kind eq memory kind**: Search kinds are the Memory layers.

`∀ (kind : Proxiima.Memory.EntityKind), Proxiima.Search.searchKind kind = Proxiima.Memory.memoryKind kind`

✓ **unescaped ascii fits**: A maximal unescaped ASCII body leaves room for metadata in a single answer. Escaped text and multibyte characters require measuring the serialized result.

`Proxiima.Memory.bodyMax < Proxiima.Search.answerBytesMax`

✓ **no window holds every turn**: Without a window a search finds a turn whether or not its time was sent.

`∀ (ranked timeSent : Bool), Proxiima.Search.windowHoldsTurn ranked false timeSent = true`

✓ **an undated turn ranks below every dated one**: An import that sent no times never pushes a dated turn out of the newest of a search.

`Proxiima.Search.standsAfterDatedTurns true false = true ∧ Proxiima.Search.standsAfterDatedTurns true true = false`

✓ **a next turn needs what reading on needs**: The line is a read on from the turn, so it needs what that read needs: a turn a Goal shows from a space the caller may not read carries none.

`∀ (ranked ownerReadable : Bool), Proxiima.Search.showsNextTurn ranked ownerReadable = true → Proxiima.Query.conversationAdmitted Proxiima.Query.ConversationStart.turn ownerReadable true = true`

✓ **excluded schema never ranked**: Excluded schemas never spend a vector slot, even when the kind matches.

`∀ (kindEligible : Bool), Proxiima.Search.vectorSchemaEligible kindEligible Proxiima.Search.VectorSchema.excluded = false`

✓ **ranked turn spends no candidate**: Turns that stand apart spend no candidate place of the memories, so the number of stored turns cannot move a note.

`∀ (kindEligible admitted continuation : Bool), Proxiima.Search.vectorSchemaEligible kindEligible (Proxiima.Search.turnVector (Proxiima.Query.turnPlace true false admitted continuation)) = false`

✓ **excluded kind never ranked**: An unlabelled vector cannot bypass a known kind mismatch.

`∀ (schema : Proxiima.Search.VectorSchema), Proxiima.Search.vectorSchemaEligible false schema = false`

✓ **metadata needs the exact generation**: An owner or head update aimed at another generation never lands, whatever its revision.

`∀ (revision : Proxiima.Search.Compared), Proxiima.Search.metadataLands Proxiima.Search.Compared.older revision = false ∧ Proxiima.Search.metadataLands Proxiima.Search.Compared.newer revision = false`

✓ **recency horizon**: Only lexical search can seek by time before choosing candidates.

`∀ (mode : Proxiima.Search.SearchMode), Proxiima.Search.candidateHorizon mode true = Proxiima.Search.CandidateHorizon.fixed ↔ mode ≠ Proxiima.Search.SearchMode.lexical`

## Tool surface

**Dispatch**: The vocabulary a registered tool uses to select an effect and scope key.

- flat
- taggedAction
- argv

**Effect source**: Whether an effect belongs to the tool itself or to its selected action.

- tool
- selectedAction

**Flat argument step**: Operations on flat arguments and their successful result.

- coerceSpaceAliases
- applyUnknownFieldPolicy
- deserialize
- reportDroppedKeys

**Tagged check**: The contract check on a registered tagged action.

- actionDiscriminator
- uniqueExactActionSet
- matchingAllowedFields
- matchingRequiredFields

**Title check**: Checks on the presentation title of a tool or action.

- nonempty
- trimmed
- noControlCharacters
- withinCharacterLimit

**Key form**: The three canonical key forms that enter a tool scope.

- tool
- actionLeaf
- resource

**Key part check**: Distinct checks on a canonical key part.

- nonempty
- noSeparator
- providerSafe

**Title key**: Tool title lookup outcomes by key relation.

- ownTool
- declaredAction
- unknownAction
- foreignTool
- resource

**Call check**: Checks a request passes before entering the registered terminal.

- rejectNul
- deriveKey
- recordKey
- admitCapabilities
- admitSelectedOwner

**Listing check**: Independent checks for including a key in the caller's listed surface.

- callerScope
- servedSurface
- ownerAccess
- requestBehaviors

**Access requirement**: Whether a call reads or may write and whether its write is Goal work.

- read
- goalWork
- memoryWrite

**Owner need**: The owner work a tool declares.

- memory
- goalWork

**Replay**: Replay behavior of an action that may write.

- idempotent
- nonIdempotent

**Effect**: Kinds of tool effect with replay behavior for writes. A disclosure widens who can read or join a space or Goal.

- readOnly
- additive
- disclose
- destructive

**Effect hints**: The MCP read, destructive and idempotent hints carried for an effect.

- read only
- destructive
- idempotent

**Reply**: The typed reply forms an entered tool can produce.

- structured
- structuredWithContent
- content
- failure
- structuredFailure

**Call failure**: Why an MCP tool call ends without the tool's own reply: no tool was resolved, or a resolved tool's call was refused or failed for this reason.

- unresolved
- notAuthorized
- invalidInput
- notFound
- layeringViolation
- idempotencyConflict
- headMoved
- spacesUnsearched
- invalidRequest
- capacityExhausted
- storeUnavailable
- internal

**Call failure answer**: How MCP carries a failed tool call: a result marked as an error, whose text the model reads, or a JSON-RPC error, which the client handles.

- toolError
- protocolError

**Resource scheme**: Whether a resource URI scheme is reserved by the substrate, host-defined, or invalid.

- reserved
- hostDefined
- invalid

**Instruction source**: Text sources composing MCP instructions, in rendering order.

- visibleSurface
- boundedHostContribution

**List change listener**: The listener types for tool-list changes.

- initializedSession
- selectedSubscription

**List change step**: Owner-channel delivery steps for a tool-list change.

- selectOwner
- discardClosed
- send
- discardFailed

**Catalog source**: The sources used when composing a host tools listing.

- frozenRegistry
- hostSource

**Schema preparation**: The stages of preparing a derived registered tool schema.

- deriveInput
- inlineReferences
- normalizeInputRoot
- deriveOutputAsSerialized
- validateOutputRoot

**Schema source**: Where a served input schema comes from: core or a spiice in the frozen registry, or the host tool source.

- substrate
- spiice
- hostTool

**Served tool**: The tool whose input schema carries an `x-` keyword: the conversation batch tool, or any other.

- recordUtteranceBatch
- other

**Wire extension**: An `x-` keyword in a served input schema: core's batch byte limit, another keyword under the reserved prefix, or one outside it.

- batchByteLimit
- reserved
- hostOwned

**Action argument source**: The registered vocabulary entries an authorization leaf can resolve.

- selectedTaggedFields
- argvEnvelope
- flatEnvelope

**max title chars** = 60: The shared character limit on tool and action titles.

**max host tool name chars** = 128: The longest host tool name in characters.

**client instructions chars** = 4096: The server instructions length Claude Code shows whole, in characters.

**max host instructions chars** = 2560: The longest host instructions contribution in characters.

**unknown operator** = "unknown": The recorded label when neither the authenticated caller nor the call names a model.

**memory profile** = "memory": The wire spelling of the memory tool profile.

**full profile** = "full": The wire spelling of the full tool profile.

**resource key prefix** = "resource": The reserved head of a resource scope key.

**guide scope key** = "resource:how-to": Canonical scope key for the synthesized usage guide.

**open api version** = "3.2.0": OpenAPI version with a fixed QUERY operation field.

**open api schema dialect** = "https://json-schema.org/draft/2020-12/schema": JSON Schema dialect embedded in the REST projection.

**private cache control** = "private, no-store": Cache policy on caller-scoped REST responses and problem documents.

**problem type prefix** = "https://proxiima.dev/errors/": Canonical prefix of a problem type URI.

**flat arguments** = \[coerceSpaceAliases, applyUnknownFieldPolicy, deserialize, reportDroppedKeys]: Normalize aliases before judging fields; report dropped keys on a successful result.

**tagged agreement** = \[actionDiscriminator, uniqueExactActionSet, matchingAllowedFields, matchingRequiredFields]: Freeze requires a unique, exact action set with matching allowed and required fields.

**title checks** = \[nonempty, trimmed, noControlCharacters, withinCharacterLimit]: A title must be nonempty, trimmed, control-free and within the character limit.

**key part checks** = \[nonempty, noSeparator, providerSafe]: Key parts must be nonempty and preserve their provider-safe spelling without the key separator.

**call checks** = \[rejectNul, deriveKey, recordKey, admitCapabilities, admitSelectedOwner]: The shared request path rejects NUL before the gate and records the judged key before deciding.

**listing checks** = \[callerScope, servedSurface, ownerAccess, requestBehaviors]: Listings intersect caller scope, deployment policy, owner access and behavior visibility.

**reserved resource scheme** = "proxiima": The URI scheme reserved for core substrate resources.

**instruction order** = \[visibleSurface, boundedHostContribution]: Generated instructions precede a bounded host contribution.

**list change listeners** = \[initializedSession, selectedSubscription]: Sessions and selected subscriptions listen for tool-list changes.

**list change delivery** = \[selectOwner, discardClosed, send, discardFailed]: A tool-list change addresses only its owner's live listeners and discards failed deliveries.

**mcp catalog sources** = \[frozenRegistry, hostSource]: A tools listing draws from the frozen registry and the host tool source.

**schema preparation** = \[deriveInput, inlineReferences, normalizeInputRoot, deriveOutputAsSerialized, validateOutputRoot]: Registration inlines input schemas, normalizes the MCP root and derives output for serialization.

**reserved extension prefix** = "x-proxiima-": The head of every `x-` keyword Proxiima defines, matched ignoring ASCII case. No spiice or host tool serves a keyword under it.

**batch byte limit keyword** = "x-proxiima-max-bytes": The one `x-` keyword core serves, under the reserved prefix: the byte limit of a conversation batch, a sum over every string that JSON Schema has no keyword for.

| dispatch | effect source | tool key form | action argument source |
| --- | --- | --- | --- |
| flat | tool | tool | flatEnvelope |
| taggedAction | selectedAction | actionLeaf | selectedTaggedFields |
| argv | selectedAction | actionLeaf | argvEnvelope |

- effect source: Flat tools declare their own effect and dispatchers declare effects per action.
- tool key form: A flat tool contributes its tool key and either dispatcher contributes action leaves.
- action argument source: Registered argument validation selects fields from the action or the tool envelope.

| dispatch | read only | tolerant fields allowed |
| --- | --- | --- |
| flat | yes | yes |
| flat | no | no |
| taggedAction | yes | no |
| taggedAction | no | no |
| argv | yes | no |
| argv | no | no |

- tolerant fields allowed: Only a flat tool that declares a read may opt into dropping unknown keys.

| title key | title key admitted |
| --- | --- |
| ownTool | yes |
| declaredAction | yes |
| unknownAction | no |
| foreignTool | no |
| resource | no |

- title key admitted: A title is available only for the tool's own key and its declared actions.

| read only | owner need | owner requirement |
| --- | --- | --- |
| yes | memory | read |
| yes | goalWork | read |
| no | memory | memoryWrite |
| no | goalWork | goalWork |

- owner requirement: A read needs read access; other calls require the declared kind of owner work.

| effect | replay of | strength | effect hints |
| --- | --- | --- | --- |
| readOnly | idempotent | 0 | read only: yes, destructive: no, idempotent: — |
| additive (idempotent) | idempotent | 1 | read only: no, destructive: no, idempotent: yes |
| additive (nonIdempotent) | nonIdempotent | 1 | read only: no, destructive: no, idempotent: no |
| disclose (idempotent) | idempotent | 2 | read only: no, destructive: yes, idempotent: yes |
| disclose (nonIdempotent) | nonIdempotent | 2 | read only: no, destructive: yes, idempotent: no |
| destructive (idempotent) | idempotent | 3 | read only: no, destructive: yes, idempotent: yes |
| destructive (nonIdempotent) | nonIdempotent | 3 | read only: no, destructive: yes, idempotent: no |

- replay of: Reads replay idempotently; writes use their declared replay behavior.
- strength: Effect kinds in total order: a read, an additive write, a disclosure, a destructive write. A dispatcher declares the strongest of its actions.
- effect hints: A read says it destroys nothing and omits the replay hint; write annotations carry destructive and replay hints, and a disclosure is marked destructive because a reader it admits cannot be made to forget.

| reply | json reply | reply with output schema |
| --- | --- | --- |
| structured | yes | yes |
| structuredWithContent | yes | yes |
| content | no | no |
| failure | no | yes |
| structuredFailure | no | no |

- json reply: Structured success variants can become a JSON-only answer, which leaves out the content blocks beside the object.
- reply with output schema: Which reply form a tool with an output schema may return successfully.

| call failure | call failure answer |
| --- | --- |
| unresolved | protocolError |
| notAuthorized | protocolError |
| invalidInput | toolError |
| notFound | toolError |
| layeringViolation | toolError |
| idempotencyConflict | toolError |
| headMoved | toolError |
| spacesUnsearched | toolError |
| invalidRequest | protocolError |
| capacityExhausted | protocolError |
| storeUnavailable | protocolError |
| internal | protocolError |

- call failure answer: These failures are results, so the model reads the reason and corrects the call: a refused argument, a reference to nothing the caller can see, a source of a kind the new memory may not be made from, a request key that names other content, a revision of a version that is no longer the head, and a semantic search of spaces that have no embedding route. Every other failure is a protocol error.

| resource scheme | host resource scheme admitted |
| --- | --- |
| reserved | no |
| hostDefined | yes |
| invalid | no |

- host resource scheme admitted: Host resource listings and reads admit only valid non-reserved schemes.

| schema source | served tool | wire extension | wire extension admitted |
| --- | --- | --- | --- |
| substrate | recordUtteranceBatch | batchByteLimit | yes |
| substrate | recordUtteranceBatch | reserved | no |
| substrate | recordUtteranceBatch | hostOwned | no |
| substrate | other | batchByteLimit | no |
| substrate | other | reserved | no |
| substrate | other | hostOwned | no |
| spiice | recordUtteranceBatch | batchByteLimit | no |
| spiice | recordUtteranceBatch | reserved | no |
| spiice | recordUtteranceBatch | hostOwned | yes |
| spiice | other | batchByteLimit | no |
| spiice | other | reserved | no |
| spiice | other | hostOwned | yes |
| hostTool | recordUtteranceBatch | batchByteLimit | no |
| hostTool | recordUtteranceBatch | reserved | no |
| hostTool | recordUtteranceBatch | hostOwned | yes |
| hostTool | other | batchByteLimit | no |
| hostTool | other | reserved | no |
| hostTool | other | hostOwned | yes |

- wire extension admitted: Core serves its batch byte limit on the batch tool and no other `x-` keyword. A spiice or host tool serves the keywords outside the reserved prefix and none under it.

✓ **an output schema admits structured successes and plain failures**: A tool with an output schema answers a structured success, with or without content blocks beside it, or a plain failure. So a client that validates against the schema finds the object in every success.

`∀ (reply : Proxiima.ToolSurface.Reply), Proxiima.ToolSurface.replyWithOutputSchema reply = true ↔ Proxiima.ToolSurface.jsonReply reply = true ∨ reply = Proxiima.ToolSurface.Reply.failure`

✓ **only correctable arguments are tool errors**: The failures answered as a result are exactly `invalidInput`, `notFound`, `layeringViolation`, `idempotencyConflict`, `headMoved` and `spacesUnsearched`.

`∀ (failure : Proxiima.ToolSurface.CallFailure), Proxiima.ToolSurface.callFailureAnswer failure = Proxiima.ToolSurface.CallFailureAnswer.toolError ↔ failure = Proxiima.ToolSurface.CallFailure.invalidInput ∨ failure = Proxiima.ToolSurface.CallFailure.notFound ∨ failure = Proxiima.ToolSurface.CallFailure.layeringViolation ∨ failure = Proxiima.ToolSurface.CallFailure.idempotencyConflict ∨ failure = Proxiima.ToolSurface.CallFailure.headMoved ∨ failure = Proxiima.ToolSurface.CallFailure.spacesUnsearched`

✓ **core serves only the batch byte limit**: Core serves one keyword and no other.

`∀ (tool : Proxiima.ToolSurface.ServedTool) (extension : Proxiima.ToolSurface.WireExtension), Proxiima.ToolSurface.wireExtensionAdmitted Proxiima.ToolSurface.SchemaSource.substrate tool extension = true ↔ tool = Proxiima.ToolSurface.ServedTool.recordUtteranceBatch ∧ extension = Proxiima.ToolSurface.WireExtension.batchByteLimit`

✓ **host owned extension is served**: A spiice's or a host tool's own keyword reaches the wire.

`∀ (tool : Proxiima.ToolSurface.ServedTool), Proxiima.ToolSurface.wireExtensionAdmitted Proxiima.ToolSurface.SchemaSource.spiice tool Proxiima.ToolSurface.WireExtension.hostOwned = true ∧ Proxiima.ToolSurface.wireExtensionAdmitted Proxiima.ToolSurface.SchemaSource.hostTool tool Proxiima.ToolSurface.WireExtension.hostOwned = true`

✓ **served extension prefix names its owner**: A served keyword under the reserved prefix is core's and one outside it is a spiice's or host tool's, so the prefix of a served keyword names who defines it.

`∀ (source : Proxiima.ToolSurface.SchemaSource) (tool : Proxiima.ToolSurface.ServedTool) (extension : Proxiima.ToolSurface.WireExtension), Proxiima.ToolSurface.wireExtensionAdmitted source tool extension = true → (extension = Proxiima.ToolSurface.WireExtension.hostOwned ↔ source ≠ Proxiima.ToolSurface.SchemaSource.substrate)`

## Transport

**Listener requirement**: Requirements for a configured serving address.

- hostAuthenticator
- noInsecureSingleOwnerMode
- loopbackWithoutExposure
- resolvedHostsWithExposure
- concreteOriginWithExposure
- noWildcardHosts
- noWildcardOriginsWithExposure

**Authority source**: The inbound authority sources in order of precedence.

- host
- requestAuthority

**Public host source**: Inputs used to choose public hosts.

- explicit
- publicUrl
- allowedOrigins

**Origin part**: Parts of a browser origin matched against a pattern.

- concreteScheme
- concreteHost
- exactOrAnyPort

**Origin scheme**: Schemes distinguished when a request Origin omits its port.

- http
- https
- other

**Guard**: Listener layers, in request execution order.

- bodyLimit
- host
- origin
- routeAuthentication

**Declared length**: What the request reveals about its body size before the body is read.

- aboveLimit
- withinLimit
- unavailable

**Body action**: The action of the outer body guard.

- refuseEarly
- limitReads

**Browser request**: Browser request classes distinguished by the Origin guard.

- noOrigin
- invalidOrigin: An Origin outside the allowlist, malformed or repeated.
- actual
- validPreflight
- malformedPreflight

**Origin action**: Whether to continue to the route or answer at the Origin guard.

- continueToRoute
- originForbidden
- preflightNoContent
- preflightBadRequest

**Route group**: Listener routes grouped by their guard placement.

- probe
- publicRoute
- protectedRoute

**Rest exposure**: What the compile feature and runtime setting can expose.

- disabled
- unavailable
- served

**Action method**: HTTP methods recognized for actions on the REST tool surface.

- post
- query
- other

**Narrowed action check**: Where an action key can be supplied on a narrowed REST route.

- pathSuppliesAction
- bodyMustOmitAction

**Oidc sign in**: The sign-in kinds distinguished when stock OIDC authentication decides whether to name a default owner.

- person: An ordinary person's sign-in without an `owner` claim (not a forwarder), with ordinary roles resolved.
- namesOwnerClaim: An ordinary sign-in whose verified token carries an `owner` claim, whatever its value.
- forwarder: A configured forwarder subject whose request owner comes from a verified forwarded claim.
- forwardedOnly: A forwarded-only authentication path where ordinary roles are not resolved.

**Default owner**: What stock OIDC authentication names as the trusted default owner before any host role shaper runs.

- personalSpace: The subject's own personal space.
- none: No default owner; the request must name an owner or the host must supply one.

**Session selector**: How the request presents a session id (`Mcp-Session-Id`).

- absent
- unknown: Malformed, not live for this principal, or bound to an owner other than the verified forwarded claim (the transport answers 404).
- bound

**Header selector**: How the request presents an owner header (`X-Proxiima-Owner`).

- absent
- invalidOrConflicting: Present but malformed, or naming an owner that conflicts with the bound session or verified forwarded claim.
- unauthorized: Valid owner UUID agreeing with any bound session or verified forwarded claim, for which the caller holds no role.
- authorized: Valid owner UUID agreeing with any bound session or verified forwarded claim, for which the caller holds a role.

**Header settled**: What the session and owner headers settle on their own.

- useSession: Use the bound session's owner; the request still requires a live role on that owner.
- useHeader
- unknownSession
- refusedSelection
- unauthorizedOwner
- askCredential: The request names no owner, so the credential is asked.

**Credential owner**: What the verified credential names when neither header does. A forwarder carries no role and so no default.

- none
- trustedDefault
- forwarded

**Credential settled**: The owner taken from the credential when neither header names one.

- useForwarded
- useDefault
- refusedSelection

**Credential failure**: Transport refusal classes following credential and owner resolution.

- invalidBearer
- unavailableSession
- ownerSelectionRefused

**Binding operation**: Session binding operations at admission and observation.

- pruneIdle
- evictOldestOfPrincipal
- refuseRatherThanEvictAnotherPrincipal
- closeRemovedOrRefusedTransport
- refreshLiveBinding

**Mcp entry**: Protocol entry modes that distinguish session support.

- initialize
- perRequest

**Header requirement**: Admission requirements at request-header projection.

- allowlistedNameOrPrefix
- singleValue
- visibleAscii

**Outbound endpoint**: Transport categories distinguished by outbound endpoint validation.

- https
- plaintextEligibleHost
- plaintextOtherHost
- unsupportedScheme

**Plaintext host exclusion**: Components excluded from an exact plaintext host name.

- wildcards
- addresses
- ranges
- ports
- schemes

**canonical bind** = "127.0.0.1:31415": The loopback address supplied by the canonical MCP host.

**default expose network** = no: Network exposure is opt-in.

**default rest enabled** = no: The REST runtime switch starts off.

**default health endpoints** = no: The health route switch starts off.

**listener requirements** = \[hostAuthenticator, noInsecureSingleOwnerMode, loopbackWithoutExposure, resolvedHostsWithExposure, concreteOriginWithExposure, noWildcardHosts, noWildcardOriginsWithExposure]: The requirements for serving on the configured listener.

**authority source** = \[host, requestAuthority]: The listener checks Host when present and otherwise checks the request URI authority.

**loopback hosts** = \["localhost", "127.0.0.1", "::1"]: Hosts present in every listener's authority allowlist.

**loopback origins** = \["http://localhost", "http://127.0.0.1", "http://\[::1]"]: Loopback browser origins used when none are configured for the listener.

**webview origins** = \["tauri://localhost", "https://tauri.localhost"]: Desktop webview origins used when none are configured for the listener.

**public host sources** = \[explicit, publicUrl, allowedOrigins]: Public hosts come from the explicit list when present, or are derived from both the public URL and the allowed origins.

**origin match** = \[concreteScheme, concreteHost, exactOrAnyPort]: Match a concrete scheme, a concrete host and either an exact port or any port.

**http port** = 80: Default port of an HTTP request Origin.

**https port** = 443: Default port of an HTTPS request Origin.

**guard order** = \[bodyLimit, host, origin, routeAuthentication]: The composed router checks the body, Host and Origin before route authentication.

**default body bytes** = 4194304: The default listener and MCP request body budget in bytes.

**min body bytes** = 1: Smallest configured listener request body budget in bytes.

**readiness database seconds** = 2: The database check's readiness timeout in seconds.

**narrowed action** = \[pathSuppliesAction, bodyMustOmitAction]: A narrowed REST route injects the path action and refuses any action field in the body.

**owner header** = "X-Proxiima-Owner": The owner selector's HTTP header name.

**session binding operations** = \[pruneIdle, evictOldestOfPrincipal, refuseRatherThanEvictAnotherPrincipal, closeRemovedOrRefusedTransport, refreshLiveBinding]: Binding admission prunes idle entries and evicts only its principal's oldest entries; observation refreshes a live binding.

**binding idle seconds** = 3600: Idle lifetime in seconds of an in-process owner binding.

**max bindings** = 4096: Largest number of local owner bindings.

**max principal bindings** = 64: Largest number of local owner bindings for one principal.

**default legacy sessions** = yes: Legacy MCP sessions are enabled by default.

**default json response** = no: Stateless MCP calls do not prefer JSON by default.

**default sse ping seconds** = 15: The default SSE ping interval in seconds.

**default session idle seconds** = 300: The default transport session idle timeout in seconds.

**default sse retry seconds** = 3: The default SSE retry hint in seconds.

**disable timer seconds** = 0: A zero in any of the three transport duration settings disables its timer.

**default heartbeat seconds** = 30: The normal progress notification interval in seconds.

**min heartbeat milliseconds** = 100: Minimum progress notification interval in milliseconds.

**max mcp revision** = "2026-07-28": Newest MCP revision the handler implements.

**list ttl milliseconds** = 0: Freshness of MCP list results in milliseconds.

**credential headers** = \["authorization", "proxy-authorization", "cookie"]: Headers excluded from forwarding by exact name and by prefix.

**projected header** = \[allowlistedNameOrPrefix, singleValue, visibleAscii]: A projected header must match the allowlist, have one value and be visible ASCII.

**plaintext host exclusions** = \[wildcards, addresses, ranges, ports, schemes]: The exclusions for exact plaintext host names.

| origin scheme | origin default port |
| --- | --- |
| http | 80 |
| https | 443 |
| other | — |

- origin default port: The implicit port of a request Origin for schemes with an HTTP port convention.

| declared length | body budget |
| --- | --- |
| aboveLimit | refuseEarly |
| withinLimit | limitReads |
| unavailable | limitReads |

- body budget: Refuse an over-cap declared length immediately and limit streaming reads for every other body.

| browser request | browser admission |
| --- | --- |
| noOrigin | continueToRoute |
| invalidOrigin | originForbidden |
| actual | continueToRoute |
| validPreflight | preflightNoContent |
| malformedPreflight | preflightBadRequest |

- browser admission: The Origin guard refuses invalid origins, answers preflight, and continues for native and allowed actual requests.

| route group | route guards |
| --- | --- |
| probe | \[] |
| publicRoute | \[bodyLimit, host, origin] |
| protectedRoute | \[bodyLimit, host, origin, routeAuthentication] |

- route guards: Guard placement for probes, public routes and protected routes.

| compiled | enabled | rest exposure |
| --- | --- | --- |
| yes | yes | served |
| yes | no | disabled |
| no | yes | unavailable |
| no | no | disabled |

- rest exposure: REST serves only with both switches on, and an enabled setting without REST support is reported as unavailable.

| action method | read only | rest action method |
| --- | --- | --- |
| post | yes | yes |
| post | no | yes |
| query | yes | yes |
| query | no | no |
| other | yes | no |
| other | no | no |

- rest action method: Actions accept POST, and QUERY is available for read-only actions.

| oidc sign in | carries personal role | narrowed | oidc default owner |
| --- | --- | --- | --- |
| person | yes | yes | none |
| person | yes | no | personalSpace |
| person | no | yes | none |
| person | no | no | none |
| namesOwnerClaim | yes | yes | none |
| namesOwnerClaim | yes | no | none |
| namesOwnerClaim | no | yes | none |
| namesOwnerClaim | no | no | none |
| forwarder | yes | yes | none |
| forwarder | yes | no | none |
| forwarder | no | yes | none |
| forwarder | no | no | none |
| forwardedOnly | yes | yes | none |
| forwardedOnly | yes | no | none |
| forwardedOnly | no | yes | none |
| forwardedOnly | no | no | none |

- oidc default owner: Only an unconfined ordinary person's own sign-in without an `owner` claim whose resolved context already carries a role for their personal space defaults to that personal space; narrowing clears any prior default.

| session selector | header selector | settle headers |
| --- | --- | --- |
| absent | absent | askCredential |
| absent | invalidOrConflicting | refusedSelection |
| absent | unauthorized | unauthorizedOwner |
| absent | authorized | useHeader |
| unknown | absent | unknownSession |
| unknown | invalidOrConflicting | unknownSession |
| unknown | unauthorized | unknownSession |
| unknown | authorized | unknownSession |
| bound | absent | useSession |
| bound | invalidOrConflicting | refusedSelection |
| bound | unauthorized | unauthorizedOwner |
| bound | authorized | useSession |

- settle headers: The owner the headers settle: an unknown session first, then an invalid or conflicting header, then an unauthorized header, then the bound session, then the header. The credential is asked only when both headers are absent.

| credential owner | settle credential |
| --- | --- |
| none | refusedSelection |
| trustedDefault | useDefault |
| forwarded | useForwarded |

- settle credential: The owner of a request whose headers name none.

| credential failure | credential failure status |
| --- | --- |
| invalidBearer | 401 |
| unavailableSession | 404 |
| ownerSelectionRefused | 403 |

- credential failure status: Invalid bearer is 401, unavailable session is opaque 404, and refused owner selection is 403.

| mcp entry | legacy enabled | mcp sessions |
| --- | --- | --- |
| initialize | yes | yes |
| initialize | no | no |
| perRequest | yes | no |
| perRequest | no | no |

- mcp sessions: Only legacy initialize can use a server-side session, and only when enabled.

| outbound endpoint | plaintext enabled | outbound transport |
| --- | --- | --- |
| https | yes | yes |
| https | no | yes |
| plaintextEligibleHost | yes | yes |
| plaintextEligibleHost | no | no |
| plaintextOtherHost | yes | no |
| plaintextOtherHost | no | no |
| unsupportedScheme | yes | no |
| unsupportedScheme | no | no |

- outbound transport: HTTPS is admitted; HTTP requires both a permissive policy and a loopback or explicitly named host.

✓ **only unconfined person with personal role defaults**: Only an unconfined ordinary person without an `owner` claim carrying a personal role receives a default owner.

`∀ (signIn : Proxiima.Transport.OidcSignIn) (carriesPersonalRole narrowed : Bool), Proxiima.Transport.oidcDefaultOwner signIn carriesPersonalRole narrowed = Proxiima.Transport.DefaultOwner.personalSpace ↔ signIn = Proxiima.Transport.OidcSignIn.person ∧ carriesPersonalRole = true ∧ narrowed = false`

✓ **credential asked only without headers**: The credential, and so its default, is asked only when neither header is present.

`∀ (session : Proxiima.Transport.SessionSelector) (header : Proxiima.Transport.HeaderSelector), Proxiima.Transport.settleHeaders session header = Proxiima.Transport.HeaderSettled.askCredential ↔ session = Proxiima.Transport.SessionSelector.absent ∧ header = Proxiima.Transport.HeaderSelector.absent`

✓ **unknown session never asks credential**: An unknown session always yields `unknownSession`, regardless of any owner header, and never asks the credential.

`∀ (header : Proxiima.Transport.HeaderSelector), Proxiima.Transport.settleHeaders Proxiima.Transport.SessionSelector.unknown header = Proxiima.Transport.HeaderSettled.unknownSession`

✓ **default only without forwarded**: A trusted default is used only when the credential carries one without a verified forwarded owner.

`∀ (credential : Proxiima.Transport.CredentialOwner), Proxiima.Transport.settleCredential credential = Proxiima.Transport.CredentialSettled.useDefault ↔ credential = Proxiima.Transport.CredentialOwner.trustedDefault`

## Causa

Causa — Audience

- Definition **has**: A role's capability predicate.

✓ **has meet** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Capability intersection for a role cap.

`∀ (x y : Causa.Role) (c : Causa.Capability), (x.meet y).has c ↔ x.has c ∧ y.has c`

✓ **has join** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Capability union across roles.

`∀ (x y : Causa.Role) (c : Causa.Capability), (x.join y).has c ↔ x.has c ∨ y.has c`

✓ **has write read** (axioms: none): Read access follows from write access at the same memory kind.

`∀ (r : Causa.Role) (k : Causa.AccessKind), r.has (Causa.Capability.write k) → r.has (Causa.Capability.read k)`

✓ **admin has** (axioms: none): The capabilities of the unrestricted group role.

`∀ (c : Causa.Capability), Causa.Role.admin.has c`

- Definition **gives**: A capability inherited through group membership.

✓ **gives mono** (axioms: none): Lifting capability implication from roles to groups.

`∀ {g : Causa.Group} {u : Causa.User} {c d : Causa.Capability}, (∀ (r : Causa.Role), r.has c → r.has d) → g.gives u c → g.gives u d`

✓ **gives mount** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Capability resolution under a subgroup cap.

`∀ (g : Causa.Group) (cap : Causa.Role) (u : Causa.User) (c : Causa.Capability), (g.mount cap).gives u c ↔ g.gives u c ∧ cap.has c`

✓ **gives union** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Capability resolution across group memberships.

`∀ (a b : Causa.Group) (u : Causa.User) (c : Causa.Capability), (a.union b).gives u c ↔ a.gives u c ∨ b.gives u c`

- Definition **only**: The synthetic group used to resolve an individual grant subject.

- Definition **subject**: The current membership of a grant subject.

- Definition **gives**: The capability conveyed by a grant under current membership.

✓ **gives iff** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The two conditions for a grant to convey a capability.

`∀ (g : Causa.Grant) (s : Causa.OwnerState) (u : Causa.User) (c : Causa.Capability), g.gives s u c ↔ g.role.has c ∧ (s.subject g.subject).gives u c`

- Definition **flattened**: The resolved group used for audience lookup.

✓ **flattened gives** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Equivalence of flattened lookup and per-grant authorization.

`∀ (s : Causa.OwnerState) (o : Causa.Owner) (gs : List Causa.Grant) (u : Causa.User) (c : Causa.Capability), (Causa.flattened s o gs).gives u c ↔ Causa.Group.gives o u c ∨ ∃ g, g ∈ gs ∧ g.gives s u c`

✓ **mount mount** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Composition of nested subgroup caps.

`∀ (g : Causa.Group) (a b : Causa.Role), (g.mount a).mount b = g.mount (a.meet b)`

✓ **mount union** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Distribution of a subgroup cap over a group union.

`∀ (a b : Causa.Group) (cap : Causa.Role), (a.union b).mount cap = (a.mount cap).union (b.mount cap)`

✓ **grant to person** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Capability resolution for a grant addressed directly to a person.

`∀ (s : Causa.OwnerState) (u requester : Causa.User) (r : Causa.Role) (c : Causa.Capability), { subject := Causa.Subject.person u, role := r }.gives s requester c ↔ requester = u ∧ r.has c`

✓ **drop gives self** (axioms: `propext`): Revocation of the removed member's group capabilities.

`∀ (g : Causa.Group) (u : Causa.User) (c : Causa.Capability), ¬(g.drop u).gives u c`

✓ **drop gives other** (axioms: `propext`, `Quot.sound`): Preservation of other members' capabilities on removal.

`∀ (g : Causa.Group) {u x : Causa.User}, x ≠ u → ∀ (c : Causa.Capability), (g.drop u).gives x c ↔ g.gives x c`

✓ **drop ends grant** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Revocation through a group grant after membership removal.

`∀ (s s' : Causa.OwnerState) (o : Causa.OwnerRef) (u : Causa.User) (r : Causa.Role) (c : Causa.Capability), s'.resolve o = Causa.Group.drop (s.resolve o) u → ¬{ subject := Causa.Subject.group o, role := r }.gives s' u c`

✓ **drop keeps others** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of other recipients' grant capabilities after membership removal.

`∀ (s s' : Causa.OwnerState) (o : Causa.OwnerRef) {u x : Causa.User}, x ≠ u → ∀ (r : Causa.Role) (c : Causa.Capability), s'.resolve o = Causa.Group.drop (s.resolve o) u → ({ subject := Causa.Subject.group o, role := r }.gives s' x c ↔ { subject := Causa.Subject.group o, role := r }.gives s x c)`

✓ **may manage iff gives** (axioms: `propext`): Group management expressed as a resolved capability.

`∀ (r : Causa.User) (o : Causa.Owner), Causa.may_manage r o ↔ Causa.Group.gives o r Causa.Capability.manages`

Causa — Authorization

- Definition **may read**: Owner-scoped memory read authorization.

- Definition **may write**: Owner-scoped memory write authorization.

- Definition **may read goals**: Owner-scoped Goal read authorization.

- Definition **may administer**: Authorization to administer an owner.

- Definition **may manage**: Authorization to change a group's membership and roles.

✓ **may write implies read** (axioms: none): Owner-scoped writes imply reads at the same memory kind.

`∀ (r : Causa.User) (o : Causa.Owner) (k : Causa.AccessKind), Causa.may_write r o k → Causa.may_read r o k`

- Definition **forwarding role**: Roles available to verified forwarders.

- Definition **forwarding cap**: The upper bound on a forwarded role.

- Definition **preset**: `Causa.ForwardingRole → Causa.Role`

- Definition **to role**: The effective role of a verified forwarder whose credential claims `read` and `goals`.

- Definition **request has role**: Role resolution for a request at one owner.

- Definition **request may read**: `Causa.OwnerState → Causa.ForwardingPolicy → Causa.User → Causa.RequestAuthority → Causa.OwnerRef → Causa.AccessKind → Prop`

✓ **forwarding role capped** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A forwarded role is bounded by `Causa.Role.forwardingCap`.

`∀ (s : Causa.OwnerState) (p : Causa.ForwardingPolicy) (r : Causa.User) (c : Causa.VerifiedForwardedOwner) (o : Causa.OwnerRef) (role : Causa.Role), Causa.request_has_role s p r (Causa.RequestAuthority.forwarded c) o role → ∃ x, role = x.meet Causa.Role.forwardingCap`

✓ **forwarding role reads within claim** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A forwarded request reads no memory kind above the read ceiling its credential claims.

`∀ (s : Causa.OwnerState) (p : Causa.ForwardingPolicy) (r : Causa.User) (c : Causa.VerifiedForwardedOwner) (o : Causa.OwnerRef) (role : Causa.Role), Causa.request_has_role s p r (Causa.RequestAuthority.forwarded c) o role → ∀ (k : Causa.AccessKind), role.mayRead k → Proxiima.OwnerAuthority.covers c.read k = true`

✓ **forwarding role reads goals within claim** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A forwarded request reads no Goal its credential's Goal claim does not read.

`∀ (s : Causa.OwnerState) (p : Causa.ForwardingPolicy) (r : Causa.User) (c : Causa.VerifiedForwardedOwner) (o : Causa.OwnerRef) (role : Causa.Role), Causa.request_has_role s p r (Causa.RequestAuthority.forwarded c) o role → role.readsGoals → c.goals.canRead = true`

✓ **forwarding role no management** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (s : Causa.OwnerState) (p : Causa.ForwardingPolicy) (r : Causa.User) (c : Causa.VerifiedForwardedOwner) (o : Causa.OwnerRef) (role : Causa.Role), Causa.request_has_role s p r (Causa.RequestAuthority.forwarded c) o role → ¬role.manages`

✓ **forwarding role no administration** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (s : Causa.OwnerState) (p : Causa.ForwardingPolicy) (r : Causa.User) (c : Causa.VerifiedForwardedOwner) (o : Causa.OwnerRef) (role : Causa.Role), Causa.request_has_role s p r (Causa.RequestAuthority.forwarded c) o role → ¬role.administers`

✓ **forwarding role no goal work** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (s : Causa.OwnerState) (p : Causa.ForwardingPolicy) (r : Causa.User) (c : Causa.VerifiedForwardedOwner) (o : Causa.OwnerRef) (role : Causa.Role), Causa.request_has_role s p r (Causa.RequestAuthority.forwarded c) o role → ¬role.worksGoals`

- Definition **request may work goals**: Owner-scoped Goal work authorization.

- Definition **request may write goal work**: Authorization for Fact effects declared by a host-state Goal work command.

Causa — Citations

- Definition **blob id**: `Causa.Blob → Causa.BlobId`

- Definition **blob owner**: `Causa.Blob → Causa.Owner`

- Definition **memory cites**: The blob citation declared by a Memory admission.

✓ **citation owner match** (axioms: none)

`∀ (m : Causa.Memory) (b : Causa.Blob), Causa.memory_cites m b → Causa.memory_owner m = Causa.blob_owner b`

Causa — Compliance

- Definition **abandoned**: `Causa.Owner → Prop`

- Definition **unreferenced**: Absence of incoming pins from surviving Memories and Goals.

- Definition **forgotten**: Whether a stored Memory is flagged as forgotten.

- Definition **admits**: Authorization to issue a spiice-scoped erase for an owner.

**Spiice scoped erase**: An authorized selection of series for spiice-scoped erasure.

- Premise **authorized**: authority.admits owner
- Premise **own schema**: ∀ (h : Causa.Handle), h ∈ handles → ownSchemas (seriesSchema h)
- Premise **in owner**: Ownership of every stored version in the erase selection.

- Definition **selects**: Whether the erase selection covers a stored version.

- Definition **wipeable**: Eligibility for hard erasure.

- Definition **pin render live**: Whether a pin resolves to a live Memory for rendering.

- Definition **pin render forgotten**: `Causa.Set Causa.Memory → Causa.MemoryId → Prop`

✓ **pin render live not forgotten** (axioms: `propext`)

`∀ (memories : Causa.Set Causa.Memory), Causa.MemoryIdUnique memories → ∀ (id : Causa.MemoryId), Causa.pin_render_live memories id → ¬Causa.pin_render_forgotten memories id`

- Definition **hard erase memory rows**: The committed Memory set after a hard erase.

- Definition **hard erase memory witnesses**: The pin-witness set after a Memory hard erase.

**Hard erase memory transition**: The committed-state relation for erasing one Memory admission.

- Premise **target in memories**: target ∈ memories
- Premise **memory ids unique**: Causa.MemoryIdUnique memories
- Premise **witness ids unique**: Causa.ErasedPinTargetIdUnique targets
- Premise **witness memory disjoint**: Causa.ErasedTargetsDisjointMemories targets (Causa.hardEraseMemoryRows memories target)
- Premise **witness goal disjoint**: Causa.ErasedTargetsDisjointGoals targets goals
- Premise **target witness compatible**: Causa.ErasedPinTargetKindCompatible targets (Causa.memory\_t target) (Causa.memory\_kind target).pinTargetKind
- Premise **target not goal**: ∀ (g : Causa.Goal), g ∈ goals → Causa.memory\_t target ≠ Causa.goal\_t g
- Premise **memories eq**: memories' = Causa.hardEraseMemoryRows memories target
- Premise **targets eq**: targets' = Causa.hardEraseMemoryWitnesses targets target

✓ **hard erase memory records kind** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Memory) (memories' : Causa.Set Causa.Memory) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseMemoryTransition memories goals targets target memories' targets' → Causa.recordedMemoryTargetKind targets' (Causa.memory_t target) (Causa.memory_kind target)`

✓ **hard erase memory result well formed** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Memory) (memories' : Causa.Set Causa.Memory) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseMemoryTransition memories goals targets target memories' targets' → Causa.ErasedPinTargetIdUnique targets' ∧ Causa.ErasedTargetsDisjointMemories targets' memories' ∧ Causa.ErasedTargetsDisjointGoals targets' goals`

- Definition **hard erase goal rows**: The committed Goal set after a hard erase.

- Definition **hard erase goal witnesses**: `Causa.Set Causa.ErasedPinTarget → Causa.Goal → Causa.Set Causa.ErasedPinTarget`

**Hard erase goal transition**

- Premise **target in goals**: target ∈ goals
- Premise **witness ids unique**: Causa.ErasedPinTargetIdUnique targets
- Premise **witness memory disjoint**: Causa.ErasedTargetsDisjointMemories targets memories
- Premise **witness goal disjoint**: Causa.ErasedTargetsDisjointGoals targets (Causa.hardEraseGoalRows goals target)
- Premise **target witness compatible**: Causa.ErasedPinTargetKindCompatible targets (Causa.goal\_t target) Proxiima.Memory.EntityKind.Goal
- Premise **target not memory**: ∀ (m : Causa.Memory), m ∈ memories → Causa.goal\_t target ≠ Causa.memory\_t m
- Premise **memories eq**: memories' = memories
- Premise **goals eq**: goals' = Causa.hardEraseGoalRows goals target
- Premise **targets eq**: targets' = Causa.hardEraseGoalWitnesses targets target

✓ **hard erase goal records kind** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Goal) (memories' : Causa.Set Causa.Memory) (goals' : Causa.Set Causa.Goal) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseGoalTransition memories goals targets target memories' goals' targets' → Causa.recordedGoalTargetExists targets' (Causa.goal_t target)`

✓ **hard erase goal result well formed** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Goal) (memories' : Causa.Set Causa.Memory) (goals' : Causa.Set Causa.Goal) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseGoalTransition memories goals targets target memories' goals' targets' → Causa.ErasedPinTargetIdUnique targets' ∧ Causa.ErasedTargetsDisjointMemories targets' memories' ∧ Causa.ErasedTargetsDisjointGoals targets' goals'`

Causa — Decisions: the quote of a sentence, over the rule of `Proxiima.Decisions.endsUnit`

✓ **all sentences of a person fit one answer** (axioms: none): Every sentence one person has in a version fits the text one answer may carry, so a version grows by no more than that with each person who corrects it.

`Proxiima.Decisions.sentenceMax * Proxiima.Decisions.sentenceMaxChars ≤ Proxiima.Search.textMaxChars`

✓ **a transfer withholds before it commits** (axioms: none): A transfer withholds the sentences of a decision right after it moved the series, before it checks the roles and commits.

`List.idxOf Proxiima.OwnerAuthority.TransferStep.withholdSentences Proxiima.OwnerAuthority.transferOrder = List.idxOf Proxiima.OwnerAuthority.TransferStep.moveSeries Proxiima.OwnerAuthority.transferOrder + 1`

✓ **a deletion reads the given words under its locks** (axioms: none): A page reads what other spaces were given only once the originals are locked, and deletes nothing before it has read it. A share that commits first is seen, and one that comes later waits.

`List.takeWhile (fun x => decide (x ≠ Proxiima.Decisions.DeletionStep.clearWords)) Proxiima.Decisions.deletionOrder = [Proxiima.Decisions.DeletionStep.holdOwnerFence, Proxiima.Decisions.DeletionStep.lockOriginals, Proxiima.Decisions.DeletionStep.readGiven]`

✓ **no copy outlives a deletion** (axioms: `propext`): A deleted sentence is in no version of a decision of the person, a forgotten one included, and no search finds it.

`∀ (place : Proxiima.Decisions.WordsKeptIn), place ∈ Proxiima.Decisions.clearedWords`

✓ **a decision checks its turns under the fence** (axioms: none): A decision looks again whether its turns stand once it holds the fence, and before it writes a word. A deletion that committed first is seen, and one that comes later finds the decision.

`List.takeWhile (fun x => decide (x ≠ Proxiima.Decisions.DecideStep.writeSentences)) Proxiima.Decisions.decideOrder = [Proxiima.Decisions.DecideStep.readTurns, Proxiima.Decisions.DecideStep.holdOwnerFence, Proxiima.Decisions.DecideStep.holdTurns]`

✓ **the host is asked before the move** (axioms: none): The host is asked about a share that may happen, and before anything moves.

`List.takeWhile (fun x => decide (x ≠ Proxiima.OwnerAuthority.ShareStep.resolveDestinationEmbeddings)) Proxiima.OwnerAuthority.shareOrder = [Proxiima.OwnerAuthority.ShareStep.findOwnDecision, Proxiima.OwnerAuthority.ShareStep.authorizeDestination, Proxiima.OwnerAuthority.ShareStep.checkSentences, Proxiima.OwnerAuthority.ShareStep.applyVetoes]`

✓ **a share withholds before it gives** (axioms: none): A share blanks what is not named before it fills what is, both after the move and before the role is checked for the last time.

`List.dropWhile (fun x => decide (x ≠ Proxiima.OwnerAuthority.ShareStep.moveOrJoin)) Proxiima.OwnerAuthority.shareOrder = [Proxiima.OwnerAuthority.ShareStep.moveOrJoin, Proxiima.OwnerAuthority.ShareStep.withholdSentences, Proxiima.OwnerAuthority.ShareStep.giveNamed, Proxiima.OwnerAuthority.ShareStep.recheckCurrentRole]`

✓ **a correction leaves one series** (axioms: none): The private correction is erased in the transaction that appends it, so one decision is left and not two.

`Proxiima.Decisions.joinOrder.head? = some Proxiima.Decisions.JoinStep.appendVersion ∧ Proxiima.Decisions.joinOrder.getLast? = some Proxiima.Decisions.JoinStep.erasePrivateSeries`

✓ **a join keeps every sentence** (axioms: none): The private series is erased after its sentences belong to the group's new version, so none of them goes with it, and none is given before the group holds it.

`List.dropWhile (fun x => decide (x ≠ Proxiima.Decisions.JoinStep.rekeySentences)) Proxiima.Decisions.joinOrder = [Proxiima.Decisions.JoinStep.rekeySentences, Proxiima.Decisions.JoinStep.setSentences, Proxiima.Decisions.JoinStep.erasePrivateSeries]`

- Definition **closes**: `Char → Bool`

- Definition **word before**: `List Char → Proxiima.Decisions.WordBefore`

- Definition **end mark**: The mark that ends the text read so far, given last character first.

- Definition **starts item**: Whether the text starts as a list item: with a sign, or with a counter as "2.", "1:", "b)" or "(3)".

- Definition **text after**: `List Char → Proxiima.Decisions.TextAfter`

- Definition **ends**: `List Char → List Char → Bool`

- Definition **units**: Cut a turn into its units of quotation. `seen` is the text before it, last character first.

✓ **units flatten** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Nothing of the turn is lost or changed by cutting it.

`∀ (seen turn : List Char), (Causa.Decisions.units seen turn).flatten = turn`

- Definition **quote**: The stored quote: `n` units from unit `i` on.

✓ **a quote is whole units** (axioms: `propext`)

`∀ (us : List (List Char)) (i n : Nat), ∃ pre post, us = pre ++ Causa.Decisions.quote us i n ++ post`

✓ **a quote stands in its turn** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The stored words stand in the turn as one piece.

`∀ (seen turn : List Char) (i n : Nat), ∃ before after, turn = before ++ (Causa.Decisions.quote (Causa.Decisions.units seen turn) i n).flatten ++ after`

- Definition **proven after**: Whether a sentence is proven after `later` arrived one by one on top of `stored`. `proves` is the lookup over the turns stored so far.

✓ **arrival misses nothing** (axioms: `propext`): Whatever the order of arrival, a sentence is proven when a decision recorded after the last turn would have it proven.

`∀ {Turn : Type} (proves : List Turn → Bool) (stored later : List Turn), proves (stored ++ later) = true → Causa.Decisions.provenAfter proves stored later = true`

- Definition **join**: A private correction joins the group's decision. The version of the sharing call takes the sentence over (`JoinStep.rekeySentences`), and the version that noted it is erased.

- Definition **late proof**: The proof of a noted sentence once a turn is stored that stands to each call as `seen` says.

✓ **sharing first changes no proof** (axioms: none): A share before the turn is stored changes no proof. A turn the quoting session recorded itself proves nothing, also when another session of the person shared.

`∀ {Call : Type} (seen : Call → Proxiima.Decisions.Quoted) (sharing : Call) (sentence : Causa.Decisions.NotedSentence Call), Causa.Decisions.lateProof seen (Causa.Decisions.join sharing sentence) = Causa.Decisions.lateProof seen sentence`

**Writer**: When a writer did each step, in the order of `Proxiima.Decisions.proofOrder`.

- Premise **in order**: List.Pairwise (fun before after =\> stepAt before \< stepAt after) Proxiima.Decisions.proofOrder

✓ **one of two writers sees the other** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Of a decision and a turn written at the same time, the one that gets the lock second looks after the first committed, so no sentence is missed by both.

`∀ (decision turn : Causa.Decisions.Writer), decision.stepAt Proxiima.Decisions.ProofStep.commit < turn.stepAt Proxiima.Decisions.ProofStep.holdConversations ∨ turn.stepAt Proxiima.Decisions.ProofStep.commit < decision.stepAt Proxiima.Decisions.ProofStep.holdConversations → decision.stepAt Proxiima.Decisions.ProofStep.commit < turn.stepAt Proxiima.Decisions.ProofStep.lookForNotedSentences ∨ turn.stepAt Proxiima.Decisions.ProofStep.commit < decision.stepAt Proxiima.Decisions.ProofStep.lookForNotedSentences`

✓ **a write proves what it finds before it commits** (axioms: `propext`, `Classical.choice`, `Quot.sound`): What a write finds it proves before it commits, so nobody reads its turn beside a sentence it left `noted`.

`∀ (writer : Causa.Decisions.Writer), writer.stepAt Proxiima.Decisions.ProofStep.lookForNotedSentences < writer.stepAt Proxiima.Decisions.ProofStep.prove ∧ writer.stepAt Proxiima.Decisions.ProofStep.prove < writer.stepAt Proxiima.Decisions.ProofStep.commit`

✓ **a decision holds its conversations first** (axioms: none): A decision waits for its conversations while it holds no row a proof writes. A turn that proves a sentence the decision keeps holds the conversation and then waits for that row, and the two never wait for each other.

`List.idxOf Proxiima.Decisions.ProofLock.conversations Proxiima.Decisions.proofLockOrder < List.idxOf Proxiima.Decisions.ProofLock.listedRows Proxiima.Decisions.proofLockOrder`

- Definition **after meeting**: What an act leaves of the original. A proof gives it no words.

✓ **no word comes back in either order** (axioms: none): A deletion and an arriving turn leave no word of the sentence, whichever comes first.

`∀ (before : Proxiima.Decisions.Original), Causa.Decisions.afterMeeting Causa.Decisions.Meeting.arrival (Causa.Decisions.afterMeeting Causa.Decisions.Meeting.deletion before) = Proxiima.Decisions.Original.deleted ∧ Causa.Decisions.afterMeeting Causa.Decisions.Meeting.deletion (Causa.Decisions.afterMeeting Causa.Decisions.Meeting.arrival before) = Proxiima.Decisions.Original.deleted`

- Definition **item**: A sentence a reader gets, by its slot, or one the reader only gets counted.

- Definition **answers at**: The position of a question among the sentences the reader gets.

✓ **a withheld sentence moves no position** (axioms: `propext`): A withheld sentence changes no position, so the position never shows where one is missing.

`∀ {Slot : Type} [inst : DecidableEq Slot] (question : Slot) (before after : List (Causa.Decisions.Item Slot)), Causa.Decisions.answersAt question (before ++ none :: after) = Causa.Decisions.answersAt question (before ++ after)`

- Definition **next sentences**: The sentences the next version of a decision rests on: those of the version it follows, but the ones the write drops by name, and its new ones. What the writer may read of a sentence is no input.

✓ **no sentence is lost in silence** (axioms: `propext`, `Quot.sound`): A correction loses no sentence in silence: each one stays, or the write dropped it by name.

`∀ {Slot : Type} [inst : DecidableEq Slot] (before dropped new : List Slot) (sentence : Slot), sentence ∈ before → sentence ∈ Causa.Decisions.nextSentences before dropped new ∨ sentence ∈ dropped`

- Definition **place**: The place of a sentence in the order said: numbers compared from the first on, and a longer place stands behind its own beginning. A sentence stands by its time (`Proxiima.Decisions.placedBy`), its turn and where it starts there. One an agent noted has no turn, and its number in the call that notes it. An answer whose own place is not behind its question stands directly behind the question, by its own place. Nothing else of the version is an input, so no other sentence moves a place.

✓ **beginning first** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (place : List Nat) (n : Nat) (more : List Nat), place < place ++ n :: more`

✓ **an answer follows its question** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (time turn start : Nat) (question : List Nat), question < Causa.Decisions.place time turn start (some question)`

✓ **never before its own place** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (time turn start : Nat) (question : Option (List Nat)), [time, turn, start] ≤ Causa.Decisions.place time turn start question`

✓ **an earlier turn comes first** (axioms: `propext`, `Classical.choice`, `Quot.sound`): What stands in an earlier turn comes first, also among turns of one time, wherever in its turn it starts.

`∀ (time turn start later other byte : Nat) (question : Option (List Nat)), time < later ∨ time = later ∧ turn < other → Causa.Decisions.place time turn start none < Causa.Decisions.place later other byte question`

✓ **a turn reads in its own order** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Two sentences of one turn stand as the turn has them when they answer the same question or none. When only one of them answers a question and had to move behind it, that one can stand after a sentence the turn has later. In "Yes. Until five." from a turn before the question, only "Yes." answers it: the order is then "Until five.", the question, "Yes."

`∀ (time turn start later : Nat) (question : Option (List Nat)), start < later → Causa.Decisions.place time turn start question < Causa.Decisions.place time turn later question`

✓ **only answers stand between** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Every place between a question and an answer that had to move begins with the question's place, so it was moved behind that question too. A rule that puts the answer a fixed distance behind its question breaks this: a later sentence of the question's turn then stands between the two.

`∀ (time turn start : Nat) (question between : List Nat), ¬question < [time, turn, start] → question < between → between < Causa.Decisions.place time turn start (some question) → question <+: between`

- Definition **read of**: What a group reads of one version: the sentences it lists whose one row holds the words.

- Definition **in order**: The sentences a version lists, by the place each has from its write on (`place`, and the slot where two have one place).

✓ **in order sorted** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {Slot : Type} (place : Slot → Nat) (listed : List Slot), List.Pairwise (fun a b => place a ≤ place b) (Causa.Decisions.inOrder place listed)`

✓ **every read is in the order said** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Whoever reads a decision reads it in the order said, whatever the group has now and had before.

`∀ {Slot : Type} (place : Slot → Nat) (row : Slot → Proxiima.Decisions.Sentence) (listed : List Slot), List.Pairwise (fun a b => place a ≤ place b) (Causa.Decisions.readOf row (Causa.Decisions.inOrder place listed))`

- Definition **numbers**: The numbers a holder stores with the sentences it has. They follow from the places and are never an input.

✓ **a withheld sentence moves no number** (axioms: `propext`, `Classical.choice`, `Quot.sound`): What the group holds is the same without a withheld sentence, wherever that stands.

`∀ {Slot : Type} (place : Slot → Nat), (∀ (a b : Slot), place a = place b → a = b) → ∀ (row : Slot → Proxiima.Decisions.Sentence) (slot : Slot), row slot = Proxiima.Decisions.Sentence.blank → ∀ (listed : List Slot), Causa.Decisions.numbers place row (slot :: listed) = Causa.Decisions.numbers place row listed`

- Definition **standing**: What the rows of a group stand by when they are numbered again, in the order of the numbers they have. A row whose sayer was erased with the original has no place, and stands behind the last one before it that has one.

✓ **a row without a place keeps its order** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Nothing turns round when a row has no place any more: what the rows are sorted by rises along the numbers they have, and a sort leaves equals as they were.

`∀ (last : Nat) (numbered : List (Option Nat)), List.Pairwise (fun x1 x2 => x1 ≤ x2) (last :: List.filterMap id numbered) → List.Pairwise (fun x1 x2 => x1 ≤ x2) (last :: Causa.Decisions.standing last numbered)`

- Definition **blanked**: Blank the row of one sentence.

✓ **a sentence taken back is in no version** (axioms: `propext`): A version lists its sentences and copies none, so a sentence taken back is gone from every version at once.

`∀ {Slot : Type} [inst : DecidableEq Slot] (slot : Slot) (row : Slot → Proxiima.Decisions.Sentence) (version : List Slot), ¬slot ∈ Causa.Decisions.readOf (Causa.Decisions.blanked slot row) version`

- Definition **text is read**: Every search text says what the read of its decision shows.

- Definition **listing**: How `decision` stands to an act about `named` that blanks `slot`.

- Definition **withdraw**: Blank the row of `slot` for `named`, and make the texts anew that `Proxiima.Decisions.textFollows` names.

✓ **no search text keeps a blanked sentence** (axioms: `propext`): Whichever decision of a space an act is about, the search text of none keeps a sentence the act blanked. Making only the text of the named one anew does not hold this.

`∀ {Decision Slot : Type} [inst : DecidableEq Decision] [inst_1 : DecidableEq Slot] (space : Causa.Decisions.Space Decision Slot) (named : Decision) (slot : Slot), space.textIsRead → (Causa.Decisions.withdraw space named slot).textIsRead ∧ ∀ (decision : Decision), ¬slot ∈ (Causa.Decisions.withdraw space named slot).text decision`

- Definition **after**: The decision after one act.

- Definition **read**: What the holder reads.

✓ **a join gives nothing** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A correction that joins gives none of its sentences by that.

`∀ {Slot : Type} [inst : DecidableEq Slot] (kept : Causa.Decisions.Kept Slot) (new : List Slot) (slot : Slot), slot ∈ new → ¬slot ∈ (Causa.Decisions.after kept (Causa.Decisions.Act.join new)).read`

✓ **a take back is read no more** (axioms: `propext`, `Classical.choice`, `Quot.sound`): What is taken back is read no more.

`∀ {Slot : Type} [inst : DecidableEq Slot] (kept : Causa.Decisions.Kept Slot) (slot : Slot), ¬slot ∈ (Causa.Decisions.after kept (Causa.Decisions.Act.takeBack slot)).read`

✓ **a move from a person gives nothing** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A decision that leaves a person's space arrives with none of its sentences.

`∀ {Slot : Type} [inst : DecidableEq Slot] (kept : Causa.Decisions.Kept Slot), (Causa.Decisions.after kept (Causa.Decisions.Act.move Proxiima.OwnerAuthority.OwnerKind.personal)).read = []`

✓ **no act changes a place** (axioms: `propext`)

`∀ {Slot : Type} [inst : DecidableEq Slot] (kept : Causa.Decisions.Kept Slot) (acts : List (Causa.Decisions.Act Slot)), (List.foldl Causa.Decisions.after kept acts).place = kept.place`

✓ **no sequence changes the order said** (axioms: `propext`, `Classical.choice`, `Quot.sound`): After any sequence of acts, by whoever and however often, the holder reads in the order the sentences were written in.

`∀ {Slot : Type} [inst : DecidableEq Slot] (kept : Causa.Decisions.Kept Slot) (acts : List (Causa.Decisions.Act Slot)), List.Pairwise (fun a b => kept.place a ≤ kept.place b) (List.foldl Causa.Decisions.after kept acts).read`

Causa — Goal collaboration authority

**Goal audience grant**: An audience grant scoped to a Goal controller epoch.

- Premise **no owner administration**: toGrant.role.administer = false
- Premise **subject admitted**: Proxiima.GoalCollaboration.grantSubjectAdmitted (match toGrant.subject with \| Causa.Subject.person u =\> Proxiima.GoalCollaboration.GrantSubjectKind.person \| Causa.Subject.group o =\> Proxiima.GoalCollaboration.GrantSubjectKind.group) toGrant.role.manage = true

- Definition **in force**: The epoch and expiry premises of `Proxiima.GoalCollaboration.grantInForce`.

- Definition **goal route**: Capability resolution through the owner or a Goal's audience.

- Definition **goal publication read admitted**: Audience authorization to read a published Memory version.

- Definition **goal publication fork admitted**: Source consent to fork through a live publication for the exact readable admission.

- Definition **goal read admitted**: Authorization to read the Goal itself.

- Definition **goal edit admitted**: Authorization to edit a Goal under its current controller.

✓ **goal edit implies read** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Goal read authorization follows from edit authorization.

`∀ (s : Causa.OwnerState) (requester : Causa.User) (controller : Causa.GoalControllerEpoch) (grants : List Causa.GoalAudienceGrant) (goal : Causa.Goal) (generation now : Nat), Causa.goal_edit_admitted s requester controller grants goal generation now → Causa.goal_read_admitted s requester controller grants goal generation now`

- Definition **goal achieve admitted**: Authorization to achieve a Goal.

- Definition **goal work write admitted**: Authorization to write Memory through a Goal work binding.

- Definition **goal work read admitted**: Authorization to read Memory through a Goal work binding.

✓ **goal route is flattened** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Goal audience resolution agrees with `Causa.flattened` for grants in force.

`∀ (s : Causa.OwnerState) (owner : Causa.Owner) (goal : Causa.GoalControllerEpoch) (generation now : Nat) (grants : List Causa.GoalAudienceGrant), (∀ (g : Causa.GoalAudienceGrant), g ∈ grants → g.inForce goal generation now) → ∀ (requester : Causa.User) (c : Causa.Capability), Causa.goal_route s requester owner goal generation now grants c ↔ (Causa.flattened s owner (List.map (fun x => x.toGrant) grants)).gives requester c`

✓ **goal work write implies read** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (s : Causa.OwnerState) (requester : Causa.User) (binding : Causa.GoalWorkBinding) (grants : List Causa.GoalAudienceGrant) (goal : Causa.Goal) (controller_generation memory_generation now : Nat) (memory : Causa.Memory), Causa.goal_work_write_admitted s requester binding grants goal controller_generation memory_generation now memory → Causa.goal_work_read_admitted s requester binding grants goal controller_generation memory_generation now memory`

- Definition **fork admitted**: Authorization for an independent fork of a Memory version.

- Definition **fork source ancestor read admitted**: `Causa.User → Causa.Memory → Prop`

Causa — Pins

- Definition **derive pins**: Memory pin projection under `Proxiima.Edges.pinField`.

- Definition **goal reference target exists**: `Causa.Set Causa.Goal → Causa.GoalId → Prop`

- Definition **retained memory reference target exists**: `Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Prop`

- Definition **retained goal reference target exists**: `Causa.Set Causa.Goal → Causa.Set Causa.ErasedPinTarget → Causa.GoalId → Prop`

- Definition **retained origin target exists**: `Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Prop`

- Definition **resolve visible goal refs**: Read projection of Goal references under the requester's visibility.

✓ **unreadable goal reference resolves like a memory reference** (axioms: `propext`): Indistinguishability of unreadable Goal and Memory references after projection.

`∀ (readable : Causa.GoalId → Bool) (m n : Causa.Memory) (g : Causa.GoalId), Causa.memory_goal_refs m = [g] → Causa.memory_goal_refs n = [] → Causa.memory_refs n = Causa.memory_refs m ++ [g] → readable g = false → Causa.resolveVisibleGoalRefs readable m = Causa.resolveVisibleGoalRefs readable n`

✓ **local ancestor kinds respects scope** (axioms: `propext`): Every pin kind followed by a local ancestor walk is admitted by its edge scope.

`∀ (s : Proxiima.Edges.EdgeScope) (p : Proxiima.Edges.Provenance) (k : Proxiima.Edges.PinKind), k ∈ Proxiima.Edges.localAncestorKinds s p → Proxiima.Edges.edgeScopeIncludes s k = true`

✓ **local descendant kinds respects scope** (axioms: `propext`): Every pin kind followed by a local descendant walk is admitted by its edge scope.

`∀ (s : Proxiima.Edges.EdgeScope) (k : Proxiima.Edges.PinKind), k ∈ Proxiima.Edges.localDescendantKinds s → Proxiima.Edges.edgeScopeIncludes s k = true`

✓ **retracted ground only names named targets** (axioms: none): Retracted-grounds reporting names a target UUID only when `TargetProjection.named` admits it.

`∀ (t : Proxiima.Edges.TargetProjection), Proxiima.Edges.retractedGround t = Proxiima.Edges.RetractedGround.forgottenId → t.named = true`

✓ **retracted ground withholds erased and redacted** (axioms: none): Hard-erased targets are counted without identities, and redacted targets report nothing.

`Proxiima.Edges.retractedGround Proxiima.Edges.TargetProjection.erased = Proxiima.Edges.RetractedGround.erasedCount ∧ Proxiima.Edges.retractedGround Proxiima.Edges.TargetProjection.redacted = Proxiima.Edges.RetractedGround.none`

✓ **derived memory kind iff derived** (axioms: none): Only Abstractions and Perspectives are derived Memory kinds.

`∀ (k : Proxiima.Memory.EntityKind), Proxiima.Edges.derivedMemoryKind k = true ↔ k = Proxiima.Memory.EntityKind.Abstraction ∨ k = Proxiima.Memory.EntityKind.Perspective`

Causa — Goals

### Goal head moves

- Definition **goal text blank char**: Whitespace trimmed by the stored Goal text constraint.

- Definition **goal text nonblank**: Admissibility of a present Goal prompt.

**Goal**

- Premise **terminal close fact**: `Proxiima.Goals.GoalState.terminal`.
- Premise **text nonblank**: ∀ (s : Causa.Text), text = some s → Causa.GoalTextNonblank s

- Definition **goal handle**: `Causa.Goal → Causa.Handle`

- Definition **goal t**: `Causa.Goal → Causa.GoalId`

- Definition **goal id**: `Causa.Goal → Causa.GoalId`

- Definition **goal owner**: `Causa.Goal → Causa.Owner`

- Definition **goal state**: `Causa.Goal → Proxiima.Goals.GoalState`

- Definition **goal close fact t**: `Causa.Goal → Option Causa.MemoryId`

- Definition **goal assignment**: `Causa.Goal → Option Causa.MemoryId`

- Definition **goal dependencies**: `Causa.Goal → List Causa.GoalId`

- Definition **goal evidence**: `Causa.Goal → List Causa.MemoryId`

- Definition **goal motivated by**: `Causa.Goal → List Causa.MemoryId`

- Definition **goal write act t**: `Causa.Goal → Option Causa.MemoryId`

- Definition **goal motivations valid**: `Causa.Set Causa.Memory → Causa.Goal → Prop`

- Definition **perspective guidance valid**: `Causa.Set Causa.Memory → Causa.Set Causa.Goal → Causa.Memory → Prop`

- Definition **goal motivations retained valid**: `Causa.Set Causa.Memory → Causa.Set Causa.Goal → Causa.Set Causa.ErasedPinTarget → Causa.Goal → Prop`

- Definition **perspective guidance retained valid**: `Causa.Set Causa.Memory → Causa.Set Causa.Goal → Causa.Set Causa.ErasedPinTarget → Causa.Memory → Prop`

- Definition **erased targets disjoint goals**: `Causa.Set Causa.ErasedPinTarget → Causa.Set Causa.Goal → Prop`

- Definition **goal declared target ids**: The version identities contained in the Goal's declared pins, one list per field of `Causa.GoalPins`.

- Definition **goal id unique**: `Causa.Set Causa.Goal → Prop`

- Definition **forest child of**: `Causa.GoalForest → Causa.Handle → Causa.Handle → Prop`

- Definition **no open under closed**: The open ancestry invariant of a Goal forest.

- Definition **parents exist**: The parent existence invariant of a Goal forest.

- Definition **parent older**: The creation order invariant for parent and child series.

- Definition **born below clock**: The birth clock invariant of a Goal forest.

**Goal forest inv**

- Premise **no open under closed**: Causa.NoOpenUnderClosed F
- Premise **parents exist**: Causa.ParentsExist F
- Premise **parent older**: Causa.ParentOlder F
- Premise **born below clock**: Causa.BornBelowClock F

- Definition **no open child**: No sub-goal of the series blocks its close: `Proxiima.Goals.GoalState.isOpen`.

**Forest birth**: Creation of a Goal series.

- Premise **fresh**: F.state x = none
- Premise **state x**: F'.state x = some Proxiima.Goals.GoalState.Active
- Premise **parent x**: F'.parent x = parent
- Premise **born x**: F'.born x = F.clock
- Premise **clock**: F'.clock = F.clock + 1
- Premise **state eq**: ∀ (h : Causa.Handle), h ≠ x → F'.state h = F.state h
- Premise **parent eq**: ∀ (h : Causa.Handle), h ≠ x → F'.parent h = F.parent h
- Premise **born eq**: ∀ (h : Causa.Handle), h ≠ x → F'.born h = F.born h

**Forest relabel**: A state change on an existing Goal series.

- Premise **state old**: F.state x = some old
- Premise **state x**: F'.state x = some new
- Premise **state eq**: ∀ (h : Causa.Handle), h ≠ x → F'.state h = F.state h
- Premise **parent**: F'.parent = F.parent
- Premise **born**: F'.born = F.born
- Premise **clock**: F'.clock = F.clock

✓ **relabel is some** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old new : Proxiima.Goals.GoalState}, Causa.ForestRelabel F F' x old new → ∀ (h : Causa.Handle), (F'.state h).isSome = (F.state h).isSome`

✓ **relabel keeps shape** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The forest shape conditions preserved by relabeling.

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old new : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → Causa.ForestRelabel F F' x old new → Causa.ParentsExist F' ∧ Causa.ParentOlder F' ∧ Causa.BornBelowClock F'`

✓ **open relabel preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of forest validity by relabeling to an open state from an open state.

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old new : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → Causa.ForestRelabel F F' x old new → old.isOpen = true → new.isOpen = true → Causa.GoalForestInv F'`

✓ **closing relabel preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of forest validity by closing a series with no open child.

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old new : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → Causa.NoOpenChild F x → Causa.ForestRelabel F F' x old new → new.isOpen = false → Causa.GoalForestInv F'`

✓ **birth preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of forest validity by creating a root or a child of an open series.

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {parent : Option Causa.Handle}, Causa.GoalForestInv F → Causa.ForestBirth F F' x parent → (∀ (p : Causa.Handle), parent = some p → ∃ ps, F.state p = some ps ∧ ps.isOpen = true) → Causa.GoalForestInv F'`

✓ **live is open** (axioms: none)

`∀ {s : Proxiima.Goals.GoalState}, s = Proxiima.Goals.GoalState.Active ∨ s = Proxiima.Goals.GoalState.InProgress → s.isOpen = true`

✓ **set preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle}, Causa.GoalForestInv F → Causa.ForestBirth F F' x none → Causa.GoalForestInv F'`

✓ **decompose preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {p x : Causa.Handle} {ps : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → ps = Proxiima.Goals.GoalState.Active ∨ ps = Proxiima.Goals.GoalState.InProgress → F.state p = some ps → Causa.ForestBirth F F' x (some p) → Causa.GoalForestInv F'`

✓ **start preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle}, Causa.GoalForestInv F → Causa.ForestRelabel F F' x Proxiima.Goals.GoalState.Active Proxiima.Goals.GoalState.InProgress → Causa.GoalForestInv F'`

✓ **release preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle}, Causa.GoalForestInv F → Causa.ForestRelabel F F' x Proxiima.Goals.GoalState.InProgress Proxiima.Goals.GoalState.Active → Causa.GoalForestInv F'`

✓ **pause preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → old = Proxiima.Goals.GoalState.Active ∨ old = Proxiima.Goals.GoalState.InProgress → Causa.ForestRelabel F F' x old Proxiima.Goals.GoalState.Paused → Causa.GoalForestInv F'`

✓ **resume preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle}, Causa.GoalForestInv F → Causa.ForestRelabel F F' x Proxiima.Goals.GoalState.Paused Proxiima.Goals.GoalState.Active → Causa.GoalForestInv F'`

✓ **modify preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → old = Proxiima.Goals.GoalState.Active ∨ old = Proxiima.Goals.GoalState.InProgress → Causa.ForestRelabel F F' x old old → Causa.GoalForestInv F'`

✓ **achieve preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → Causa.NoOpenChild F x → Causa.ForestRelabel F F' x old Proxiima.Goals.GoalState.Achieved → Causa.GoalForestInv F'`

✓ **abandon preserves** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest} {x : Causa.Handle} {old : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → Causa.NoOpenChild F x → Causa.ForestRelabel F F' x old Proxiima.Goals.GoalState.Abandoned → Causa.GoalForestInv F'`

✓ **goal step preserves inv** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F F' : Causa.GoalForest}, Causa.GoalForestInv F → Causa.GoalStep F F' → Causa.GoalForestInv F'`

- Definition **empty forest**: `Causa.GoalForest`

✓ **empty forest inv** (axioms: none)

`Causa.GoalForestInv Causa.emptyForest`

✓ **reachable inv** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {F : Causa.GoalForest}, Causa.GoalForestReachable F → Causa.GoalForestInv F`

✓ **closed ancestor closes descendant** (axioms: none): Closure of all descendants of a closed Goal.

`∀ {F : Causa.GoalForest} {d a : Causa.Handle} {sa : Proxiima.Goals.GoalState}, Causa.GoalForestInv F → Causa.GoalDescends F d a → F.state a = some sa → sa.isOpen = false → ∃ sd, F.state d = some sd ∧ sd.isOpen = false`

✓ **descends born lt** (axioms: none)

`∀ {F : Causa.GoalForest} {d a : Causa.Handle}, Causa.GoalForestInv F → Causa.GoalDescends F d a → F.born a < F.born d`

✓ **goal tree acyclic** (axioms: none): Acyclicity of the Goal tree.

`∀ {F : Causa.GoalForest} {h : Causa.Handle}, Causa.GoalForestInv F → ¬Causa.GoalDescends F h h`

✓ **trans** (axioms: none)

`∀ {α : Type} {edge : α → α → Prop} {a b c : α}, Causa.Prerequisites.Reaches edge a b → Causa.Prerequisites.Reaches edge b c → Causa.Prerequisites.Reaches edge a c`

- Definition **with prerequisites**: The waits-on relation `edge` once the Goal `w` also waits on every series `declared` holds.

✓ **through declaration** (axioms: none): A path that may use the new edges either avoids them or runs to `w` and on from one declared series.

`∀ {α : Type} {edge : α → α → Prop} {w : α} {declared : α → Prop} {a b : α}, Causa.Prerequisites.Reaches (Causa.Prerequisites.withPrerequisites edge w declared) a b → Causa.Prerequisites.Reaches edge a b ∨ (a = w ∨ Causa.Prerequisites.Reaches edge a w) ∧ ∃ t, declared t ∧ (b = t ∨ Causa.Prerequisites.Reaches edge t b)`

✓ **admitted prerequisites close no cycle** (axioms: none): `Proxiima.Goals.prerequisiteRelationAdmitted` as a graph property. A declaration the cycle walk admits closes no cycle: when what Goals wait on is acyclic and no declared series is the waiter or reaches it, the relation with the waiter's new prerequisites stays acyclic.

`∀ {α : Type} {edge : α → α → Prop} {w : α} {declared : α → Prop}, (∀ (a : α), ¬Causa.Prerequisites.Reaches edge a a) → (∀ (t : α), declared t → t ≠ w ∧ ¬Causa.Prerequisites.Reaches edge t w) → ∀ (a : α), ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.withPrerequisites edge w declared) a a`

- Definition **depends on**: `a` depends on `d` when a path that starts with one of `a`'s prerequisites (`pre`) reaches `d` through what Goals wait on (`edge`): prerequisites and children. A path that starts with a child edge is not a dependency, so siblings may wait on each other.

✓ **admitted prerequisites depend on no descendant** (axioms: none): `Proxiima.Goals.prerequisiteRelationAdmitted` for dependencies. When no Goal depends on its own descendant (`below d a`), and nothing a declared series reaches is a descendant of the waiter `w` or of a Goal that already depends on `w`, no Goal depends on its own descendant once `w` also waits on the declared series: every new dependency runs through `w`'s new edges.

`∀ {α : Type} {edge pre below : α → α → Prop} {w : α} {declared : α → Prop}, (∀ (a d : α), Causa.Prerequisites.DependsOn edge pre a d → ¬below d a) → (∀ (a t d : α), a = w ∨ Causa.Prerequisites.DependsOn edge pre a w → declared t → d = t ∨ Causa.Prerequisites.Reaches edge t d → ¬below d a) → ∀ (a d : α), Causa.Prerequisites.DependsOn (Causa.Prerequisites.withPrerequisites edge w declared) (Causa.Prerequisites.withPrerequisites pre w declared) a d → ¬below d a`

✓ **mono** (axioms: none): A walk over fewer edges reaches no more: a history judge that counts only the waits its order forces to stand where a declaration read reaches only what the writer's walk there reached, so its refusal is the writer's (`Proxiima.Goals.prerequisiteRelationAdmitted`).

`∀ {α : Type} {fewer more : α → α → Prop}, (∀ (a b : α), fewer a b → more a b) → ∀ {a b : α}, Causa.Prerequisites.Reaches fewer a b → Causa.Prerequisites.Reaches more a b`

✓ **mono** (axioms: none): A dependency over fewer edges is one over more: a declaration such a judge refuses for a Goal depending on its own descendant was refused where it was walked.

`∀ {α : Type} {fewer more fewerPre morePre : α → α → Prop}, (∀ (a b : α), fewer a b → more a b) → (∀ (a b : α), fewerPre a b → morePre a b) → ∀ {a d : α}, Causa.Prerequisites.DependsOn fewer fewerPre a d → Causa.Prerequisites.DependsOn more morePre a d`

- Definition **waits on**: What Goals wait on: their prerequisites `pre` and their children `child`.

- Definition **drop list**: The prerequisites `pre` without the waiter `w`'s list; every child edge, `w`'s included, is in `child`.

✓ **waits on with prerequisites** (axioms: none): Declared prerequisites join what Goals wait on as they join the prerequisites.

`∀ {α : Type} {pre child : α → α → Prop} {w : α} {declared : α → Prop} {a b : α}, Causa.Prerequisites.waitsOn (Causa.Prerequisites.withPrerequisites pre w declared) child a b → Causa.Prerequisites.withPrerequisites (Causa.Prerequisites.waitsOn pre child) w declared a b`

✓ **first** (axioms: none): A path starts with an edge out of its source.

`∀ {α : Type} {edge : α → α → Prop} {a b : α}, Causa.Prerequisites.Reaches edge a b → ∃ c, edge a c`

✓ **revised prerequisites close no cycle** (axioms: none): An edit replaces its waiter's list and nothing else: `w`'s prerequisites are dropped, its children stay and the declared series are added. Walked against what stood with `w`'s children and without its old list, it keeps what Goals wait on acyclic, so every committed state does.

`∀ {α : Type} {pre child : α → α → Prop} {w : α} {declared : α → Prop}, (∀ (a : α), ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.waitsOn pre child) a a) → (∀ (t : α), declared t → t ≠ w ∧ ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.waitsOn (Causa.Prerequisites.dropList pre w) child) t w) → ∀ (a : α), ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.waitsOn (Causa.Prerequisites.withPrerequisites (Causa.Prerequisites.dropList pre w) w declared) child) a a`

✓ **revised prerequisites depend on no descendant** (axioms: none): An edit that keeps its waiter's children leaves no Goal depending on its own descendant (`below d a`) when its walk, against what stood with `w`'s children and without its old list, finds no descendant of `w` or of a Goal depending on `w` past a declared series.

`∀ {α : Type} {pre child below : α → α → Prop} {w : α} {declared : α → Prop}, (∀ (a d : α), Causa.Prerequisites.DependsOn (Causa.Prerequisites.waitsOn pre child) pre a d → ¬below d a) → (∀ (a t d : α), a = w ∨ Causa.Prerequisites.DependsOn (Causa.Prerequisites.waitsOn (Causa.Prerequisites.dropList pre w) child) (Causa.Prerequisites.dropList pre w) a w → declared t → d = t ∨ Causa.Prerequisites.Reaches (Causa.Prerequisites.waitsOn (Causa.Prerequisites.dropList pre w) child) t d → ¬below d a) → ∀ (a d : α), Causa.Prerequisites.DependsOn (Causa.Prerequisites.waitsOn (Causa.Prerequisites.withPrerequisites (Causa.Prerequisites.dropList pre w) w declared) child) (Causa.Prerequisites.withPrerequisites (Causa.Prerequisites.dropList pre w) w declared) a d → ¬below d a`

✓ **born child closes no cycle** (axioms: none): A Goal `k` born under `p` waits on nothing yet, so its parent's edge to it closes no cycle; its own list is then walked against what stands with that edge, through which every ancestor of `p` reaches `k`.

`∀ {α : Type} {edge : α → α → Prop} {p k : α} {declared : α → Prop}, (∀ (a : α), ¬Causa.Prerequisites.Reaches edge a a) → (p ≠ k ∧ ∀ (b : α), ¬edge k b) → (∀ (t : α), declared t → t ≠ k ∧ ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.withPrerequisites edge p fun x => x = k) t k) → ∀ (a : α), ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.withPrerequisites (Causa.Prerequisites.withPrerequisites edge p fun x => x = k) k declared) a a`

- Definition **held lists**: The prerequisites of the waits `held`.

- Definition **held children**: The child edges of the waits `held`.

- Definition **breaks heads**: The waits `held` break the rule every committed state keeps (`Proxiima.Goals.prerequisiteRelationAdmitted`): a cycle through prerequisites and children, or a Goal depending on its own descendant, which needs no cycle.

✓ **mono** (axioms: none): More waits break the rule wherever fewer do (`Causa.Prerequisites.Reaches.mono`, `Causa.Prerequisites.DependsOn.mono`).

`∀ {σ α : Type} {link : σ → Causa.Prerequisites.Wait α} {fewer more : σ → Prop}, (∀ (x : σ), fewer x → more x) → Causa.Prerequisites.BreaksHeads link fewer → Causa.Prerequisites.BreaksHeads link more`

✓ **descendant dependency needs no cycle** (axioms: none): A Goal depends on its own descendant with no cycle: `0` is the parent of `2` and waits on `1`, which waits on `2`.

`have held := fun x => x = Causa.Prerequisites.Wait.parent 0 2 ∨ x = Causa.Prerequisites.Wait.listed 0 1 ∨ x = Causa.Prerequisites.Wait.listed 1 2; Causa.Prerequisites.BreaksHeads id held ∧ ∀ (a : Nat), ¬Causa.Prerequisites.Reaches (Causa.Prerequisites.waitsOn (Causa.Prerequisites.heldLists id held) (Causa.Prerequisites.heldChildren id held)) a a`

- Definition **stood before**: The wait `x` stood in the state the commit at `t` found.

✓ **exists earliest** (axioms: `propext`): A nonempty list has an element whose `key` is least.

`∀ {σ : Type} (key : σ → Nat) (l : List σ), l ≠ [] → ∃ e, e ∈ l ∧ ∀ (x : σ), x ∈ l → key e ≤ key x`

✓ **earliest end is discarded** (axioms: `propext`): Among the ended waits still held, the one that ended first can be discarded: the waits the before-facts put before its end, never-ending ones included, all stood in the state that end found, which kept the rule, and fewer waits keep it too.

`∀ {σ : Type} (h : Causa.Prerequisites.Placed σ) {Bad : (σ → Prop) → Prop}, (∀ (S T : σ → Prop), (∀ (x : σ), S x → T x) → Bad S → Bad T) → (∀ (t : Nat), ¬Bad fun x => h.stoodBefore x t) → ∀ {before : σ → σ → Prop}, (∀ (x e : σ) (t : Nat), before x e → h.stop e = some t → h.start x < t) → ∀ (R : σ → Prop) (ends : List σ), ends ≠ [] → (∀ (x : σ), x ∈ ends → ∃ t, h.stop x = some t) → (∀ (x : σ) (t : Nat), R x → h.stop x = some t → x ∈ ends) → ∃ e, e ∈ ends ∧ ¬Bad fun x => R x ∧ before x e`

✓ **ended waits are discarded** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Whatever was discarded before, a history some order of commits wrote lets the judge discard every ended wait it still holds, for any rule that more waits break wherever fewer do.

`∀ {σ : Type} [inst : DecidableEq σ] (h : Causa.Prerequisites.Placed σ) {Bad : (σ → Prop) → Prop}, (∀ (S T : σ → Prop), (∀ (x : σ), S x → T x) → Bad S → Bad T) → (∀ (t : Nat), ¬Bad fun x => h.stoodBefore x t) → ∀ {before : σ → σ → Prop}, (∀ (x e : σ) (t : Nat), before x e → h.stop e = some t → h.start x < t) → ∀ (n : Nat) (ends : List σ) (R : σ → Prop), ends.length = n → (∀ (x : σ), x ∈ ends → ∃ t, h.stop x = some t) → (∀ (x : σ) (t : Nat), R x → h.stop x = some t → x ∈ ends) → Causa.Prerequisites.Discards Bad before R ends`

✓ **written history discards every end** (axioms: `propext`, `Classical.choice`, `Quot.sound`): `Proxiima.Goals.carriedHistory`: a carried history that some order of commits wrote, each commit finding a state that kept the heads rule (`Causa.Prerequisites.revised_prerequisites_close_no_cycle`, `Causa.Prerequisites.revised_prerequisites_depend_on_no_descendant`, `Causa.Prerequisites.born_child_closes_no_cycle`), is never refused by discarding ended waits one by one, given before-facts that hold in that order: a refusal proves that no such order leaves the rows, and a pass certifies no order.

`∀ {σ α : Type} [inst : DecidableEq σ] (link : σ → Causa.Prerequisites.Wait α) (h : Causa.Prerequisites.Placed σ), (∀ (t : Nat), ¬Causa.Prerequisites.BreaksHeads link fun x => h.stoodBefore x t) → ∀ (before : σ → σ → Prop), (∀ (x e : σ) (t : Nat), before x e → h.stop e = some t → h.start x < t) → ∀ (ends : List σ) (R : σ → Prop), (∀ (x : σ), x ∈ ends → ∃ t, h.stop x = some t) → (∀ (x : σ) (t : Nat), R x → h.stop x = some t → x ∈ ends) → Causa.Prerequisites.Discards (Causa.Prerequisites.BreaksHeads link) before R ends`

- Definition **owner perspectives**: The candidate pool for situated Self.

- Definition **cue touches**: The cue names the admission or one of its Memory pins, including read influence and fork lineage.

- Definition **situated self**: The owner's live, readable Perspective heads touched by the cue or matched by the question.

- Definition **retained goal assignment valid**: `Causa.Set Causa.Goal → Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Prop`

- Definition **retained goal evidence valid**: `Causa.Set Causa.Goal → Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Prop`

- Definition **retained goal terminal close fact valid**: `Causa.Set Causa.Goal → Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Prop`

- Definition **replay step**: The evidence in force after one more version.

- Definition **replay evidence**: The evidence a read of a version shows: the replay of its series up to it (`Proxiima.Goals.evidenceDeclaration`).

- Definition **persisted evidence**: What a version's row persists: the list its own request declared and nothing of the evidence in force.

- Definition **version of**: The version a change writes, as the rule states it.

✓ **lifecycle change neither drops nor copies evidence** (axioms: `propext`, `Quot.sound`): A lifecycle change neither drops nor copies evidence: its row holds no pin and the replay after it equals the replay before it.

`∀ {α : Type} [inst : DecidableEq α] (e : Proxiima.Goals.Event), Proxiima.Goals.mayDeclareEvidence e = false → ∀ (history : List (Causa.VersionEvidence α)) (declared : Option (List α)), (Causa.versionOf e (Causa.replayEvidence history) declared).declared = [] ∧ Causa.replayEvidence (history ++ [Causa.versionOf e (Causa.replayEvidence history) declared]) = Causa.replayEvidence history`

✓ **achieve appends completion evidence** (axioms: `propext`, `Quot.sound`): Achieve keeps every handle in force and puts its completion evidence after them.

`∀ {α : Type} [inst : DecidableEq α] (history : List (Causa.VersionEvidence α)) (declared : Option (List α)), ∃ added, Causa.replayEvidence (history ++ [Causa.versionOf Proxiima.Goals.Event.achieve (Causa.replayEvidence history) declared]) = Causa.replayEvidence history ++ added`

✓ **only supplied modify removes evidence** (axioms: `propext`, `Quot.sound`): Only a modify that supplies a list takes a handle out of an existing Goal's evidence.

`∀ {α : Type} [inst : DecidableEq α] (e : Proxiima.Goals.Event) (history : List (Causa.VersionEvidence α)) (declared : Option (List α)) (id : α), id ∈ Causa.replayEvidence history → ¬id ∈ Causa.replayEvidence (history ++ [Causa.versionOf e (Causa.replayEvidence history) declared]) → e ≠ Proxiima.Goals.Event.set ∧ e ≠ Proxiima.Goals.Event.decompose → e = Proxiima.Goals.Event.modify ∧ declared.isSome = true`

- Definition **stored row**: The row a change writes.

- Definition **decode row**: A row read back as a version, through `Proxiima.Goals.rowStatement` and nothing else.

✓ **decoded row replays as stated** (axioms: `propext`, `Quot.sound`): A later version's row, decoded alone, replays exactly as the change it records states.

`∀ {α : Type} [inst : DecidableEq α] (e : Proxiima.Goals.Event), e ≠ Proxiima.Goals.Event.set ∧ e ≠ Proxiima.Goals.Event.decompose → ∀ (inForce : List α) (declared : Option (List α)), Causa.replayStep inForce (Causa.decodeRow (Causa.storedRow e declared)) = Causa.replayStep inForce (Causa.versionOf e inForce declared)`

✓ **decoded first row replays as stated** (axioms: `propext`): A series' first row, decoded alone, replays exactly as the set or decompose it records states.

`∀ {α : Type} [inst : DecidableEq α] (e : Proxiima.Goals.Event), e = Proxiima.Goals.Event.set ∨ e = Proxiima.Goals.Event.decompose → ∀ (declared : Option (List α)), Causa.replayStep [] (Causa.decodeRow (Causa.storedRow e declared)) = Causa.replayStep [] (Causa.versionOf e [] declared)`

- Definition **chained**: Moves of one series in commit order chain: each names as prior the head the move before it left. The head row stays locked from the move to its commit (`Proxiima.Goals.headPortCalled`).

- Definition **kept head**: The head a host keeps after applying moves in the order it saw them.

✓ **chained append** (axioms: `propext`): Appending one move to a chained sequence keeps the chain exactly when the move names, as prior, the head a host keeps after the sequence: comparing a move's prior with the kept head orders it without a clock.

`∀ {α : Type} [inst : DecidableEq α] (head : Option α) (ms : List (Causa.HeadMoves.HeadMove α)) (m : Causa.HeadMoves.HeadMove α), Causa.HeadMoves.chained head (ms ++ [m]) = (Causa.HeadMoves.chained head ms && decide (m.prior = Causa.HeadMoves.keptHead head ms))`

✓ **swapped moves do not chain** (axioms: `propext`): Two moves of one series seen out of commit order do not chain, so a host sees the swap.

`∀ (a b c : Nat), a ≠ b → Causa.HeadMoves.chained (some a) [{ prior := some b, current := some c }, { prior := some a, current := some b }] = false`

Causa — Identity

- Definition **memory id**: Identifier of one Memory version.

- Definition **goal id**: `Type`

- Definition **handle**: Identifier of one series.

- Definition **blob id**: `Type`

- Definition **content id**: Identifier of a typed sidecar payload.

- Definition **cue**: The version identities admitted to a retrieval cue.

- Definition **writer attribution**: Proof representation of `Proxiima.Identity.WriterAttribution`.

- Definition **resolved owner**: The owner membership view used by authorization.

**Owner state**: Trusted owner resolution supplied by the host.

- Premise **personal resolves**: Resolution of the singleton under `Causa.Owner.ofUser`.

Causa — Memory

- Definition **memory kind**: The ledger vocabulary used by Memory proofs.

- Definition **pin target kind**: The entity kinds a pin target carries.

- Definition **pin target kind**: `Causa.MemoryKind → Causa.PinTargetKind`

- Definition **erased pin target t**: `Causa.ErasedPinTarget → Causa.MemoryId`

- Definition **erased pin target kind**: `Causa.ErasedPinTarget → Causa.PinTargetKind`

✓ **erased pin target ext** (axioms: none)

`∀ (e1 e2 : Causa.ErasedPinTarget), Causa.erased_pin_target_t e1 = Causa.erased_pin_target_t e2 → Causa.erased_pin_target_kind e1 = Causa.erased_pin_target_kind e2 → e1 = e2`

- Definition **erased pin target id unique**: `Causa.Set Causa.ErasedPinTarget → Prop`

- Definition **erased pin target kind compatible**: `Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Causa.PinTargetKind → Prop`

- Definition **recorded memory target kind**: `Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Causa.MemoryKind → Prop`

- Definition **recorded memory target exists**: `Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Prop`

- Definition **recorded goal target exists**: `Causa.Set Causa.ErasedPinTarget → Causa.GoalId → Prop`

- Definition **content id**: `Causa.Content → Causa.ContentId`

**Memory**: One admission in a Memory series.

- Premise **guided by only perspective**: Restriction of Goal guidance to Perspectives.
- Premise **fact origins empty**: Exclusion of grounding origins from Facts.
- Premise **blob kind admitted**: A cited version satisfies `Proxiima.Citations.citationAllowed`.

- Definition **memory handle**: `Causa.Memory → Causa.Handle`

- Definition **memory t**: `Causa.Memory → Causa.MemoryId`

- Definition **memory kind**: `Causa.Memory → Causa.MemoryKind`

- Definition **memory owner**: `Causa.Memory → Causa.Owner`

- Definition **memory origins**: `Causa.Memory → List Causa.MemoryId`

- Definition **memory refs**: `Causa.Memory → List Causa.MemoryId`

- Definition **memory goal refs**: `Causa.Memory → List Causa.GoalId`

- Definition **memory guided by**: `Causa.Memory → List Causa.GoalId`

- Definition **memory forked from**: `Causa.Memory → Option Causa.MemoryId`

- Definition **memory reads**: `Causa.Memory → List Causa.MemoryId`

- Definition **memory reference ids**: Memory references including the fork anchor.

- Definition **memory blob id**: `Causa.Memory → Option Causa.BlobId`

- Definition **memory tick**: `Causa.Memory → Causa.Instant`

- Definition **memory forgotten**: `Causa.Memory → Bool`

✓ **required head is the version displaced** (axioms: `propext`): A revision that requires the head displaces only the version it names, so its writer never replaces a version it did not see.

`∀ {Version : Type} [inst : DecidableEq Version] (named head : Version), Proxiima.Memory.revisionAction false true (decide (named = head)) = Proxiima.Memory.RevisionAction.appendVersion → named = head`

✓ **one revision of a required head appends** (axioms: `propext`): Of two revisions that require the same head one appends: its new version is the head the other meets under the lock.

`∀ {Version : Type} [inst : DecidableEq Version] (named appended : Version), appended ≠ named → Proxiima.Memory.revisionAction false true (decide (named = named)) = Proxiima.Memory.RevisionAction.appendVersion ∧ Proxiima.Memory.revisionAction false true (decide (named = appended)) = Proxiima.Memory.RevisionAction.refuseMovedHead`

- Definition **memory id unique**: Uniqueness of Memory version identities in a store.

- Definition **fork anchor aligned**: `Causa.Set Causa.Memory → Prop`

- Definition **fact**: `Type`

- Definition **memory head handle**: `Causa.MemoryHead → Causa.Handle`

- Definition **memory head kind**: `Causa.MemoryHead → Causa.MemoryKind`

- Definition **memory head owner**: `Causa.MemoryHead → Causa.Owner`

- Definition **memory head t**: `Causa.MemoryHead → Causa.MemoryId`

- Definition **memory head aligned**: Agreement of Memory versions with their series catalog.

- Definition **memory is head**: Whether the series catalog names this admission as its head.

- Definition **selects readable memory**: An exact read keeps its readable admission; a head read selects the newest readable admission of its series.

- Definition **forget**: Setting the forgotten mark on the Memory row.

- Definition **restore**: Clearing the mark of an admitted restore.

✓ **restore forget** (axioms: `propext`): Forget followed by an admitted restore recovers the original live Memory row.

`∀ (m : Causa.Memory), m.forgotten = false → ∀ (retired : Bool), Proxiima.ForgetRestore.restoreAdmission retired m.forget.forgotten = Except.ok Proxiima.ForgetRestore.RestoreAction.rebuild → m.forget.restore = m`

- Definition **forget in**: The Memory store after forgetting one admission.

✓ **forget in keeps row** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of the admission's identity, kind and owner through forgetting.

`∀ (memories : Causa.Set Causa.Memory) (id : Causa.MemoryId) (m : Causa.Memory), m ∈ memories → ∃ m', m' ∈ Causa.forgetIn memories id ∧ Causa.memory_t m' = Causa.memory_t m ∧ Causa.memory_kind m' = Causa.memory_kind m ∧ Causa.memory_owner m' = Causa.memory_owner m`

- Definition **pin exists**: Existence of a stored Memory pin target.

- Definition **pin kind is**: Kind lookup for a stored Memory pin target.

- Definition **pin kind fact or abstraction**: Admissible origin target kinds for an Abstraction.

✓ **pin kind is forget in** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of target kind across forgetting.

`∀ (memories : Causa.Set Causa.Memory) (forgotten id : Causa.MemoryId) (k : Causa.MemoryKind), Causa.pinKindIs memories id k → Causa.pinKindIs (Causa.forgetIn memories forgotten) id k`

- Definition **erased targets disjoint memories**: `Causa.Set Causa.ErasedPinTarget → Causa.Set Causa.Memory → Prop`

- Definition **recorded pin kind is**: `Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Causa.MemoryKind → Prop`

- Definition **recorded pin kind fact or abstraction**: `Causa.Set Causa.Memory → Causa.Set Causa.ErasedPinTarget → Causa.MemoryId → Prop`

**Retained origin kind valid**

- Premise **fact empty**: Causa.memory\_kind m = Proxiima.Memory.Kind.Fact → Causa.memory\_origins m = \[]
- Premise **abs fact or abs**: Causa.memory\_kind m = Proxiima.Memory.Kind.Abstraction → ∀ (id : Causa.MemoryId), id ∈ Causa.memory\_origins m → Causa.recordedPinKindFactOrAbstraction memories targets id
- Premise **persp abs or empty**: Causa.memory\_kind m = Proxiima.Memory.Kind.Perspective → Causa.memory\_origins m = \[] ∨ ∀ (id : Causa.MemoryId), id ∈ Causa.memory\_origins m → Causa.recordedPinKindIs memories targets id Proxiima.Memory.Kind.Abstraction

**Origin kind valid**

- Premise **fact empty**: Causa.memory\_kind m = Proxiima.Memory.Kind.Fact → Causa.memory\_origins m = \[]
- Premise **abs fact or abs**: Causa.memory\_kind m = Proxiima.Memory.Kind.Abstraction → ∀ (id : Causa.MemoryId), id ∈ Causa.memory\_origins m → Causa.pinKindFactOrAbstraction memories id
- Premise **persp abs or empty**: Causa.memory\_kind m = Proxiima.Memory.Kind.Perspective → Causa.memory\_origins m = \[] ∨ ∀ (id : Causa.MemoryId), id ∈ Causa.memory\_origins m → Causa.pinKindIs memories id Proxiima.Memory.Kind.Abstraction

Causa — Migrations

✓ **migration closed is terminal** (axioms: none): Once closed, a migration transaction stays closed whatever steps follow.

`∀ (answers : List Proxiima.Migrations.StepAnswer), List.foldl Proxiima.Migrations.transactionAfter Proxiima.Migrations.TransactionState.closed answers = Proxiima.Migrations.TransactionState.closed`

✓ **migration stays open iff no step refused** (axioms: `propext`): From its begin, a migration transaction is still open, and so may commit, exactly when none of its steps refused.

`∀ (answers : List Proxiima.Migrations.StepAnswer), List.foldl Proxiima.Migrations.transactionAfter Proxiima.Migrations.TransactionState.open answers = Proxiima.Migrations.TransactionState.open ↔ ¬Proxiima.Migrations.StepAnswer.refused ∈ answers`

## Object maintenance retry arithmetic

- Definition **purge retry delay**: Retry delay in whole units with a capped exponent and a configured ceiling.

✓ **purge retry delay saturates** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Additional failures past the exponent cap do not increase the delay.

`∀ (attempts base ceiling : Nat), Proxiima.ObjectMaintenance.purgeBackoffExponentMax ≤ attempts → Causa.purgeRetryDelay attempts base ceiling = Causa.purgeRetryDelay Proxiima.ObjectMaintenance.purgeBackoffExponentMax base ceiling`

- Definition **key**: The physical object a receipt claims: its mint's canonical key in its store.

- Definition **key set**: Keys, each once.

✓ **mem key set** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {key : Nat × Nat} {keys : List (Nat × Nat)}, key ∈ Causa.keySet keys ↔ key ∈ keys`

✓ **key set nodup** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (keys : List (Nat × Nat)), (Causa.keySet keys).Nodup`

- Definition **release**: The debts a removal owes, in one transaction: each object a leaving receipt claims, once, unless a receipt of any owner that stays claims it. `Proxiima.ObjectMaintenance.owesAtEnd` and `Proxiima.ObjectMaintenance.claims` say which keys a receipt owes and claims.

✓ **a survivor blocks the debt** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A receipt that stays, whoever holds it, keeps its object unowed.

`∀ (receipts : List Causa.Receipt) (leaves : Causa.Receipt → Bool) (survivor : Causa.Receipt), survivor ∈ receipts → leaves survivor = false → ¬survivor.key ∈ Causa.release receipts leaves`

✓ **the last release owes once** (axioms: `propext`, `Classical.choice`, `Quot.sound`): An object is owed exactly when its last claiming receipts leave, and once even when several leave together.

`∀ (receipts : List Causa.Receipt) (leaves : Causa.Receipt → Bool) (key : Nat × Nat), (Causa.release receipts leaves).Nodup ∧ (key ∈ Causa.release receipts leaves ↔ (∃ r, r ∈ receipts ∧ leaves r = true ∧ r.key = key) ∧ ∀ (s : Causa.Receipt), s ∈ receipts → leaves s = false → s.key ≠ key)`

- Definition **holds same file**: A completed receipt holding the same file as `p` in the same owner and store.

- Definition **propose reuse**: The proposal made from the receipts the store sees: the first held payload of the file, else its own object.

- Definition **settle reuse**: Settle `p` under the locks: a completed receipt is a replay and changes nothing; a mount needs a held payload with that mint; keeping its own object needs every held payload to be one the proposal saw fail. `none` is the refresh.

- Definition **complete**: Complete with the proposal in hand, and on a refresh with a fresh one.

- Definition **completion debt**: The debt a completion owes: its own object, once it mounted another payload.

✓ **settle keeps identity** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {held : List Causa.Receipt} {p done : Causa.Receipt} {proposal : Causa.ReuseProposal}, Causa.settleReuse held p proposal = some done → done.id = p.id ∧ done.owner = p.owner ∧ done.store = p.store ∧ done.blob = p.blob ∧ (done.mint = p.mint ∨ ∃ r, r ∈ held ∧ r.owner = p.owner ∧ r.store = p.store ∧ r.mint = done.mint)`

✓ **complete keeps identity** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (held : List Causa.Receipt) (p : Causa.Receipt) (proposal : Causa.ReuseProposal), have done := Causa.complete held p proposal; done.id = p.id ∧ done.owner = p.owner ∧ done.store = p.store ∧ done.blob = p.blob ∧ (done.mint = p.mint ∨ ∃ r, r ∈ held ∧ r.owner = p.owner ∧ r.store = p.store ∧ r.mint = done.mint)`

✓ **two completions share one mint** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Two pending uploads of one file by one owner into one store, with no payload yet, both proposing their own object: whichever completes first keeps its own, the second refreshes and mounts it. Both receipts remain, and they name one payload.

`∀ (p₁ p₂ : Causa.Receipt), p₂.owner = p₁.owner → p₂.store = p₁.store → p₂.blob = p₁.blob → p₁.completed = false → p₂.completed = false → have first := Causa.complete [] p₁ (Causa.ReuseProposal.own []); have second := Causa.complete [first] p₂ (Causa.ReuseProposal.own []); first.id = p₁.id ∧ second.id = p₂.id ∧ first.completed = true ∧ second.completed = true ∧ second.mint = first.mint`

✓ **a replayed completion changes nothing** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A completion replayed on a completed receipt writes nothing and owes nothing.

`∀ (held : List Causa.Receipt) (p : Causa.Receipt) (proposal : Causa.ReuseProposal), p.completed = true → Causa.complete held p proposal = p ∧ Causa.completionDebt p (Causa.complete held p proposal) = []`

✓ **reuse adds no owner** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A completion mounts only a payload a receipt of the same owner already holds in the same store: reuse adds no owner to an object.

`∀ (held : List Causa.Receipt) (p : Causa.Receipt) (proposal : Causa.ReuseProposal), (Causa.complete held p proposal).mint = p.mint ∨ ∃ r, r ∈ held ∧ r.owner = p.owner ∧ r.store = p.store ∧ r.mint = (Causa.complete held p proposal).mint`

✓ **reuse keeps charges** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Reuse keeps what quota counts: the receipt's id, owner, store and cited file are those of a completion with its own object.

`∀ (held : List Causa.Receipt) (p : Causa.Receipt) (proposal : Causa.ReuseProposal), have done := Causa.complete held p proposal; done.id = p.id ∧ done.owner = p.owner ∧ done.store = p.store ∧ done.blob = p.blob`

Causa — Operators

✓ **operator inputs are origin targets** (axioms: `propext`): Memory operators admit exactly the origin target kinds of their output layer.

`∀ (k : Proxiima.Memory.EntityKind), Proxiima.Memory.operatorAdmitsInput Proxiima.Memory.OperatorPhase.ToA k = decide (k ∈ (Proxiima.Edges.pinField Proxiima.Edges.PinField.origins).abstraction) ∧ Proxiima.Memory.operatorAdmitsInput Proxiima.Memory.OperatorPhase.AtoP k = decide (k ∈ (Proxiima.Edges.pinField Proxiima.Edges.PinField.origins).perspective)`

- Definition **input kind**: `Proxiima.Memory.OperatorPhase → Causa.MemoryKind → Prop`

- Definition **output memory kind**: `Proxiima.Memory.OperatorPhase → Causa.MemoryKind → Prop`

- Definition **output goal allowed**: `Proxiima.Memory.OperatorPhase → Prop`

**Invocation shape valid**

- Premise **inputs shape**: ∀ (m : Causa.Memory), m ∈ inv.inputs → Causa.OperatorPhase.inputKind inv.phase (Causa.memory\_kind m)
- Premise **output memories shape**: ∀ (m : Causa.Memory), m ∈ inv.outputMemories → Causa.OperatorPhase.outputMemoryKind inv.phase (Causa.memory\_kind m)
- Premise **output goals shape**: ∀ (g : Causa.Goal), g ∈ inv.outputGoals → Causa.OperatorPhase.outputGoalAllowed inv.phase

**Invocation provenance complete**: Input coverage by the provenance pins of an operator's outputs.

- Premise **memory inputs**: ∀ (out : Causa.Memory), out ∈ inv.outputMemories → ∀ (inp : Causa.Memory), inp ∈ inv.inputs → Causa.memory\_t inp ∈ Causa.memory\_origins out
- Premise **goal inputs**: ∀ (g : Causa.Goal), g ∈ inv.outputGoals → ∀ (inp : Causa.Memory), inp ∈ inv.inputs → Causa.memory\_t inp ∈ Causa.goal\_evidence g

✓ **operator memory output not fact** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (inv : Causa.OperatorInvocation) (m : Causa.Memory), Causa.InvocationShapeValid inv → m ∈ inv.outputMemories → Causa.memory_kind m ≠ Proxiima.Memory.Kind.Fact`

Causa — Owner

- Definition **access kind**: The memory kinds ranked by `Proxiima.OwnerAuthority.coveringCeiling`.

- Definition **goal access**: The Goal capability used by the proof lattice.

- Definition **meet**: The lower Goal capability.

- Definition **join**: The higher Goal capability.

**Role**: The capabilities supplied by a resolved membership.

- Premise **write le read**: write ≤ read

- Definition **may read**: `Causa.Role → Causa.AccessKind → Prop`

- Definition **may write**: `Causa.Role → Causa.AccessKind → Prop`

- Definition **reads goals**: The capability to read the owner's Goals.

- Definition **works goals**: The capability to work on the owner's Goals.

- Definition **administers**: The capability to administer an owner.

- Definition **manages**: The capability to change membership and roles.

✓ **works goals reads goals** (axioms: `propext`): Goal work includes Goal read access.

`∀ (x : Causa.Role), x.worksGoals → x.readsGoals`

- Definition **of preset**: The numerical proof projection of a ledger role preset.

- Definition **personal**: The role derived from personal ownership.

- Definition **viewer**: The memory viewer role.

- Definition **ingest**: The Fact ingest role.

- Definition **editor**: The memory editor role.

- Definition **admin**: The unrestricted group role.

- Definition **meet**: The intersection of capabilities used to cap inherited authority.

- Definition **join**: The union of capabilities used to combine membership paths.

✓ **meet capped** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Preservation of capability bounds under a role cap.

`∀ (x cap : Causa.Role), ((x.meet cap).worksGoals → cap.worksGoals) ∧ ((x.meet cap).administers → cap.administers) ∧ ((x.meet cap).manages → cap.manages)`

✓ **meet comm** (axioms: none): Commutativity of the Goal capability meet.

`∀ (x y : Causa.GoalAccess), x.meet y = y.meet x`

✓ **meet assoc** (axioms: none)

`∀ (x y z : Causa.GoalAccess), (x.meet y).meet z = x.meet (y.meet z)`

✓ **meet join distrib** (axioms: none)

`∀ (x y z : Causa.GoalAccess), x.meet (y.join z) = (x.meet y).join (x.meet z)`

✓ **ext** (axioms: none): Role equality determined by capability fields.

`∀ {x y : Causa.Role}, x.read = y.read → x.write = y.write → x.goals = y.goals → x.administer = y.administer → x.manage = y.manage → x = y`

✓ **meet comm** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (x y : Causa.Role), x.meet y = y.meet x`

✓ **meet assoc** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (x y z : Causa.Role), (x.meet y).meet z = x.meet (y.meet z)`

✓ **meet join distrib** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Distributivity of a role cap over a membership join.

`∀ (x y z : Causa.Role), x.meet (y.join z) = (x.meet y).join (x.meet z)`

- Definition **group**: The resolved group membership view.

- Definition **owner**: The group whose roles govern owner-scoped authorization.

- Definition **of user**: The group derived from a personal identity.

- Definition **is personal**: Recognition of a personal group.

- Definition **visible**: Visibility through owner membership.

- Definition **mount**: The membership of a subgroup under a role cap.

- Definition **union**: The combined membership of two groups.

- Definition **drop**: Membership removal for a single user.

Causa — Prelude

- Definition **set**: `Type → Type`

- Definition **instant**: The logical insertion-time coordinate.

- Definition **text**: Text carried by Memory and Goal admissions.

Causa — Principles

✓ **principle 1 fact has no origins** (axioms: none): Principle 1 — Facts are primitive observations.

`∀ (m : Causa.Memory), Causa.memory_kind m = Proxiima.Memory.Kind.Fact → Causa.memory_origins m = []`

✓ **principle 2 derivation goes up and grounds in facts** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Principle 2 — The layering and grounding of derived Memory.

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (m : Causa.Memory), m ∈ memories → Causa.GroundsInFact memories m ∧ (Causa.memory_kind m = Proxiima.Memory.Kind.Abstraction → ∀ (id : Causa.MemoryId), id ∈ Causa.memory_origins m → Causa.pinKindFactOrAbstraction memories id) ∧ (Causa.memory_kind m = Proxiima.Memory.Kind.Perspective → Causa.memory_origins m = [] ∨ ∀ (id : Causa.MemoryId), id ∈ Causa.memory_origins m → Causa.pinKindIs memories id Proxiima.Memory.Kind.Abstraction)`

✓ **principle access is one resolved role** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Principle 3 — Owner and audience access through one resolved role.

`∀ (s : Causa.OwnerState) (o : Causa.Owner) (gs : List Causa.Grant) (u : Causa.User) (c : Causa.Capability), (Causa.flattened s o gs).gives u c ↔ Causa.Group.gives o u c ∨ ∃ g, g ∈ gs ∧ g.gives s u c`

✓ **principle 4 the field fixes the kind** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Each relationship field fixes its target kind (`Proxiima.Edges.pinField`).

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (m : Causa.Memory), m ∈ memories → (∀ (id : Causa.MemoryId), id ∈ Causa.memory_reference_ids m → Causa.pinExists memories id) ∧ (∀ (g : Causa.Goal), g ∈ goals → ¬Causa.goal_t g ∈ Causa.memory_reference_ids m) ∧ ∀ (id : Causa.GoalId), id ∈ Causa.memory_goal_refs m → Causa.goalReferenceTargetExists goals id`

✓ **principle 5 no transition retargets a pin** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Principle 5 — Stability of pin targets through forgetting and erasure.

`(∀ (memories : Causa.Set Causa.Memory) (forgottenId : Causa.MemoryId) (m' : Causa.Memory), m' ∈ Causa.forgetIn memories forgottenId → ∃ m, m ∈ memories ∧ Causa.memory_t m' = Causa.memory_t m ∧ Causa.memory_handle m' = Causa.memory_handle m ∧ Causa.derivePins m' = Causa.derivePins m) ∧ ∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Memory) (memories' : Causa.Set Causa.Memory) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseMemoryTransition memories goals targets target memories' targets' → ∀ (m' : Causa.Memory), m' ∈ memories' → m' ∈ memories ∧ Causa.memory_t m' ≠ Causa.memory_t target`

✓ **principle 6 erasure leaves no dangling pin** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Principle 6 — Preservation of pin resolution through hard erasure.

`(∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Memory) (memories' : Causa.Set Causa.Memory) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseMemoryTransition memories goals targets target memories' targets' → ∀ (id : Causa.MemoryId), Causa.retainedMemoryReferenceTargetExists memories targets id → Causa.retainedMemoryReferenceTargetExists memories' targets' id) ∧ ∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (targets : Causa.Set Causa.ErasedPinTarget) (target : Causa.Goal) (memories' : Causa.Set Causa.Memory) (goals' : Causa.Set Causa.Goal) (targets' : Causa.Set Causa.ErasedPinTarget), Causa.HardEraseGoalTransition memories goals targets target memories' goals' targets' → ∀ (id : Causa.GoalId), Causa.retainedGoalReferenceTargetExists goals targets id → Causa.retainedGoalReferenceTargetExists goals' targets' id`

✓ **principle 7 a read pin never grounds** (axioms: none): Principle 7 — Read context is independent of grounding.

`∀ (memories : Causa.Set Causa.Memory) (m : Causa.Memory) (reads : List Causa.MemoryId), Causa.GroundsInFact memories m ↔ Causa.GroundsInFact memories { handle := m.handle, t := m.t, kind := m.kind, owner := m.owner, writer := m.writer, origins := m.origins, refs := m.refs, goal_refs := m.goal_refs, guided_by := m.guided_by, forked_from := m.forked_from, reads := reads, blob_id := m.blob_id, content_id := m.content_id, tick := m.tick, forgotten := m.forgotten, guided_by_only_perspective := ⋯, fact_origins_empty := ⋯, blob_kind_admitted := ⋯ }`

✓ **principle 8 a goal never grounds** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Principle 8 — Goal intent is outside Memory grounding.

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (m : Causa.Memory), m ∈ memories → (∀ (g : Causa.Goal), g ∈ goals → ¬Causa.goal_t g ∈ Causa.memory_origins m) ∧ (Causa.memory_kind m = Proxiima.Memory.Kind.Perspective → ∀ (id : Causa.GoalId), id ∈ Causa.memory_guided_by m → ¬id ∈ Causa.memory_origins m)`

✓ **principle 9 reflective goal observation grounds** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Principle 9 — A Goal observed in an admitted Fact resolves in Goal space without entering Memory origins, and any admitted derivation chained through that Fact grounds in Facts.

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (f : Causa.Memory) (goal_id : Causa.GoalId), goal_id ∈ Causa.memory_goal_refs f → ∀ (m : Causa.Memory), Causa.GroundsThroughFact memories f m → m ∈ memories ∧ (∃ g, g ∈ goals ∧ Causa.goal_t g = goal_id ∧ ∀ (n : Causa.Memory), n ∈ memories → ¬Causa.goal_t g ∈ Causa.memory_origins n) ∧ Causa.GroundsInFact memories m`

Causa — Provenance grounding

- Definition **grounding from**: The origins and references that contribute to `Proxiima.Edges.groundingFields`.

- Definition **pin from**: The stored pins subject to the graph's insertion order, including fork lineage.

- Definition **pin from in table**: `Causa.Set Causa.Memory → Causa.Memory → Causa.Memory → Prop`

**Memory graph valid**: Validity of the admitted Memory graph.

- Premise **memory id unique**: Causa.MemoryIdUnique memories
- Premise **goal id unique**: Causa.GoalIdUnique goals
- Premise **head aligned**: Causa.MemoryHeadAligned memories heads
- Premise **fork anchor aligned**: Causa.ForkAnchorAligned memories
- Premise **pin targets exist**: Target existence for the graph's typed pins.
- Premise **motivations valid**: ∀ (g : Causa.Goal), g ∈ goals → Causa.goal\_motivations\_valid memories g
- Premise **guidance valid**: ∀ (m : Causa.Memory), m ∈ memories → Causa.perspective\_guidance\_valid memories goals m
- Premise **origin kind**: ∀ (m : Causa.Memory), m ∈ memories → Causa.OriginKindValid memories m
- Premise **memory goal ids disjoint**: Memory and Goal version IDs are disjoint, per `Proxiima.Identity.admissionIdAvailable`.
- Premise **abstraction has origins**: The origin requirement for an Abstraction.
- Premise **derived provenance**: The provenance requirement for derived Memory.
- Premise **grounding support**: Stored support under `Proxiima.Edges.groundingFields`.
- Premise **pin time strict**: The insertion order of stored pin targets.

**Retained memory graph valid**: Validity of the retained Memory graph after hard erasure.

- Premise **memory id unique**: Causa.MemoryIdUnique memories
- Premise **goal id unique**: Causa.GoalIdUnique goals
- Premise **erased pin id unique**: Causa.ErasedPinTargetIdUnique targets
- Premise **head aligned**: Causa.MemoryHeadAligned memories heads
- Premise **fork anchor aligned**: Causa.ForkAnchorAligned memories
- Premise **pin targets exist**: ∀ (m : Causa.Memory), m ∈ memories → (∀ (id : Causa.MemoryId), id ∈ Causa.memory\_origins m → Causa.retainedOriginTargetExists memories targets id) ∧ (∀ (id : Causa.MemoryId), id ∈ Causa.memory\_refs m → Causa.retainedMemoryReferenceTargetExists memories targets id) ∧ (∀ (id : Causa.MemoryId), Causa.memory\_forked\_from m = some id → Causa.retainedMemoryReferenceTargetExists memories targets id) ∧ ∀ (id : Causa.GoalId), id ∈ Causa.memory\_goal\_refs m → Causa.retainedGoalReferenceTargetExists goals targets id
- Premise **motivations valid**: ∀ (g : Causa.Goal), g ∈ goals → Causa.goal\_motivations\_retained\_valid memories goals targets g
- Premise **guidance valid**: ∀ (m : Causa.Memory), m ∈ memories → Causa.perspective\_guidance\_retained\_valid memories goals targets m
- Premise **origin kind**: ∀ (m : Causa.Memory), m ∈ memories → Causa.RetainedOriginKindValid memories targets m
- Premise **memory goal ids disjoint**: Retained Memory and Goal version IDs are disjoint, per `Proxiima.Identity.admissionIdAvailable`.
- Premise **erased memory disjoint**: Causa.ErasedTargetsDisjointMemories targets memories
- Premise **erased goal disjoint**: Causa.ErasedTargetsDisjointGoals targets goals
- Premise **abstraction has origins**: The origin requirement for a retained Abstraction.
- Premise **derived provenance**: The provenance requirement for retained derived Memory.
- Premise **pin time strict**: The insertion order of retained stored pin targets.

**Retained committed store valid**: Validity of the retained Memory graph and its Goal pins.

- Premise **graph**: Causa.RetainedMemoryGraphValid memories goals heads targets
- Premise **assignments**: Causa.RetainedGoalAssignmentValid goals memories targets
- Premise **evidence**: Causa.RetainedGoalEvidenceValid goals memories targets
- Premise **terminal close**: Causa.RetainedGoalTerminalCloseFactValid goals memories targets

✓ **grounding wf** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → WellFounded fun lo hi => Causa.pinFromInTable memories hi lo`

✓ **grounds through fact mem** (axioms: none): Any grounding chain through a specific admitted Fact stays in `memories`.

`∀ (memories : Causa.Set Causa.Memory) (leaf m : Causa.Memory), Causa.GroundsThroughFact memories leaf m → leaf ∈ memories ∧ m ∈ memories`

✓ **grounds through fact grounds in fact** (axioms: none): Any grounding chain through a specific admitted Fact establishes `Causa.GroundsInFact`.

`∀ (memories : Causa.Set Causa.Memory) (leaf m : Causa.Memory), Causa.GroundsThroughFact memories leaf m → Causa.GroundsInFact memories m`

✓ **memory grounds in facts** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (m : Causa.Memory), m ∈ memories → Causa.GroundsInFact memories m`

✓ **perspective has provenance** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (m : Causa.Memory), m ∈ memories → Causa.memory_kind m = Proxiima.Memory.Kind.Perspective → Causa.memory_origins m ≠ [] ∨ Causa.memory_refs m ≠ []`

✓ **guidance does not ground** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (memories : Causa.Set Causa.Memory) (goals : Causa.Set Causa.Goal) (heads : Causa.Set Causa.MemoryHead), Causa.MemoryGraphValid memories goals heads → ∀ (p : Causa.Memory), p ∈ memories → Causa.memory_kind p = Proxiima.Memory.Kind.Perspective → ∀ (goal_id : Causa.GoalId), goal_id ∈ Causa.memory_guided_by p → ¬goal_id ∈ Causa.memory_origins p`

Causa — Schema evolution

### The issue's series, and the placements the decision separates

### Carrying instead of refusing

### The evidence pins of #847, and the pin lists the decision separates

#### Copying the mark instead of deriving it

- Definition **memory migration pins**: Exact targets of each Memory pin field, including context-only fields.

- Definition **goal migration pins**: Exact targets of each Goal pin field.

**Schema migration witness**: A declared conversion and the premises for validity of its retained graph.

- Premise **source memory coverage**: Every source Memory has a mapped target admission, independently of the erase witnesses.
- Premise **source goal coverage**: ∀ (old : Causa.Goal), old ∈ oldGoals → ∃ new, new ∈ newGoals ∧ goalMap old new
- Premise **target memory declaration**: ∀ (new : Causa.Memory), new ∈ newMemories → ∃ old, old ∈ oldMemories ∧ memoryMap old new
- Premise **target goal declaration**: ∀ (new : Causa.Goal), new ∈ newGoals → ∃ old, old ∈ oldGoals ∧ goalMap old new
- Premise **mapped memory owner**: ∀ (old new : Causa.Memory), memoryMap old new → Causa.memory\_owner old = Causa.memory\_owner new
- Premise **mapped goal owner**: ∀ (old new : Causa.Goal), goalMap old new → Causa.goal\_owner old = Causa.goal\_owner new
- Premise **memory pins avoid removed**: Surviving Memory pins avoid the identities removed at cutover.
- Premise **goal pins avoid removed**: Surviving Goal pins avoid the identities removed at cutover.
- Premise **retained read targets exist**: Read context resolves to a retained Memory target without adding grounding.
- Premise **new memory id unique**: Causa.MemoryIdUnique newMemories
- Premise **new goal id unique**: Causa.GoalIdUnique newGoals
- Premise **retained target id unique**: Causa.ErasedPinTargetIdUnique retainedTargets
- Premise **new head aligned**: Causa.MemoryHeadAligned newMemories newHeads
- Premise **new fork anchor aligned**: Causa.ForkAnchorAligned newMemories
- Premise **retained pin targets exist**: ∀ (m : Causa.Memory), m ∈ newMemories → (∀ (id : Causa.MemoryId), id ∈ Causa.memory\_origins m → Causa.retainedOriginTargetExists newMemories retainedTargets id) ∧ (∀ (id : Causa.MemoryId), id ∈ Causa.memory\_refs m → Causa.retainedMemoryReferenceTargetExists newMemories retainedTargets id) ∧ (∀ (id : Causa.MemoryId), Causa.memory\_forked\_from m = some id → Causa.retainedMemoryReferenceTargetExists newMemories retainedTargets id) ∧ ∀ (id : Causa.GoalId), id ∈ Causa.memory\_goal\_refs m → Causa.retainedGoalReferenceTargetExists newGoals retainedTargets id
- Premise **retained motivations valid**: ∀ (g : Causa.Goal), g ∈ newGoals → Causa.goal\_motivations\_retained\_valid newMemories newGoals retainedTargets g
- Premise **retained guidance valid**: ∀ (m : Causa.Memory), m ∈ newMemories → Causa.perspective\_guidance\_retained\_valid newMemories newGoals retainedTargets m
- Premise **retained origin kind**: ∀ (m : Causa.Memory), m ∈ newMemories → Causa.RetainedOriginKindValid newMemories retainedTargets m
- Premise **memory goal ids disjoint**: ∀ (m : Causa.Memory) (g : Causa.Goal), m ∈ newMemories → g ∈ newGoals → Causa.memory\_t m ≠ Causa.goal\_t g
- Premise **erased memory disjoint**: Causa.ErasedTargetsDisjointMemories retainedTargets newMemories
- Premise **erased goal disjoint**: Causa.ErasedTargetsDisjointGoals retainedTargets newGoals
- Premise **abstraction has origins**: ∀ (m : Causa.Memory), m ∈ newMemories → Causa.memory\_kind m = Proxiima.Memory.Kind.Abstraction → Causa.memory\_origins m ≠ \[]
- Premise **derived provenance**: ∀ (m : Causa.Memory), m ∈ newMemories → Causa.memory\_kind m ≠ Proxiima.Memory.Kind.Fact → Causa.memory\_origins m ≠ \[] ∨ Causa.memory\_refs m ≠ \[]
- Premise **pin time strict**: ∀ (m target : Causa.Memory), m ∈ newMemories → target ∈ newMemories → Causa.pinFrom m target → Causa.memory\_tick target \< Causa.memory\_tick m
- Premise **assignments valid**: Causa.RetainedGoalAssignmentValid newGoals newMemories retainedTargets
- Premise **evidence valid**: Evidence in the retained graph resolves locally.
- Premise **terminal close valid**: Causa.RetainedGoalTerminalCloseFactValid newGoals newMemories retainedTargets
- Premise **retained dependency targets exist**: Dependencies resolve to retained Goal identities.
- Premise **retained write act targets exist**: Write acts resolve to retained Memory identities.

- Definition **pin target exists**: A pin resolves to an admission or erase witness in its own identity space.

✓ **schema migration pins resolve** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Every Memory and Goal pin in the retained migration graph resolves in its identity space and avoids removed identities.

`∀ (migration : Causa.SchemaMigrationWitness), (∀ (m : Causa.Memory), m ∈ migration.newMemories → ∀ (role : Proxiima.Edges.PinField) (id : Causa.Id), id ∈ (Causa.memoryMigrationPins m role).ids → migration.pinTargetExists id (Causa.memoryMigrationPins m role).target ∧ ¬id ∈ migration.removedIdentities (Causa.memoryMigrationPins m role).target) ∧ ∀ (g : Causa.Goal), g ∈ migration.newGoals → ∀ (role : Proxiima.SchemaEvolution.GoalPinRole) (id : Causa.Id), id ∈ (Causa.goalMigrationPins g role).ids → migration.pinTargetExists id (Causa.goalMigrationPins g role).target ∧ ¬id ∈ migration.removedIdentities (Causa.goalMigrationPins g role).target`

✓ **schema migration validates retained store** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ (migration : Causa.SchemaMigrationWitness), Causa.RetainedCommittedStoreValid migration.newMemories migration.newGoals migration.newHeads migration.retainedTargets`

✓ **goal series checked with the mapping** (axioms: `propext`): The Goal series check is one of the plan's mapping checks, made before a row is written.

`Proxiima.SchemaEvolution.MappingCheck.goalSeriesWholeInOrder ∈ Proxiima.SchemaEvolution.mappingChecks`

- Definition **placed in**: The versions a plan places in one target series, in replay order.

- Definition **holds whole series**: A target series holds one source series whole and in order: its versions are that series' versions, each once, first to last.

- Definition **admits goal placement**: `Proxiima.SchemaEvolution.MappingCheck.goalSeriesWholeInOrder`: a cutover is admitted only when every target series it writes holds one source series whole and in order. A series may move, and it may be copied whole into several successors; its versions may not part, mix with another series' or change places.

- Definition **kept row**: The row a placed version keeps: its source version's statement and declared list.

- Definition **evolved series**: The rows a read replays for a target series after the cutover.

- Definition **read at**: The evidence a read shows at the version in position `k` of a target series (`replayEvidence` up to it).

✓ **filter map get elem? range** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {α : Type} (l : List α), List.filterMap (fun i => l[i]?) (List.range l.length) = l`

✓ **admitted placement keeps the series** (axioms: `propext`, `Classical.choice`, `Quot.sound`): An admitted cutover leaves each target series equal, row for row and in order, to the source series of each version in it, and each version at the position it had.

`∀ {α : Type} (sources : Nat → List (Causa.VersionEvidence α)) (plan : List Causa.PlacedVersion), Causa.admitsGoalPlacement (fun s => (sources s).length) plan = true → ∀ (p : Causa.PlacedVersion), p ∈ plan → Causa.evolvedSeries sources plan p.series = sources p.fromSeries ∧ (Causa.placedIn plan p.series)[p.version]? = some p`

✓ **admitted placement keeps every read** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The decision: after an admitted cutover a read of any version shows the evidence a read of its source version showed.

`∀ {α : Type} [inst : DecidableEq α] (sources : Nat → List (Causa.VersionEvidence α)) (plan : List Causa.PlacedVersion), Causa.admitsGoalPlacement (fun s => (sources s).length) plan = true → ∀ (p : Causa.PlacedVersion), p ∈ plan → Causa.readAt sources plan p.series p.version = Causa.replayEvidence (List.take (p.version + 1) (sources p.fromSeries))`

✓ **goal evidence checked with the mapping** (axioms: `propext`): The evidence check is one of the plan's mapping checks, made before a row is written.

`Proxiima.SchemaEvolution.MappingCheck.goalEvidenceGoesWithItsMemory ∈ Proxiima.SchemaEvolution.mappingChecks`

- Definition **keeps id**: Whether a memory keeps its id through the cutover. `successors p` is where the memory `p` is afterwards: `[p]` for a memory the transaction does not move, its mapped targets for one it does. A memory whose targets do not hold its own id retires that id.

- Definition **kept pin**: Whether a pin of a target list is one its source holds and whose memory keeps its id.

- Definition **admits evidence pins**: `Proxiima.SchemaEvolution.MappingCheck.goalEvidenceGoesWithItsMemory`: a pin goes only with its memory. The pins of a version whose memories keep their id stay, as often as and in the order the source names them; every pin the target holds is where a memory its source pinned is afterwards; and every other pin is named once, as every Goal write names each pin. So a pin may be left out or re-pointed only when its memory's id retires, a version gains no evidence its source did not declare, and two pins whose memories merge become one. A pin the stored source already names twice stays twice, so such a version can still evolve.

- Definition **follows**: An evidence list follows another through a cutover: it keeps every handle whose memory keeps its id, and each of its handles is where a memory of the other is afterwards.

✓ **admitted pins follow** (axioms: `propext`, `Quot.sound`): An admitted pin list follows its source's.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (source target : List α), Causa.admitsEvidencePins successors source target = true → Causa.Follows successors source target`

✓ **an admitted list names each pin once** (axioms: `propext`, `Quot.sound`): Where the source names each pin once, an admitted list does too, so no read lists a handle twice because two pins were re-pointed to one memory.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (source target : List α), source.Nodup → Causa.admitsEvidencePins successors source target = true → target.Nodup`

✓ **untouched pins stay as they are** (axioms: `propext`, `Quot.sound`): Pins never change unless a memory does: where every memory a version pins keeps its place, the admitted pin list is the source's.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (source target : List α), (∀ (p : α), p ∈ source → successors p = [p]) → Causa.admitsEvidencePins successors source target = true → target = source`

✓ **a row without pins gains none** (axioms: `propext`, `Quot.sound`): A version that declares no evidence is given none.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (target : List α), Causa.admitsEvidencePins successors [] target = true → target = []`

- Definition **evolved version**: The version a cutover writes: its source's statement, and the pins the plan supplies.

- Definition **evolved rows**: The rows a read replays for a series after the cutover, given the pin list the plan supplies for each version.

- Definition **admits evidence plan**: The check over one series: a pin list for every version, each admitted against its source's.

✓ **mem appended** (axioms: `propext`)

`∀ {α : Type} [inst : DecidableEq α] (inForce declared : List α) (x : α), x ∈ inForce ++ List.filter (fun id => !inForce.contains id) declared ↔ x ∈ inForce ∨ x ∈ declared`

✓ **follows one more version** (axioms: `propext`): One more version keeps the relation: the evidence in force follows, whichever statement the version makes.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (statement : Proxiima.Goals.EvidenceStatement) {inForce inForce' declared declared' : List α}, Causa.Follows successors inForce inForce' → Causa.Follows successors declared declared' → Causa.Follows successors (Causa.replayStep inForce { statement := statement, declared := declared }) (Causa.replayStep inForce' { statement := statement, declared := declared' })`

✓ **follows replay** (axioms: `propext`, `Classical.choice`, `Quot.sound`)

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (rows : List (Causa.VersionEvidence α)) (pins : List (List α)) (inForce inForce' : List α), Causa.Follows successors inForce inForce' → rows.length = pins.length → (List.zipWith (fun v p => Causa.admitsEvidencePins successors v.declared p) rows pins).all id = true → ∀ (k : Nat), Causa.Follows successors (List.foldl Causa.replayStep inForce (List.take k rows)) (List.foldl Causa.replayStep inForce' (List.take k (Causa.evolvedRows rows pins)))`

✓ **admitted pins keep every read** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The decision: after an admitted cutover a read of any version follows the read of its source version. It shows every handle whose memory keeps its id, and each handle it shows is where a memory of the earlier read is afterwards.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (rows : List (Causa.VersionEvidence α)) (pins : List (List α)), Causa.admitsEvidencePlan successors rows pins = true → ∀ (k : Nat), Causa.Follows successors (Causa.replayEvidence (List.take k rows)) (Causa.replayEvidence (List.take k (Causa.evolvedRows rows pins)))`

✓ **evolved version declared** (axioms: none)

`∀ {α : Type} (v : Causa.VersionEvidence α), Causa.evolvedVersion v v.declared = v`

✓ **an untouched series keeps its rows** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A series none of whose evidence memories the evolution touches keeps its rows, so every read of it is the read before the cutover.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (rows : List (Causa.VersionEvidence α)) (pins : List (List α)), (∀ (v : Causa.VersionEvidence α), v ∈ rows → ∀ (p : α), p ∈ v.declared → successors p = [p]) → Causa.admitsEvidencePlan successors rows pins = true → Causa.evolvedRows rows pins = rows`

- Definition **evolved stored row**: The row a cutover stores for a version: the Achieved state of its source, the pins the plan supplies, and the cleared mark. The mark is the source's, and is also set where a row that revised keeps no pin, so that it still revises: a row is silent only if its source was.

- Definition **evolved stored rows**: The rows a cutover stores for a series.

✓ **evolved row keeps its statement** (axioms: `propext`): The stored row reads back with its source's statement (`Proxiima.Goals.rowStatement`), whatever became of its pins.

`∀ {α : Type} (r : Causa.StoredRow α) (pins : List α), (r.list = [] → pins = []) → Causa.decodeRow (Causa.evolvedStoredRow r pins) = Causa.evolvedVersion (Causa.decodeRow r) pins`

✓ **decoded evolved rows** (axioms: `propext`, `Quot.sound`)

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (rows : List (Causa.StoredRow α)) (pins : List (List α)), (List.zipWith (fun v p => Causa.admitsEvidencePins successors v.declared p) (List.map Causa.decodeRow rows) pins).all id = true → List.map Causa.decodeRow (Causa.evolvedStoredRows rows pins) = Causa.evolvedRows (List.map Causa.decodeRow rows) pins`

✓ **admitted cutover reads follow the memories** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The decision on the stored rows: after an admitted cutover, a read of any version, decoded from the rows the cutover stores, follows the read of its source version.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (rows : List (Causa.StoredRow α)) (pins : List (List α)), Causa.admitsEvidencePlan successors (List.map Causa.decodeRow rows) pins = true → ∀ (k : Nat), Causa.Follows successors (Causa.replayEvidence (List.take k (List.map Causa.decodeRow rows))) (Causa.replayEvidence (List.take k (List.map Causa.decodeRow (Causa.evolvedStoredRows rows pins))))`

✓ **admitted cutover keeps every read along the memories** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Both checks together: after a cutover that `admitsGoalPlacement` and `admitsEvidencePins` admit, a read of any placed version follows the read of its source version, along the memories.

`∀ {α : Type} [inst : DecidableEq α] (successors : α → List α) (sources : Nat → List (Causa.VersionEvidence α)) (plan : List Causa.PlacedVersion) (pinsOf : Causa.PlacedVersion → List α), Causa.admitsGoalPlacement (fun s => (sources s).length) plan = true → ∀ (p : Causa.PlacedVersion), p ∈ plan → Causa.admitsEvidencePlan successors (sources p.fromSeries) (List.map pinsOf (Causa.placedIn plan p.series)) = true → Causa.Follows successors (Causa.replayEvidence (List.take (p.version + 1) (sources p.fromSeries))) (Causa.replayEvidence (List.take (p.version + 1) (Causa.evolvedRows (Causa.evolvedSeries sources plan p.series) (List.map pinsOf (Causa.placedIn plan p.series)))))`

- Definition **set then start**: The issue's series: a set that declares evidence 1, then a start.

- Definition **set then pause**: A second Goal: a set that declares evidence 2, then a pause.

- Definition **sources**: Source series 0 and 1.

- Definition **lengths**: `Nat → Nat`

- Definition **parted versions**: `MigrationSeries::New` for each version: the set in series 10, the start in series 11.

- Definition **moved whole**: Both versions into one fresh series.

- Definition **split whole**: The series copied whole into two successor series.

- Definition **changed places**: One series, the start before the set.

- Definition **mixed series**: Two Goals' versions in one series.

✓ **the started goal reads its evidence** (axioms: none): Before the cutover a read of the started Goal shows the evidence its set declared.

`Causa.replayEvidence Causa.SplitSeries.setThenStart = [1]`

✓ **parted versions read no evidence** (axioms: `propext`, `Classical.choice`): The hole: with its versions parted, the start is the head of its own series and reads no evidence.

`Causa.readAt Causa.SplitSeries.sources Causa.SplitSeries.partedVersions 11 0 = []`

✓ **not every placement keeps every read** (axioms: `propext`, `Classical.choice`): The wrong decision, shown false: not every placement keeps every read.

`¬∀ (plan : List Causa.PlacedVersion) (p : Causa.PlacedVersion), p ∈ plan → Causa.readAt Causa.SplitSeries.sources plan p.series p.version = Causa.replayEvidence (List.take (p.version + 1) (Causa.SplitSeries.sources p.fromSeries))`

✓ **parted versions are refused** (axioms: none)

`Causa.admitsGoalPlacement Causa.SplitSeries.lengths Causa.SplitSeries.partedVersions = false`

✓ **a series moved whole is admitted** (axioms: none)

`Causa.admitsGoalPlacement Causa.SplitSeries.lengths Causa.SplitSeries.movedWhole = true`

✓ **a series split whole is admitted** (axioms: `propext`, `Classical.choice`): The rule does not refuse a split: a series copied whole into two successors is admitted, and each successor's head reads the evidence.

`Causa.admitsGoalPlacement Causa.SplitSeries.lengths Causa.SplitSeries.splitWhole = true ∧ Causa.readAt Causa.SplitSeries.sources Causa.SplitSeries.splitWhole 10 1 = [1] ∧ Causa.readAt Causa.SplitSeries.sources Causa.SplitSeries.splitWhole 11 1 = [1]`

✓ **versions that change places are refused** (axioms: `propext`, `Classical.choice`): Versions that change places are refused: the start would read nothing.

`Causa.admitsGoalPlacement Causa.SplitSeries.lengths Causa.SplitSeries.changedPlaces = false ∧ Causa.readAt Causa.SplitSeries.sources Causa.SplitSeries.changedPlaces 10 0 = []`

✓ **mixed series are refused** (axioms: `propext`, `Classical.choice`): Two Goals in one series are refused: the started Goal would read the other Goal's evidence.

`Causa.admitsGoalPlacement Causa.SplitSeries.lengths Causa.SplitSeries.mixedSeries = false ∧ Causa.readAt Causa.SplitSeries.sources Causa.SplitSeries.mixedSeries 10 2 = [2]`

- Definition **carried row**: Carrying by copy: the first version a cutover places in a series is rewritten to state the evidence in force at it.

✓ **a carried row declares what its change did not** (axioms: none): Carrying by copy keeps the read of the parted start, and makes its row declare evidence its change did not: what `lifecycle_change_neither_drops_nor_copies_evidence` rules out.

`Causa.replayEvidence [Causa.SplitSeries.carriedRow [1] (Causa.versionOf Proxiima.Goals.Event.start [1] none)] = [1] ∧ (Causa.SplitSeries.carriedRow [1] (Causa.versionOf Proxiima.Goals.Event.start [1] none)).declared ≠ (Causa.versionOf Proxiima.Goals.Event.start [1] none).declared`

✓ **a part that starts by revising keeps its read and is refused** (axioms: `propext`, `Classical.choice`): The rule refuses more than the evidence alone needs: a series parted at a version that revises keeps every read. Such a part still starts a series without a set or decompose, the premise of `decoded_first_row_replays_as_stated`.

`have revised := fun x => [Causa.versionOf Proxiima.Goals.Event.set [] (some [1]), Causa.versionOf Proxiima.Goals.Event.modify [1] (some [2])]; Causa.readAt revised Causa.SplitSeries.partedVersions 11 0 = Causa.replayEvidence (revised 0) ∧ Causa.admitsGoalPlacement (fun s => (revised s).length) Causa.SplitSeries.partedVersions = false`

- Definition **untouched**: No evidence memory is touched: each is where it was.

- Definition **readmitted**: The evolution gives memory 2 the new id 20. Every other memory keeps its id.

- Definition **merged**: The evolution merges memories 1 and 2 into the new memory 11.

- Definition **reads**: The read of each version of a series, first to last, decoded from its stored rows.

- Definition **admits**: Whether a plan's pin lists are admitted for a stored series.

- Definition **set then start**: The issue's series: a set that declares evidence 1, then a start.

- Definition **set on two then start**: The same series on memory 2, which the evolution readmits.

- Definition **set on both then start**: A set that declares evidence 1 and 2, then a start.

- Definition **set on two staying then start**: A set that declares evidence 1 and 3, then a start.

- Definition **set modify start**: A set that declares evidence 1, a modify that replaces it with 2, then a start.

- Definition **set twice then start**: A set whose stored list names memory `p` twice, then a start. No Goal write stores such a list; a cutover before `admitsEvidencePins` could.

✓ **the started goal reads its evidence** (axioms: none): Before the cutover every version of the issue's series reads the evidence its set declared.

`Causa.EvidencePins.reads Causa.EvidencePins.setThenStart = [[1], [1]]`

✓ **dropped pins read no evidence** (axioms: none): The hole: the plan leaves the pin out while its memory stays, and every version reads no evidence.

`Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setThenStart [[], []]) = [[], []]`

✓ **not every pin list keeps every read** (axioms: `propext`, `Classical.choice`, `Quot.sound`): The wrong decision, shown false: not every pin list a plan supplies keeps the reads.

`¬∀ (pins : List (List Nat)), pins.length = 2 → Causa.Follows Causa.EvidencePins.untouched (Causa.replayEvidence (List.map Causa.decodeRow Causa.EvidencePins.setThenStart)) (Causa.replayEvidence (List.map Causa.decodeRow (Causa.evolvedStoredRows Causa.EvidencePins.setThenStart pins)))`

✓ **a pin whose memory stays is kept** (axioms: none): Dropping a pin whose memory stays is refused.

`Causa.EvidencePins.admits Causa.EvidencePins.untouched Causa.EvidencePins.setThenStart [[], []] = false`

✓ **unchanged pins are admitted** (axioms: none): The same pins, unchanged, are admitted.

`Causa.EvidencePins.admits Causa.EvidencePins.untouched Causa.EvidencePins.setThenStart [[1], []] = true`

✓ **a pin goes with its memory** (axioms: none): Dropping a pin whose memory the same evolution retires is admitted, and no version reads the retired id.

`Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setOnTwoThenStart [[], []] = true ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setOnTwoThenStart [[], []]) = [[], []]`

✓ **a pin follows its memory to a new id** (axioms: none): Re-pointing a pin to its memory's new id is admitted, and every version reads the new id.

`Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setOnTwoThenStart [[20], []] = true ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setOnTwoThenStart [[20], []]) = [[20], [20]]`

✓ **a pin left on a retired id is refused** (axioms: none): A pin left on a retired id is refused, before `finish` would find it dangling.

`Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setOnTwoThenStart [[2], []] = false`

✓ **the same drop is refused while the memory stays** (axioms: none): The retirement is what admits the drop: the same plan is refused while memory 2 keeps its id.

`Causa.EvidencePins.admits Causa.EvidencePins.untouched Causa.EvidencePins.setOnTwoThenStart [[], []] = false`

✓ **a survivor beside a retired pin stays** (axioms: none): Beside a retired pin, the pin whose memory stays is kept: with it the plan is admitted, re-pointed or not, and without it refused.

`Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setOnBothThenStart [[1], []] = true ∧ Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setOnBothThenStart [[1, 20], []] = true ∧ Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setOnBothThenStart [[20], []] = false`

✓ **a merged pin is named once** (axioms: none): Two pins whose memories merge are named once: re-pointing each to the merged memory is refused, where every read would list it twice, and the one pin is admitted and read once.

`Causa.EvidencePins.admits Causa.EvidencePins.merged Causa.EvidencePins.setOnBothThenStart [[11, 11], []] = false ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setOnBothThenStart [[11, 11], []]) = [[11, 11], [11, 11]] ∧ Causa.EvidencePins.admits Causa.EvidencePins.merged Causa.EvidencePins.setOnBothThenStart [[11], []] = true ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setOnBothThenStart [[11], []]) = [[11], [11]]`

✓ **a repeat the source had stays** (axioms: none): A pin the stored source already names twice stays twice, so the version evolves and every read is the read before; the cutover does not repair it. A pin whose memory moves is still named once.

`Causa.EvidencePins.admits Causa.EvidencePins.untouched (Causa.EvidencePins.setTwiceThenStart 1) [[1, 1], []] = true ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows (Causa.EvidencePins.setTwiceThenStart 1) [[1, 1], []]) = Causa.EvidencePins.reads (Causa.EvidencePins.setTwiceThenStart 1) ∧ Causa.EvidencePins.admits Causa.EvidencePins.untouched (Causa.EvidencePins.setTwiceThenStart 1) [[1], []] = false ∧ Causa.EvidencePins.admits Causa.EvidencePins.readmitted (Causa.EvidencePins.setTwiceThenStart 2) [[20, 20], []] = false ∧ Causa.EvidencePins.admits Causa.EvidencePins.readmitted (Causa.EvidencePins.setTwiceThenStart 2) [[20], []] = true`

✓ **a silent version is given no pin** (axioms: none): A version that states nothing is given no pin: the start would revise, and read one handle where it read two.

`Causa.EvidencePins.admits Causa.EvidencePins.untouched Causa.EvidencePins.setOnTwoStayingThenStart [[1, 3], [1]] = false ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setOnTwoStayingThenStart [[1, 3], [1]]) = [[1, 3], [1]]`

✓ **surviving pins keep their order** (axioms: none): Pins whose memories stay keep their order: the reads would list them the other way round.

`Causa.EvidencePins.admits Causa.EvidencePins.untouched Causa.EvidencePins.setOnTwoStayingThenStart [[3, 1], []] = false ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setOnTwoStayingThenStart [[3, 1], []]) = [[3, 1], [3, 1]]`

✓ **an emptied revision still revises** (axioms: none): A modify whose only pin goes with its memory still revises: it and the start read no evidence, and the evidence it replaced does not return.

`Causa.EvidencePins.admits Causa.EvidencePins.readmitted Causa.EvidencePins.setModifyStart [[1], [], []] = true ∧ Causa.EvidencePins.reads Causa.EvidencePins.setModifyStart = [[1], [2], [2]] ∧ Causa.EvidencePins.reads (Causa.evolvedStoredRows Causa.EvidencePins.setModifyStart [[1], [], []]) = [[1], [], []]`

- Definition **copied mark row**: The runner before #847: the stored row keeps its source's cleared mark, whatever became of its pins.

✓ **with a copied mark replaced evidence returns** (axioms: `propext`, `Classical.choice`, `Quot.sound`): With the mark copied, the emptied modify reads as silent and the evidence it replaced is in force again: a read shows handle 1, which no memory of the earlier read leads to.

`Causa.EvidencePins.reads (List.zipWith Causa.EvidencePins.copiedMarkRow Causa.EvidencePins.setModifyStart [[1], [], []]) = [[1], [1], [1]] ∧ ¬Causa.Follows Causa.EvidencePins.readmitted (Causa.replayEvidence (List.map Causa.decodeRow Causa.EvidencePins.setModifyStart)) (Causa.replayEvidence (List.map Causa.decodeRow (List.zipWith Causa.EvidencePins.copiedMarkRow Causa.EvidencePins.setModifyStart [[1], [], []])))`

## Transport timing

✓ **heartbeat before idle** (axioms: `propext`, `Classical.choice`, `Quot.sound`): A positive idle timeout strictly above the progress floor admits a heartbeat before the deadline.

`∀ (idle floor cadence : Nat), floor < idle → max floor (min cadence (idle / 2)) < idle`

Causa — Turns shown once

- Definition **place turn**: Put a turn with the first message all of whose turns it copies, or let it start one.

- Definition **merge copies**: The messages of a page, each with every turn that stores it, in the order their best turn came.

✓ **place perm** (axioms: `propext`)

`∀ {α : Type} (same : α → α → Bool) (x : α) (groups : List (List α)), (Causa.placeTurn same x groups).flatten.Perm (x :: groups.flatten)`

✓ **merge is a rearrangement** (axioms: `propext`): Merging loses no turn and invents none: the messages hold the page's turns, each once.

`∀ {α : Type} (same : α → α → Bool) (page : List α), (Causa.mergeCopies same page).flatten.Perm page`

- Definition **copies**: Every turn of a message is the same message as each turn that joined after it.

✓ **place keeps copies** (axioms: `propext`, `Quot.sound`)

`∀ {α : Type} (same : α → α → Bool) (x : α) (groups : List (List α)), (∀ (g : List α), g ∈ groups → Causa.Copies same g) → ∀ (g : List α), g ∈ Causa.placeTurn same x groups → Causa.Copies same g`

✓ **groups hold only copies** (axioms: `propext`, `Quot.sound`): A message holds only copies of one another, in whatever order the page came.

`∀ {α : Type} (same : α → α → Bool) (page g : List α), g ∈ Causa.mergeCopies same page → Causa.Copies same g`

- Definition **shown turn**: The turn that stands for its copies is the one stored first, by admission.

✓ **shown is stored first** (axioms: `propext`, `Classical.choice`, `Quot.sound`): No copy was stored before the turn that stands for them.

`∀ (first : Nat) (copies : List Nat), Causa.shownTurn first copies ≤ first ∧ ∀ (c : Nat), c ∈ copies → Causa.shownTurn first copies ≤ c`

- Definition **same**: `Proxiima.Query.sameMessage` over the likeness of two turns.

✓ **one conversation never shares a message** (axioms: `propext`, `Quot.sound`): Two turns of one conversation never stand in one message, in whatever order the page came.

`∀ {α : Type} (like : α → α → Causa.Likeness) (page g : List α), g ∈ Causa.mergeCopies (fun a b => (like a b).same) page → List.Pairwise (fun a b => (like a b).otherConversation = true) g`

## Host-index leases and revision-fenced metadata

✓ **debt lease survives a missed renewal** (axioms: none): A publication or drain that misses one lease renewal still renews before its lease lapses.

`2 * Proxiima.Embeddings.debtLeaseRenewSeconds < Proxiima.Embeddings.debtLeaseSeconds`

- Definition **compared**: How an incoming revision compares with the stored one.

- Definition **update**: Apply an update aimed at the stored generation under `Proxiima.Search.metadataLands`.

✓ **lands iff newer** (axioms: `propext`, `Classical.choice`, `Quot.sound`): An update lands exactly when its revision is newer than the stored one.

`∀ (incoming stored : Nat), Proxiima.Search.metadataLands Proxiima.Search.Compared.same (Causa.compared incoming stored) = true ↔ stored < incoming`

✓ **update eq** (axioms: `propext`, `Classical.choice`, `Quot.sound`): An update replaces the field exactly when its revision is newer.

`∀ {α : Type} (stored incoming : Causa.Revised α), stored.update incoming = if stored.revision < incoming.revision then incoming else stored`

✓ **update comm** (axioms: `propext`, `Classical.choice`, `Quot.sound`): Updates with distinct revisions leave the same field whichever the index receives first.

`∀ {α : Type} (stored a b : Causa.Revised α), a.revision ≠ b.revision → (stored.update a).update b = (stored.update b).update a`
