//! #828: a write refuses a source its caller does not read, on every path a
//! source enters, and names it: class `not_found` and exactly the text
//! `memory <uuid> not found`, which only the catalog's conversion renders; no
//! row written. The matrix replays `Proxiima.Edges.admitSource` from the ledger's
//! vectors against the real tools, each path after a live control that is
//! accepted.
//!
//! Two stated exceptions: forgotten Goal evidence passes the gate and is
//! refused in the transaction, which does not say which memory, so it keeps
//! the code without the handle; and `guided_by` names a Goal, which keeps its
//! own refusal. A third goes unnamed but is not driven here: a forgotten fork
//! anchor reached only through a Goal's publication is refused by storage's
//! live anchor read, without the handle. The copied and imported pins of `Proxiima.ErasureExport.PinEntry`
//! (`Proxiima.ErasureExport.PinEntry.stores`, `Proxiima.ErasureExport.PinEntry.namesNothing`,
//! `Proxiima.ErasureExport.stores_follows_its_rules`) need no caller's read, so
//! a named pin is the one this matrix drives
//! (`Proxiima.ErasureExport.named_pin_was_live_and_readable`,
//! `Proxiima.ErasureExport.only_an_import_endpoint_names_nothing`).

use proxiima::{BuiltProxiima, CoreMcpError, CoreMcpErrorKind, CoreMcpTools, ReadPin, ReadSet};
use proxiima_core::SidecarPayload;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::{
    AgentNoteV1, AuthzContext, ErrorCode, GroupId, MemoryId, OwnerId, Role, UserId,
};
use uuid::Uuid;

use super::split_core_db::clone_split_core_db;
use super::{
    AgentMemoryApp, call_test_model_tool, server_issued_group_space_selector, space_authz,
};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

/// What the write finds behind a handle (`Proxiima.Edges.SourceState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    LiveReadable,
    Forgotten,
    Erased,
    Unreadable,
    Unknown,
}

/// `Proxiima.Edges.SourceBinding`: a tool argument, or the host's read set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    Declared,
    Strict,
    Replay,
}

/// What becomes of a named source: kept, left out, or the write refused
/// (`Proxiima.Edges.LocalReadAdmission`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admission {
    Keep,
    Omit,
    Refuse,
}

type Vectors = Vec<(Binding, State, Admission)>;

/// The `Proxiima.Edges.admitSource` table the ledger emits.
fn admit_source_vectors() -> Vectors {
    let all: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors");
    all["Proxiima.Edges.admitSource"]
        .as_array()
        .expect("admitSource vectors")
        .iter()
        .map(|row| {
            let binding = match &row["in"][0] {
                serde_json::Value::String(declared) if declared == "declared" => Binding::Declared,
                certified => match certified["certified"][0].as_str() {
                    Some("strict") => Binding::Strict,
                    Some("replay") => Binding::Replay,
                    other => panic!("unknown binding {other:?}"),
                },
            };
            let state = match row["in"][1].as_str().expect("state") {
                "liveReadable" => State::LiveReadable,
                "forgotten" => State::Forgotten,
                "erased" => State::Erased,
                "unreadable" => State::Unreadable,
                "unknown" => State::Unknown,
                other => panic!("unknown state {other}"),
            };
            let admission = match row["out"].as_str().expect("admission") {
                "keep" => Admission::Keep,
                "omit" => Admission::Omit,
                "refuse" => Admission::Refuse,
                other => panic!("unknown admission {other}"),
            };
            (binding, state, admission)
        })
        .collect()
}

/// Every path a source enters a write by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    DeriveSource,
    DeriveGuidedBy,
    InterpretSubject,
    InterpretGuidedBy,
    GoalSetEvidence,
    GoalSetMotivation,
    GoalModifyEvidence,
    GoalAchieveEvidence,
    GoalDecomposeEvidence,
    GoalDecomposeMotivation,
    EpisodeDeriveSource,
    EpisodeStanceSubject,
    EpisodeGoalEvidence,
    EpisodeGoalMotivation,
    ForkAnchor,
    FactReference,
    FactDraftReference,
    HostRead(Binding),
}

