use std::future::Future;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{GetMemoriesArgs, GetMemoriesOutput, MAX_BATCH_GET_MEMORIES, get_memories};
use crate::catalog::core_tools::get_memory::{GetMemoryOutput, VersionSelector};
use crate::catalog::core_tools::memory_spaces::test_ctx::ctx_for;
use crate::read_models::{MemorySchemaSpec, MemorySnapshot};
use crate::storage_ports::other_stores::{
    DEFAULT_REMOTE_BATCH_DEADLINE, MAX_REMOTE_READS_PER_STORE, OtherStores, OtherStoresError,
    OtherStoresService, ReadAt, RemoteMemory, RemoteRead, RemoteSearch, RemoteSearchResult,
    StoreCaller, StoreInfo,
};
use crate::{EntityKind, MemoryId, MemoryInspectPort, OwnerId, OwnerScope, StorageError, UserId};
use crate::{ToolCtx, ToolError};

const PROGRESS_BOUND: Duration = Duration::from_secs(30);
const REMOTE_WRITER: crate::WriterAttribution = crate::WriterAttribution {
    by: Uuid::from_u128(3),
    via: Some(Uuid::from_u128(4)),
};
type StartedRead = (Uuid, ReadAt, oneshot::Sender<RemoteRead>);

struct ControlledStore {
    owner: OwnerId,
    started: mpsc::UnboundedSender<StartedRead>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

struct ActiveRead<'a>(&'a AtomicUsize);

impl Drop for ActiveRead<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl OtherStores for ControlledStore {
    fn stores<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn search<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _store: u16,
        _args: &'a RemoteSearch,
    ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
        Box::pin(async {
            Ok(RemoteSearchResult {
                hits: Vec::new(),
                neighbor_edges: Vec::new(),
                degraded_to_lexical: false,
            })
        })
    }

    fn read<'a>(
        &'a self,
        caller: StoreCaller<'a>,
        id: Uuid,
        at: ReadAt,
    ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
        Box::pin(async move {
            assert_eq!(caller.owner, self.owner, "remote reads retain the caller");
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            let _active = ActiveRead(&self.active);
            let (answer, reply) = oneshot::channel();
            self.started
                .send((id, at, answer))
                .expect("read observer lives");
            reply
                .await
                .map_err(|_| OtherStoresError::Unavailable("reply channel closed".into()))
        })
    }
}

struct LocalStore {
    memory: MemorySnapshot,
    requested: Mutex<Vec<Vec<MemoryId>>>,
}

#[async_trait::async_trait]
impl MemoryInspectPort for LocalStore {
    async fn load_memory_by_id(
        &self,
        _scope: Option<&OwnerScope>,
        id: MemoryId,
        _schemas: &[MemorySchemaSpec],
    ) -> Result<Option<MemorySnapshot>, StorageError> {
        Ok((id == self.memory.memory_id).then(|| self.memory.clone()))
    }

    async fn load_memories_by_ids(
        &self,
        _scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        ids: &[MemoryId],
        _schemas: &[MemorySchemaSpec],
    ) -> Result<Vec<MemorySnapshot>, StorageError> {
        self.requested
            .lock()
            .expect("local request log")
            .push(ids.to_vec());
        Ok(ids
            .iter()
            .filter(|id| **id == self.memory.memory_id)
            .filter(|_| read_owners.contains(&self.memory.owner))
            .map(|_| self.memory.clone())
            .collect())
    }

    async fn load_series_head(
        &self,
        _scope: Option<&OwnerScope>,
        _read_owners: &[OwnerId],
        _id: MemoryId,
    ) -> Result<Option<MemoryId>, StorageError> {
        Ok(None)
    }
}

struct Fixture {
    ctx: ToolCtx,
    port: Arc<ControlledStore>,
    receiver: mpsc::UnboundedReceiver<StartedRead>,
    local: Arc<LocalStore>,
}