const PATHS: [Path; 19] = [
    Path::DeriveSource,
    Path::DeriveGuidedBy,
    Path::InterpretSubject,
    Path::InterpretGuidedBy,
    Path::GoalSetEvidence,
    Path::GoalSetMotivation,
    Path::GoalModifyEvidence,
    Path::GoalAchieveEvidence,
    Path::GoalDecomposeEvidence,
    Path::GoalDecomposeMotivation,
    Path::EpisodeDeriveSource,
    Path::EpisodeStanceSubject,
    Path::EpisodeGoalEvidence,
    Path::EpisodeGoalMotivation,
    Path::ForkAnchor,
    Path::FactReference,
    Path::FactDraftReference,
    Path::HostRead(Binding::Strict),
    Path::HostRead(Binding::Replay),
];

impl Path {
    fn binding(self) -> Binding {
        match self {
            Self::HostRead(binding) => binding,
            _ => Binding::Declared,
        }
    }

    /// `guided_by` names a Goal and keeps its own refusal.
    fn names_a_goal(self) -> bool {
        matches!(self, Self::DeriveGuidedBy | Self::InterpretGuidedBy)
    }

    /// Forgotten Goal evidence is refused in the transaction, without the handle.
    fn forgotten_goal_evidence(self, state: State) -> bool {
        state == State::Forgotten
            && matches!(
                self,
                Self::GoalSetEvidence
                    | Self::GoalModifyEvidence
                    | Self::GoalAchieveEvidence
                    | Self::GoalDecomposeEvidence
                    | Self::EpisodeGoalEvidence
            )
    }
}

/// One handle a cell names: its state, and the space the host read it in.
#[derive(Clone, Debug)]
struct Source {
    label: &'static str,
    state: State,
    handle: String,
    space: OwnerId,
}

/// What a refused write answered: its class and the exact text its client reads.
#[derive(Debug)]
struct Refusal {
    not_found: bool,
    message: String,
}

impl From<CoreMcpError> for Refusal {
    fn from(err: CoreMcpError) -> Self {
        let not_found = err.kind() == CoreMcpErrorKind::NotFound;
        let message = match err {
            CoreMcpError::Tool { message, .. } => message,
            other => other.to_string(),
        };
        Self { not_found, message }
    }
}

impl From<proxiima_core::ProtocolError> for Refusal {
    fn from(err: proxiima_core::ProtocolError) -> Self {
        Self {
            not_found: err.code == ErrorCode::NotFound,
            message: err.message,
        }
    }
}

struct World {
    _db: proxiima::testkit::SplitRoleDb,
    built: BuiltProxiima,
    tools: CoreMcpTools,
    authz: AuthzContext,
    owner: OwnerId,
    admin: sqlx::PgPool,
    live_fact: String,
    live_abstraction: String,
    live_perspective: String,
    live_goal: String,
    sources: Vec<Source>,
    keys: std::sync::atomic::AtomicUsize,
}

impl World {
    #[expect(clippy::too_many_lines, reason = "one fixture: a source in each state")]
    async fn new() -> TestResult<Self> {
        let split_db = clone_split_core_db("proxiima_source_refusals").await?;
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group_id = GroupId::new(Uuid::now_v7());
        let group = OwnerId::from(group_id);
        let built = proxiima::Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        super::erased_targets::register_abandoned_group(split_db.platform_url(), group_id).await?;
        let tools = built.host().core_mcp_tools();
        let admin = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(split_db.name())).await?;