fn fixture() -> Fixture {
    let mut ctx = ctx_for(UserId::new(Uuid::now_v7()), Vec::new());
    let authz = crate::test_fixtures::authenticated_context(ctx.authz().clone());
    ctx = ctx.with_authz(authz);
    let local = Arc::new(LocalStore {
        memory: MemorySnapshot {
            memory_id: MemoryId::new(crate::new_memory_uuid(0)),
            earlier: Vec::new(),
            series: crate::SeriesHandle::new(crate::new_memory_uuid(0)),
            kind: EntityKind::Fact,
            schema_id: crate::SchemaId::new("test/local-note".into()),
            schema_version: crate::SchemaVersion::new(1),
            owner: ctx.owner(),
            writer: crate::WriterAttribution {
                by: Uuid::from_u128(2),
                via: None,
            },
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            text: Some("local body".into()),
            tags: Vec::new(),
            payload: None,
            guided_by: Vec::new(),
        },
        requested: Mutex::new(Vec::new()),
    });
    let engine = Arc::new(crate::Engine::new_or_panic_for_tests(
        ctx.registry().clone(),
        crate::StoragePorts::rejecting_with_memory_inspect(local.clone()),
    ));
    ctx = crate::test_fixtures::tool_ctx_on(
        ctx.owner(),
        ctx.authz().clone(),
        engine,
        crate::SpiiceServices::default(),
        ctx.caller().clone(),
    );
    let (started, receiver) = mpsc::unbounded_channel();
    let port = Arc::new(ControlledStore {
        owner: ctx.owner(),
        started,
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    // Keep the individual timeout beyond the call-wide deadline so only the batch bound can win.
    let service =
        OtherStoresService::new(port.clone()).with_timeout(DEFAULT_REMOTE_BATCH_DEADLINE * 2);
    ctx.try_insert_service(service)
        .expect("the fixture context holds no service");
    Fixture {
        ctx,
        port,
        receiver,
        local,
    }
}

async fn started_reads(
    call: &mut (impl Future<Output = Result<GetMemoriesOutput, ToolError>> + Unpin),
    receiver: &mut mpsc::UnboundedReceiver<StartedRead>,
    count: usize,
) -> Vec<StartedRead> {
    tokio::time::timeout(PROGRESS_BOUND, async {
        let mut started = Vec::with_capacity(count);
        while started.len() < count {
            tokio::select! {
                next = receiver.recv() => started.push(next.expect("read request")),
                result = &mut *call => panic!("batch ended before its reads started: {result:?}"),
            }
        }
        started
    })
    .await
    .expect("remote reads start concurrently")
}

fn memory(id: Uuid) -> RemoteMemory {
    RemoteMemory {
        writer: REMOTE_WRITER,
        schema_id: "remote/note".into(),
        title: Some("remote title".into()),
        body: "remote body".into(),
        tags: vec!["remote".into()],
        ..RemoteMemory::fixture(id)
    }
}

#[test]
fn batch_validates_the_selector_and_counts_ids_before_deduplication() {
    let ctx = ctx_for(UserId::new(Uuid::now_v7()), Vec::new());
    let id = crate::new_memory_uuid(0).to_string();
    let parse = serde_json::from_value::<GetMemoriesArgs>;
    let args = parse(serde_json::json!({"memories": [id]})).expect("default");
    assert_eq!(args.version, VersionSelector::Exact);
    for bad in [
        serde_json::json!({"memories": [id], "version": "latest"}),
        serde_json::json!({"memories": [id], "versions": "head"}),
    ] {
        assert!(parse(bad).is_err());
    }
    for memories in [
        vec![],
        vec![id.clone(), "invalid".to_owned()],
        vec![id; MAX_BATCH_GET_MEMORIES + 1],
    ] {
        let args = GetMemoriesArgs {
            memories,
            version: VersionSelector::Head,
        };
        assert!(matches!(
            args.requested(&ctx),
            Err(ToolError::InvalidInput(_))
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn slow_remote_batch_finishes_at_one_deadline() {
    let Fixture {
        ctx,
        port,
        mut receiver,
        local,
    } = fixture();
    let requested = (0..MAX_BATCH_GET_MEMORIES)
        .map(|_| crate::new_memory_uuid(1).to_string())
        .collect::<Vec<_>>();
    let call = get_memories(
        ctx,
        GetMemoriesArgs {
            memories: requested.clone(),
            version: VersionSelector::Exact,
        },
    );
    tokio::pin!(call);
    let started_at = tokio::time::Instant::now();
    let pending = started_reads(&mut call, &mut receiver, MAX_REMOTE_READS_PER_STORE).await;
    assert_eq!(
        port.active.load(Ordering::SeqCst),
        MAX_REMOTE_READS_PER_STORE
    );

    // Every started read stays pending; expire the batch after its positive start markers.
    tokio::time::advance(DEFAULT_REMOTE_BATCH_DEADLINE).await;
    let output = tokio::time::timeout(PROGRESS_BOUND, call)
        .await
        .expect("one deadline bounds the entire batch")
        .expect("unanswered reads are reported, not an error");
    assert_eq!(started_at.elapsed(), DEFAULT_REMOTE_BATCH_DEADLINE);
    assert!(output.memories.is_empty());
    assert!(output.missing.is_empty(), "a timeout is not an answer");
    assert_eq!(output.unanswered, requested);
    assert_eq!(port.peak.load(Ordering::SeqCst), MAX_REMOTE_READS_PER_STORE);
    assert_eq!(
        port.active.load(Ordering::SeqCst),
        0,
        "pending reads cancelled"
    );
    assert_eq!(
        *local.requested.lock().expect("local request log"),
        vec![Vec::<MemoryId>::new()]
    );
    drop(pending);
}

#[tokio::test(start_paused = true)]
/// #480: an answered "erased" or "not visible" is `missing`; a store that
/// failed, or answered for a different memory, said nothing about existence,
/// so its ids are `unanswered` (retryable), never `missing`. Asking whether the
/// missing local id is a Goal fails in this fixture, and changes nothing.
async fn batch_preserves_request_order_with_erased_missing_and_mismatched_unanswered() {
    let Fixture {
        ctx,
        port,
        mut receiver,
        local,
    } = fixture();
    let first = crate::new_memory_uuid(1);
    let local_found = local.memory.memory_id.into_inner();
    let local_missing = crate::new_memory_uuid(0);
    let second = crate::new_memory_uuid(2);
    let third = crate::new_memory_uuid(1);
    let mismatched = crate::new_memory_uuid(2);
    let erased = crate::new_memory_uuid(1);
    let failed = crate::new_memory_uuid(2);
    let requested = [
        first,
        local_found,
        local_missing,
        second,
        third,
        mismatched,
        first,
        erased,
        failed,
    ];
    let call = get_memories(
        ctx,
        GetMemoriesArgs {
            memories: requested.iter().map(ToString::to_string).collect(),
            version: VersionSelector::Exact,
        },
    );
    tokio::pin!(call);
    let started = started_reads(&mut call, &mut receiver, 6).await;
    for (id, at, answer) in started.into_iter().rev() {
        assert_eq!(at, ReadAt::Version);
        if id == failed {
            // Dropping the reply fails the read: the store did not answer.
            drop(answer);
            continue;
        }
        let reply = if id == erased {
            RemoteRead::Erased
        } else if id == mismatched {
            RemoteRead::Found(Box::new(memory(crate::new_memory_uuid(2))))
        } else {
            RemoteRead::Found(Box::new(memory(id)))
        };
        answer.send(reply).expect("waiting read");
    }
    let output = tokio::time::timeout(PROGRESS_BOUND, call)
        .await
        .expect("all replies were sent")
        .expect("batch read");
    assert_eq!(
        output
            .memories
            .iter()
            .map(|row| row.memory.as_str())
            .collect::<Vec<_>>(),
        [first, local_found, second, third]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        output.missing,
        [local_missing, erased]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    );
    assert!(output.goals.is_empty(), "{:?}", output.goals);
    assert_eq!(
        output.unanswered,
        [mismatched, failed]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    );
    // #655: remote space identifies the returned owner, independently of store routing.
    let owner = memory(first).owner.to_string();
    assert_eq!(
        output
            .memories
            .iter()
            .map(|row| row.space.as_str())
            .collect::<Vec<_>>(),
        [owner.as_str(), "current", owner.as_str(), owner.as_str()]
    );
    for row in output.memories {
        assert_eq!(row.requested_memory, None);
        assert_read_projection(&row, &local.memory);
    }
    assert_eq!(port.active.load(Ordering::SeqCst), 0);
    assert_eq!(
        *local.requested.lock().expect("local request log"),
        vec![vec![
            MemoryId::new(local_found),
            MemoryId::new(local_missing)
        ]]
    );
}

fn assert_read_projection(row: &GetMemoryOutput, local: &MemorySnapshot) {
    assert_eq!(row.kind, crate::EntityKind::Fact);
    assert_eq!(row.uri, Some(format!("proxiima://memory/{}", row.memory)));
    let writer = if row.memory == local.memory_id.into_inner().to_string() {
        assert_eq!(row.owner, local.owner.into_inner());
        assert_eq!(row.body.as_deref(), Some("local body"));
        assert_eq!(row.created_at, local.created_at);
        assert_eq!(row.occurred_at, Some(time::OffsetDateTime::UNIX_EPOCH));
        local.writer
    } else {
        let remote = memory(row.memory.parse().expect("remote UUID"));
        assert_eq!(row.owner, remote.owner.into_inner());
        assert_eq!(row.payload, remote.payload);
        assert_eq!(row.created_at, remote.created_at);
        assert_eq!(row.occurred_at, remote.occurred_at);
        assert_eq!(row.title.as_deref(), Some("remote title"));
        assert_eq!(row.body.as_deref(), Some("remote body"));
        assert_eq!(row.tags, ["remote"]);
        REMOTE_WRITER
    };
    assert_eq!((row.by, row.via), (writer.by, writer.via));
}

#[tokio::test(start_paused = true)]
async fn batch_heads_keep_their_inputs_and_never_retry_as_exact() {
    let Fixture {
        ctx,
        mut receiver,
        local,
        ..
    } = fixture();
    // The local port can serve this exact version but has no readable head.
    let no_head = local.memory.memory_id.into_inner();
    let [old, head, denied, erased, unavailable, wrong_store] =
        std::array::from_fn(|_| crate::new_memory_uuid(1));
    let requested = [
        old,
        no_head,
        denied,
        head,
        old,
        erased,
        unavailable,
        wrong_store,
    ];
    let args: GetMemoriesArgs = serde_json::from_value(serde_json::json!({
        "memories": requested, "version": "head"
    }))
    .expect("head selector");
    let call = get_memories(ctx, args);
    tokio::pin!(call);
    let started = started_reads(&mut call, &mut receiver, 6).await;
    for (id, at, answer) in started.into_iter().rev() {
        assert_eq!(at, ReadAt::SeriesHead);
        let reply = if id == unavailable {
            drop(answer);
            continue;
        } else if id == denied {
            RemoteRead::NotFound
        } else if id == erased {
            RemoteRead::Erased
        } else if id == wrong_store {
            RemoteRead::Found(Box::new(memory(crate::new_memory_uuid(2))))
        } else {
            RemoteRead::Found(Box::new(memory(head)))
        };
        answer.send(reply).expect("waiting read");
    }
    let output = call.await.expect("partial head read");
    assert_eq!(output.memories.len(), 2);
    for (row, input) in output.memories.iter().zip([old, head]) {
        assert_eq!(row.requested_memory, Some(input.to_string()));
        assert_eq!(row.memory, head.to_string());
        assert_read_projection(row, &local.memory);
    }
    assert_eq!(
        output.missing,
        [no_head, denied, erased].map(|id| id.to_string())
    );
    assert_eq!(
        output.unanswered,
        [unavailable, wrong_store].map(|id| id.to_string())
    );
    assert!(
        local
            .requested
            .lock()
            .expect("local request log")
            .is_empty()
    );
}