        // The group's Abstraction, erased with its group.
        let member = super::stored(
            split_db.name(),
            space_authz(owner, vec![owner, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, member.clone(), owner).await;
        let call_in = |authz: AuthzContext, as_owner: OwnerId, args: serde_json::Value, tool| {
            call_test_model_tool(&tools, authz, as_owner, tool, args)
        };
        let group_fact = handle(
            &call_in(
                member.clone(),
                owner,
                serde_json::json!({"space": shared, "title": "group fact", "body": "group fact", "tags": []}),
                "core_remember",
            )
            .await?,
        );
        let erased = handle(
            &call_in(
                member.clone(),
                owner,
                serde_json::json!({"space": shared, "kind": "Abstraction", "title": "erased",
                    "body": "erased", "source_handles": [group_fact], "model_id": "test-model"}),
                "core_derive",
            )
            .await?,
        );
        super::erased_targets::erase_group(
            built.host().engine(),
            split_db.name(),
            group_id,
            &member,
        )
        .await?;

        // A stranger's Abstraction, which the owner does not read.
        let stranger_authz = space_authz(stranger, vec![stranger], Role::admin());
        let stranger_fact = handle(
            &call_in(
                stranger_authz.clone(),
                stranger,
                serde_json::json!({"title": "theirs", "body": "theirs", "tags": []}),
                "core_remember",
            )
            .await?,
        );
        let unreadable = handle(
            &call_in(
                stranger_authz,
                stranger,
                serde_json::json!({"kind": "Abstraction", "title": "theirs", "body": "theirs",
                    "source_handles": [stranger_fact], "model_id": "test-model"}),
                "core_derive",
            )
            .await?,
        );

        let authz = super::stored(
            split_db.name(),
            space_authz(owner, vec![owner], Role::admin()),
        )
        .await?;
        let mut world = Self {
            _db: split_db,
            built,
            tools,
            authz,
            owner,
            admin,
            live_fact: String::new(),
            live_abstraction: String::new(),
            live_perspective: String::new(),
            live_goal: String::new(),
            sources: Vec::new(),
            keys: std::sync::atomic::AtomicUsize::new(0),
        };
        let fact = world.remember("live fact").await?;
        world.live_abstraction = world.abstraction("live abstraction", &fact).await?;
        world.live_fact = fact.clone();
        world.live_perspective = handle(
            &world
                .call(
                    "core_interpret",
                    serde_json::json!({"claim": "live perspective", "confidence": 80,
                        "subjects": [fact]}),
                )
                .await?,
        );
        world.live_goal = world.goal().await?;
        let forgotten = world.abstraction("forgotten", &fact).await?;
        world
            .call("core_forget", serde_json::json!({"memory": forgotten}))
            .await?;
        world.sources = vec![
            Source {
                label: "live",
                state: State::LiveReadable,
                handle: world.live_abstraction.clone(),
                space: owner,
            },
            Source {
                label: "a random id of this store",
                state: State::Unknown,
                handle: proxiima_core::new_memory_uuid(0).to_string(),
                space: owner,
            },
            Source {
                label: "a random id of an unknown store",
                state: State::Unknown,
                handle: proxiima_core::new_memory_uuid(0x2c3d).to_string(),
                space: owner,
            },
            Source {
                label: "erased",
                state: State::Erased,
                handle: erased,
                space: group,
            },
            Source {
                label: "in a space the caller does not read",
                state: State::Unreadable,
                handle: unreadable,
                space: stranger,
            },
            Source {
                label: "forgotten",
                state: State::Forgotten,
                handle: forgotten,
                space: owner,
            },
        ];
        Ok(world)
    }

    fn key(&self) -> String {
        let n = self.keys.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("source-refusal-{n}")
    }

    async fn call(
        &self,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, CoreMcpError> {
        self.call_as(self.authz.clone(), tool, args).await
    }

    async fn call_as(
        &self,
        authz: AuthzContext,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, CoreMcpError> {
        call_test_model_tool(&self.tools, authz, self.owner, tool, args).await
    }

    async fn remember(&self, title: &str) -> TestResult<String> {
        Ok(handle(
            &self
                .call(
                    "core_remember",
                    serde_json::json!({"title": title, "body": title, "tags": []}),
                )
                .await?,
        ))
    }

    async fn abstraction(&self, title: &str, source: &str) -> TestResult<String> {
        Ok(handle(
            &self
                .call(
                    "core_derive",
                    serde_json::json!({"kind": "Abstraction", "title": title, "body": title,
                        "source_handles": [source], "model_id": "test-model"}),
                )
                .await?,
        ))
    }

    fn goal_args(&self, evidence: &str, motivated_by: &str) -> serde_json::Value {
        serde_json::json!({
            "action": "set", "schema_id": "core/simple-text-v1", "title": "goal",
            "text": "goal", "body": {}, "evidence": [evidence], "motivated_by": [motivated_by],
            "idempotency_key": self.key(),
        })
    }

    async fn goal(&self) -> TestResult<String> {
        let args = self.goal_args(&self.live_abstraction, &self.live_perspective);
        Ok(handle(&self.call("core_goal", args).await?))
    }

    /// Memory and Goal rows in the store, across every owner.
    async fn rows(&self) -> TestResult<i64> {
        Ok(sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM proxiima_core.memory)
                  + (SELECT count(*) FROM proxiima_core.goal)",
        )
        .fetch_one(&self.admin)
        .await?)
    }

    /// The read pins a written memory keeps.
    async fn reads(&self, memory: &str) -> TestResult<Vec<Uuid>> {
        Ok(
            sqlx::query_scalar("SELECT reads FROM proxiima_core.memory WHERE t = $1")
                .bind(Uuid::parse_str(memory)?)
                .fetch_one(&self.admin)
                .await?,
        )
    }

    /// Whatever a path writes before its write, so the row count brackets the
    /// write alone: the Goal a modify, achieve or decompose acts on.
    async fn prepare(&self, path: Path) -> TestResult<Option<String>> {
        Ok(match path {
            Path::GoalModifyEvidence
            | Path::GoalAchieveEvidence
            | Path::GoalDecomposeEvidence
            | Path::GoalDecomposeMotivation => Some(self.goal().await?),
            _ => None,
        })
    }

    /// The handle the path's live control names.
    fn live(&self, path: Path) -> &str {
        match path {
            Path::DeriveGuidedBy | Path::InterpretGuidedBy => &self.live_goal,
            Path::GoalSetMotivation
            | Path::GoalDecomposeMotivation
            | Path::EpisodeGoalMotivation => &self.live_perspective,
            // A raw Fact reference is declared as a Fact.
            Path::FactDraftReference => &self.live_fact,
            _ => &self.live_abstraction,
        }
    }

    /// One write through `path` naming `source`, and the memory it wrote.
    #[expect(clippy::too_many_lines, reason = "one arm per path")]
    async fn write(
        &self,
        path: Path,
        goal: Option<&str>,
        source: &Source,
        handle: &str,
    ) -> Result<Option<String>, Refusal> {
        let (abs, persp) = (
            self.live_abstraction.as_str(),
            self.live_perspective.as_str(),
        );
        let key = self.key();
        let tool = |tool: &'static str, args: serde_json::Value| async move {
            self.call(tool, args).await.map_err(Refusal::from)
        };
        let written = |made: serde_json::Value| made["handle"].as_str().map(str::to_owned);
        match path {
            Path::DeriveSource => tool(
                "core_derive",
                serde_json::json!({"kind": "Abstraction", "title": key, "body": key,
                    "source_handles": [handle], "model_id": "test-model"}),
            )
            .await
            .map(written),
            Path::DeriveGuidedBy => tool(
                "core_derive",
                serde_json::json!({"kind": "Perspective", "title": key, "body": key,
                    "source_handles": [abs], "guided_by": [handle], "model_id": "test-model"}),
            )
            .await
            .map(written),
            Path::InterpretSubject => tool(
                "core_interpret",
                serde_json::json!({"claim": key, "confidence": 70, "subjects": [handle]}),
            )
            .await
            .map(written),
            Path::InterpretGuidedBy => tool(
                "core_interpret",
                serde_json::json!({"claim": key, "confidence": 70, "subjects": [abs],
                    "guided_by": [handle]}),
            )
            .await
            .map(written),
            Path::GoalSetEvidence => tool("core_goal", self.goal_args(handle, persp))
                .await
                .map(written),
            Path::GoalSetMotivation => tool("core_goal", self.goal_args(abs, handle))
                .await
                .map(written),
            Path::GoalModifyEvidence => tool(
                "core_goal",
                serde_json::json!({"action": "modify", "goal": goal, "schema_id": "core/simple-text-v1",
                    "title": key, "text": key, "body": {}, "evidence": [handle],
                    "idempotency_key": key}),
            )
            .await
            .map(written),
            Path::GoalAchieveEvidence => tool(
                "core_goal",
                serde_json::json!({"action": "mark_achieved", "goal": goal,
                    "evidence": [handle], "idempotency_key": key}),
            )
            .await
            .map(written),
            Path::GoalDecomposeEvidence | Path::GoalDecomposeMotivation => {
                let (evidence, motivation) = if path == Path::GoalDecomposeEvidence {
                    (handle, persp)
                } else {
                    (abs, handle)
                };
                tool(
                    "core_goal",
                    serde_json::json!({"action": "decompose", "parent_goal": goal,
                        "children": [{"schema_id": "core/simple-text-v1", "title": key,
                            "text": key, "body": {}, "evidence": [evidence]}],
                        "motivated_by": [motivation], "idempotency_key": key}),
                )
                .await
                .map(|_| None)
            }
            Path::EpisodeDeriveSource => tool(
                "core_episode_commit",
                serde_json::json!({"derive": {"title": key, "body": key,
                    "source_handles": [handle], "model_id": "test-model"}}),
            )
            .await
            .map(|made| made["derived"].as_str().map(str::to_owned)),
            Path::EpisodeStanceSubject => tool(
                "core_episode_commit",
                serde_json::json!({"stance": [{"claim": key, "confidence": 70,
                    "subjects": [handle], "model_id": "test-model"}]}),
            )
            .await
            .map(|_| None),
            Path::EpisodeGoalEvidence | Path::EpisodeGoalMotivation => {
                let (evidence, motivation) = if path == Path::EpisodeGoalEvidence {
                    (handle, persp)
                } else {
                    (abs, handle)
                };
                tool(
                    "core_episode_commit",
                    serde_json::json!({"goal": [{"schema_id": "core/simple-text-v1",
                        "title": key, "text": key, "body": {}, "evidence": [evidence],
                        "motivated_by": [motivation], "idempotency_key": key}]}),
                )
                .await
                .map(|_| None)
            }
            Path::ForkAnchor => tool(
                "core_fork",
                serde_json::json!({"source": handle, "owner": self.owner.into_inner(),
                    "idempotency_key": key}),
            )
            .await
            .map(|made| made["memory"].as_str().map(str::to_owned)),
            Path::FactReference => {
                let note = AgentNoteV1 {
                    note_id: Uuid::now_v7(),
                    title: key.clone(),
                    body: key.clone(),
                    tags: Vec::new(),
                    idempotency_key: Some(key.clone()),
                };
                let memory = MemoryId::new(Uuid::parse_str(handle).expect("a memory handle"));
                self.built
                    .host()
                    .engine()
                    .ingest_fact(
                        &self.authz,
                        proxiima::FactWrite::new(self.owner, "source-refusal", &note).refs([memory]),
                    )
                    .await
                    .map(|made| Some(made.memory_id.into_inner().to_string()))
                    .map_err(Refusal::from)
            }
            Path::FactDraftReference => {
                let note = AgentNoteV1 {
                    note_id: Uuid::now_v7(),
                    title: key.clone(),
                    body: key.clone(),
                    tags: Vec::new(),
                    idempotency_key: Some(key.clone()),
                };
                let draft = FactWriteCommand::from_payload("source-refusal", &note)
                    .with_refs(vec![Uuid::parse_str(handle).expect("a memory handle")])
                    .with_lexical_language(Some(
                        proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT
                            .to_owned(),
                    ));
                let engine = self.built.host().engine();
                async {
                    let authorized = engine.authorize_fact_ingest(&self.authz, draft, &[SidecarPayload::fact(note.clone())]).await?;
                    engine.ingest_authorized_fact(&authorized).await
                }
                .await
                .map(|made| Some(made.memory_id.into_inner().to_string()))
                .map_err(Refusal::from)
            }
            Path::HostRead(binding) => {
                let pin = ReadPin::Local {
                    memory: MemoryId::new(Uuid::parse_str(handle).expect("a memory handle")),
                    space: source.space,
                };
                let reads = ReadSet::new([pin]).expect("one pin");
                let authz = match binding {
                    Binding::Replay => self.authz.clone().with_replay_read_set(reads),
                    Binding::Strict | Binding::Declared => self.authz.clone().with_read_set(reads),
                }
                .expect("the read set binds");
                self.call_as(
                    authz,
                    "core_remember",
                    serde_json::json!({"title": key, "body": key, "tags": []}),
                )
                .await
                .map(written)
                .map_err(Refusal::from)
            }
        }
    }

    /// Every path × source against `vectors`, stopping at the first cell that
    /// disagrees.
    async fn matrix(&self, vectors: &Vectors) -> TestResult<Result<(), String>> {
        for path in PATHS {
            // The live control comes first, so every refusal follows an accepted write.
            for source in &self.sources {
                let expected = vectors
                    .iter()
                    .find(|(binding, state, _)| {
                        *binding == path.binding() && *state == source.state
                    })
                    .map(|(_, _, admission)| *admission)
                    .ok_or("a vector for every binding and state")?;
                let handle = if source.state == State::LiveReadable {
                    self.live(path)
                } else {
                    &source.handle
                };
                let cell = format!("{path:?} × {}", source.label);
                let goal = self.prepare(path).await?;
                let before = self.rows().await?;
                let outcome = self.write(path, goal.as_deref(), source, handle).await;
                let written = self.rows().await? - before;
                let verdict = match (expected, outcome) {
                    (Admission::Keep, Ok(_)) if written > 0 => Ok(()),
                    (Admission::Omit, Ok(Some(memory))) => {
                        let reads = self.reads(&memory).await?;
                        if reads.contains(&Uuid::parse_str(handle)?) {
                            Err(format!("kept the omitted read: {reads:?}"))
                        } else {
                            Ok(())
                        }
                    }
                    (Admission::Refuse, Err(refusal)) if written != 0 => {
                        Err(format!("refused, yet wrote {written} rows: {refusal:?}"))
                    }
                    (Admission::Refuse, Err(_)) if path.names_a_goal() => Ok(()),
                    (Admission::Refuse, Err(refusal))
                        if path.forgotten_goal_evidence(source.state) =>
                    {
                        if refusal.not_found {
                            Ok(())
                        } else {
                            Err(format!("not not_found: {refusal:?}"))
                        }
                    }
                    (Admission::Refuse, Err(refusal)) => {
                        let named = format!("memory {handle} not found");
                        if refusal.not_found && refusal.message == named {
                            Ok(())
                        } else {
                            Err(format!("expected not_found naming {handle}: {refusal:?}"))
                        }
                    }
                    (expected, outcome) => Err(format!(
                        "expected {expected:?}, wrote {written} rows: {outcome:?}"
                    )),
                };
                if let Err(why) = verdict {
                    return Ok(Err(format!("{cell}: {why}")));
                }
            }
        }
        Ok(Ok(()))
    }
}

fn handle(made: &serde_json::Value) -> String {
    made["handle"].as_str().expect("handle").to_owned()
}

#[tokio::test]
async fn every_source_path_refuses_what_its_caller_does_not_read() {
    let result: TestResult<()> = async {
        let world = World::new().await?;
        let vectors = admit_source_vectors();
        assert_eq!(vectors.len(), 15, "three bindings × five states");
        world
            .matrix(&vectors)
            .await?
            .map_err(std::io::Error::other)?;

        // Control: one flipped vector, a declared unreadable source kept as an
        // opaque pointer, fails the matrix.
        let mut flipped = vectors.clone();
        for row in &mut flipped {
            if (row.0, row.1) == (Binding::Declared, State::Unreadable) {
                row.2 = Admission::Keep;
            }
        }
        assert_ne!(flipped, vectors);
        let failure = world
            .matrix(&flipped)
            .await?
            .expect_err("a flipped vector fails the matrix");
        assert!(failure.contains("does not read"), "{failure}");
        world.built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("source refusals");
}
