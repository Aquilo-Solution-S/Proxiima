//! Issue #462 slice 3: the `OtherStores` port, end to end against Postgres
//! with an in-memory fake store.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use proxiima::host::{
    NextTurn, OtherStores, OtherStoresError, OtherStoresService, ReadAt, RemoteAncestors,
    RemoteAncestorsPage, RemoteBody, RemoteEdge, RemoteGraphRead, RemoteHit, RemoteMemory,
    RemoteRead, RemoteSearch, RemoteSearchResult, StoreCaller, StoreInfo, Turn, TurnCopy,
};
use proxiima::spiice::ResolvedMemorySpace;
use proxiima::{Proxiima, SpiiceServices};
use proxiima_core::verbs::query::{
    EntityKind, SearchMode, SearchOrder, SearchTimeBasis, SupersessionStatus, TagMatch,
};
use proxiima_core::{OwnerId, Role, UserId};
use uuid::Uuid;

use super::split_core_db::clone_split_core_db;
use super::{AgentMemoryApp, call_test_model_tool, read_test_model_resource, space_authz};

#[derive(Clone)]
enum Entry {
    Readable(Box<RemoteMemory>),
    /// Readable by this one person only; `NotFound` to everyone else.
    ReadableBy(UserId, Box<RemoteMemory>),
    Denied,
    Erased,
    /// The store fails the read instead of answering it.
    Unavailable,
    /// A turn, and what a search answers of it beside a memory's own fields.
    Turn(Box<RemoteMemory>, Turn, Vec<TurnCopy>),
}

#[derive(Default)]
struct FakeStore {
    entries: BTreeMap<Uuid, Entry>,
    name: String,
    delay: Option<Duration>,
    schema_ids: Vec<String>,
    degraded_to_lexical: bool,
    unsupported_search: Option<String>,
    /// The line a search answers after each turn named here.
    next_turns: BTreeMap<Uuid, NextTurn>,
}

/// In-memory stores. A `Denied` entry answers `NotFound`, exactly as a
/// store hides what the caller may not read.
#[derive(Default)]
struct FakeStores {
    stores: Mutex<BTreeMap<u16, FakeStore>>,
    searches: Mutex<Vec<(u16, RemoteSearch)>>,
    reads: Mutex<Vec<(OwnerId, UserId, Uuid)>>,
    graph_reads: Mutex<u32>,
}

fn remote_id(store: u16, key: &str) -> Uuid {
    let mut bytes = *Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()).as_bytes();
    bytes[10..12].copy_from_slice(&store.to_be_bytes());
    Uuid::from_bytes(bytes)
}

fn fact(handle: Uuid, body: &str) -> Box<RemoteMemory> {
    Box::new(RemoteMemory {
        schema_id: "remote/note".into(),
        payload: serde_json::json!({
            "external_id": handle,
            "measurement": {"value": 7, "unit": "items"}
        }),
        title: Some(format!("title of {handle}")),
        body: body.to_string(),
        tags: vec!["remote".into()],
        ..RemoteMemory::fixture(handle)
    })
}

fn dated_fact(handle: Uuid, body: &str, day: i64) -> Box<RemoteMemory> {
    Box::new(RemoteMemory {
        created_at: time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(day),
        ..*fact(handle, body)
    })
}

impl FakeStores {
    fn set_search_outcome(&self, store: u16, degraded: bool, refusal: Option<&str>) {
        let mut stores = self.stores.lock().expect("stores");
        let store = stores.get_mut(&store).expect("configured fake store");
        store.degraded_to_lexical = degraded;
        store.unsupported_search = refusal.map(str::to_owned);
    }

    fn searches(&self) -> Vec<(u16, RemoteSearch)> {
        self.searches.lock().expect("searches").clone()
    }

    fn take_reads(&self) -> Vec<(OwnerId, UserId, Uuid)> {
        std::mem::take(&mut *self.reads.lock().expect("reads"))
    }

    fn graph_reads(&self) -> u32 {
        *self.graph_reads.lock().expect("graph reads")
    }

    fn with(self, store: u16, handle: Uuid, entry: Entry) -> Self {
        self.stores
            .lock()
            .expect("lock")
            .entry(store)
            .or_default()
            .entries
            .insert(handle, entry);
        self
    }

    fn declares(self, store: u16, schema_id: &str) -> Self {
        self.stores
            .lock()
            .expect("lock")
            .entry(store)
            .or_default()
            .schema_ids
            .push(schema_id.into());
        self
    }

    fn follows(self, store: u16, handle: Uuid, next: NextTurn) -> Self {
        self.stores
            .lock()
            .expect("lock")
            .entry(store)
            .or_default()
            .next_turns
            .insert(handle, next);
        self
    }

    fn slow(self, store: u16, delay: Duration) -> Self {
        self.stores
            .lock()
            .expect("lock")
            .entry(store)
            .or_default()
            .delay = Some(delay);
        self
    }

    fn rename(&self, store: u16, name: &str) {
        self.stores
            .lock()
            .expect("lock")
            .get_mut(&store)
            .expect("store")
            .name = name.into();
    }

    fn put(&self, store: u16, handle: Uuid, entry: Entry) {
        self.stores
            .lock()
            .expect("lock")
            .get_mut(&store)
            .expect("store")
            .entries
            .insert(handle, entry);
    }

    fn erase(&self, store: u16, handle: Uuid) {
        self.stores
            .lock()
            .expect("lock")
            .get_mut(&store)
            .expect("store")
            .entries
            .insert(handle, Entry::Erased);
    }
}

impl OtherStores for FakeStores {
    fn stores<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
        Box::pin(async move {
            Ok(self
                .stores
                .lock()
                .expect("lock")
                .iter()
                .map(|(number, store)| StoreInfo {
                    number: *number,
                    name: store.name.clone(),
                    description: format!("fake store {number}"),
                    schema_ids: store.schema_ids.clone(),
                })
                .collect())
        })
    }

    fn search<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        store: u16,
        args: &'a RemoteSearch,
    ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
        Box::pin(async move {
            self.searches
                .lock()
                .expect("searches")
                .push((store, args.clone()));
            let (delay, mut hits, degraded_to_lexical) = {
                let stores = self.stores.lock().expect("lock");
                let fake = stores
                    .get(&store)
                    .ok_or(OtherStoresError::UnknownStore(store))?;
                if let Some(reason) = &fake.unsupported_search {
                    return Err(OtherStoresError::UnsupportedSearch(reason.clone()));
                }
                let hits: Vec<RemoteHit> = fake
                    .entries
                    .values()
                    .filter_map(|entry| match entry {
                        Entry::Readable(memory) => Some((memory, None, Vec::new())),
                        Entry::Turn(memory, turn, copies) => {
                            Some((memory, Some(turn.clone()), copies.clone()))
                        }
                        _ => None,
                    })
                    .filter(|(memory, turn, _)| remote_matches(memory, turn.as_ref(), args))
                    .map(|(memory, turn, copies)| RemoteHit {
                        owner: memory.owner,
                        writer: memory.writer,
                        kind: memory.kind,
                        schema_id: memory.schema_id.clone(),
                        snippet: memory.body.clone(),
                        created_at: memory.created_at,
                        tags: memory.tags.clone(),
                        body: args.include_body.then(|| RemoteBody {
                            text: memory.body.clone(),
                            truncated: false,
                        }),
                        title: memory.title.clone(),
                        occurred_at: memory.occurred_at,
                        turn,
                        copies,
                        next_turn: fake.next_turns.get(&memory.handle).cloned(),
                        ..RemoteHit::fixture(memory.handle)
                    })
                    .collect();
                (fake.delay, hits, fake.degraded_to_lexical)
            };
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            if matches!(args.order, SearchOrder::Recency) {
                hits.sort_by_key(|hit| {
                    let at = args.time_of(hit.turn.as_ref(), hit.occurred_at, hit.created_at);
                    std::cmp::Reverse((at, hit.handle))
                });
            }
            Ok(RemoteSearchResult {
                hits,
                degraded_to_lexical,
                neighbor_edges: Vec::new(),
            })
        })
    }

    fn read<'a>(
        &'a self,
        caller: StoreCaller<'a>,
        handle: Uuid,
        at: ReadAt,
    ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
        Box::pin(async move {
            self.reads
                .lock()
                .expect("reads")
                .push((caller.owner, caller.authz.subject(), handle));
            let stores = self.stores.lock().expect("lock");
            let fake = stores.get(&proxiima_core::memory_store_number(handle));
            let entry = fake.and_then(|fake| fake.entries.get(&handle).cloned());
            if matches!(entry, Some(Entry::Unavailable)) {
                return Err(OtherStoresError::Unavailable("store is down".into()));
            }
            let entry = match entry {
                Some(Entry::ReadableBy(person, memory)) if person == caller.authz.subject() => {
                    Some(Entry::Readable(memory))
                }
                Some(Entry::ReadableBy(..)) => Some(Entry::Denied),
                Some(Entry::Turn(memory, ..)) => Some(Entry::Readable(memory)),
                entry => entry,
            };
            Ok(match entry {
                Some(Entry::Readable(memory)) => RemoteRead::Found(match at {
                    ReadAt::Version => memory,
                    // The newest version of the series the caller may read.
                    ReadAt::SeriesHead => fake
                        .into_iter()
                        .flat_map(|fake| fake.entries.values())
                        .filter_map(|entry| match entry {
                            Entry::Readable(version) if version.series == memory.series => {
                                Some(version)
                            }
                            _ => None,
                        })
                        .max_by_key(|version| (version.created_at, version.handle))
                        .cloned()
                        .unwrap_or(memory),
                }),
                Some(Entry::Erased) => RemoteRead::Erased,
                Some(
                    Entry::Denied | Entry::ReadableBy(..) | Entry::Unavailable | Entry::Turn(..),
                )
                | None => RemoteRead::NotFound,
            })
        })
    }

    fn neighbor_edges<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _id: Uuid,
        _scope: proxiima_core::EdgeScope,
    ) -> BoxFuture<'a, Result<RemoteGraphRead<Vec<RemoteEdge>>, OtherStoresError>> {
        Box::pin(async move {
            *self.graph_reads.lock().expect("graph reads") += 1;
            Err(OtherStoresError::Unavailable(
                "neighbor edges not served".into(),
            ))
        })
    }

    fn ancestors<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _id: Uuid,
        _page: &'a RemoteAncestorsPage,
    ) -> BoxFuture<'a, Result<RemoteGraphRead<RemoteAncestors>, OtherStoresError>> {
        Box::pin(async move {
            *self.graph_reads.lock().expect("graph reads") += 1;
            Err(OtherStoresError::Unavailable("ancestors not served".into()))
        })
    }
}

fn remote_matches(memory: &RemoteMemory, turn: Option<&Turn>, args: &RemoteSearch) -> bool {
    let at = args.time_of(turn, memory.occurred_at, memory.created_at);
    args.query
        .as_ref()
        .is_none_or(|query| memory.body.contains(query))
        && args.kind.is_none_or(|kind| memory.kind == kind)
        && args
            .schema_id
            .as_ref()
            .is_none_or(|schema| &memory.schema_id == schema)
        && !args
            .exclude_schema_ids
            .iter()
            .any(|schema| schema == &memory.schema_id)
        && args.since.is_none_or(|since| at >= Some(since))
        && args
            .until
            .is_none_or(|until| at.is_some_and(|at| at <= until))
        && (args.tags.is_empty()
            || match args.tag_match {
                TagMatch::Any => args.tags.iter().any(|tag| memory.tags.contains(tag)),
                TagMatch::All => args.tags.iter().all(|tag| memory.tags.contains(tag)),
            })
}

fn surroundings_nodes(page: &serde_json::Value) -> BTreeMap<String, serde_json::Value> {
    page["nodes"]
        .as_array()
        .expect("surroundings nodes")
        .iter()
        .map(|node| {
            (
                node["id"].as_str().expect("node id").to_owned(),
                node.clone(),
            )
        })
        .collect()
}

fn surroundings_edges(
    page: &serde_json::Value,
) -> std::collections::BTreeSet<(String, String, String)> {
    page["edges"]
        .as_array()
        .expect("surroundings edges")
        .iter()
        .map(|edge| {
            (
                edge["source"].as_str().expect("source").to_owned(),
                edge["target"].as_str().expect("target").to_owned(),
                edge["field"].as_str().expect("field").to_owned(),
            )
        })
        .collect()
}

fn surroundings_hides(page: &serde_json::Value, id: &str, title: &str) {
    use base64::Engine as _;

    let rendered = page.to_string();
    assert!(!rendered.contains(id), "unreadable id escaped: {page}");
    assert!(
        !rendered.contains(title),
        "unreadable title escaped: {page}"
    );
    if let Some(cursor) = page["next_cursor"].as_str() {
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(cursor)
            .expect("a cursor is base64url");
        let decoded = String::from_utf8(decoded).expect("a cursor is JSON");
        assert!(!decoded.contains(id), "unreadable id escaped in cursor");
        assert!(
            !decoded.contains(title),
            "unreadable title escaped in cursor"
        );
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one real-PG graph proves caller authority, both directions, depth and complete paging"
)]
async fn goal_surroundings_reads_both_ways_pages_and_hides_unreadable_leaves() {
    use super::goal_evidence_kinds::handle_of;

    let split_db = clone_split_core_db("proxiima_goal_surroundings")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let author = OwnerId::from(UserId::new(Uuid::now_v7()));
        let viewer = OwnerId::from(UserId::new(Uuid::now_v7()));
        let shared = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
        let remote = remote_id(1, "goal-surroundings-remote");
        let remote_fact = fact(remote, "basis on another store");
        let remote_owner = remote_fact.owner;
        let fake = Arc::new(FakeStores::default().with(1, remote, Entry::Readable(remote_fact)));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .platform_database_url(split_db.platform_url())
                    .store_number(0)
                    .owner(author)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let author_authz = super::stored(split_db.name(), space_authz(author, vec![author, shared], Role::admin())).await?;
        let write = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, author_authz.clone(), author, name, args)
        };
        let hidden_title = "personal evidence must stay unnamed";
        let hidden = handle_of(
            &write(
                "core_remember",
                serde_json::json!({"title": hidden_title, "body": hidden_title}),
            )
            .await?,
        )?;
        let mut facts = Vec::new();
        for title in ["first shared evidence", "second shared evidence"] {
            facts.push(handle_of(
                &write(
                    "core_remember",
                    serde_json::json!({"space": shared.to_string(), "title": title, "body": title}),
                )
                .await?,
            )?);
        }
        let motivation = handle_of(
            &write(
                "core_interpret",
                serde_json::json!({
                    "space": shared.to_string(), "claim": "the evidence motivates this Goal",
                    "confidence": 80, "subjects": [facts[0]],
                }),
            )
            .await?,
        )?;
        let goal = handle_of(
            &write(
                "core_goal",
                serde_json::json!({
                    "action": "set", "space": shared.to_string(), "schema_id": "core/simple-text-v1",
                    "title": "surrounded Goal", "text": "follow the evidence", "body": {},
                    "evidence": [facts[0], facts[1], hidden], "motivated_by": [motivation],
                    "idempotency_key": "surroundings-goal",
                }),
            )
            .await?,
        )?;
        let decomposed = write(
            "core_goal",
            serde_json::json!({
                "action": "decompose", "space": shared.to_string(), "goal": goal,
                "children": [{"schema_id": "core/simple-text-v1", "title": "child Goal",
                    "text": "one part of the Goal", "body": {}}],
                "idempotency_key": "surroundings-child",
            }),
        )
        .await?;
        let child = handle_of(&decomposed["children"][0])?;
        let mut guided = Vec::new();
        for (claim, subjects) in [
            ("guided cross-store thought", serde_json::json!([facts[0], remote])),
            ("second guided thought", serde_json::json!([facts[1]])),
        ] {
            guided.push(handle_of(
                &write(
                    "core_interpret",
                    serde_json::json!({
                        "space": shared.to_string(), "claim": claim, "confidence": 80,
                        "subjects": subjects, "guided_by": [goal],
                    }),
                )
                .await?,
            )?);
        }
        let other_goal = handle_of(
            &write(
                "core_goal",
                serde_json::json!({
                    "action": "set", "space": shared.to_string(), "schema_id": "core/simple-text-v1",
                    "title": "unrelated Goal", "text": "outside the surroundings", "body": {},
                    "idempotency_key": "surroundings-other-goal",
                }),
            )
            .await?,
        )?;
        drop(fake.take_reads());
        let viewer_authz = space_authz(viewer, vec![viewer, shared], Role::viewer())
            .with_tool_scope(super::palette_of(&["resource:goal-surroundings"]));
        let read = |args: serde_json::Value| {
            let goal = args["goal"].as_str().expect("Goal selector");
            let mut uri = reqwest::Url::parse(&format!("proxiima://goal/{goal}/surroundings"))
                .expect("surroundings URI");
            for (key, value) in args.as_object().expect("read selectors") {
                if key != "goal" {
                    let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                    uri.query_pairs_mut().append_pair(key, &value);
                }
            }
            let authz = viewer_authz.clone();
            let tools = &tools;
            async move { read_test_model_resource(tools, authz, viewer, uri.as_str()).await }
        };
        let whole = read(serde_json::json!({"goal": goal, "depth": 2, "limit": 50})).await?;
        assert_eq!(whole["goal"], goal);
        assert_eq!(whole["unreadable"], 1, "{whole}");
        assert_eq!(whole["unanswered"], serde_json::json!([]), "{whole}");
        assert_eq!(whole["has_more"], false, "{whole}");
        assert!(whole["next_cursor"].is_null(), "{whole}");
        surroundings_hides(&whole, &hidden, hidden_title);
        assert!(!whole.to_string().contains(&other_goal), "{whole}");
        let nodes = surroundings_nodes(&whole);
        let remote_text = remote.to_string();
        let expected_nodes: std::collections::BTreeSet<_> = [
            goal.clone(), child.clone(), facts[0].clone(), facts[1].clone(),
            motivation.clone(), guided[0].clone(), guided[1].clone(), remote_text.clone(),
        ].into_iter().collect();
        assert_eq!(nodes.keys().cloned().collect::<std::collections::BTreeSet<_>>(), expected_nodes);
        for (id, node) in &nodes {
            let expected_distance = if id == &goal { 0 } else if id == &remote_text { 2 } else { 1 };
            assert_eq!(node["distance"], expected_distance, "{node}");
            assert_eq!(node["store"], u16::from(id == &remote_text), "{node}");
            let expected_owner = if id == &remote_text { remote_owner } else { shared };
            assert_eq!(node["owner"], expected_owner.to_string(), "{node}");
        }
        assert!(nodes.values().all(|node| node.get("uri").is_none()), "surroundings alone cannot open detail resources");
        assert!(whole["children"][0].get("uri").is_none());
        assert_eq!(nodes[&goal]["kind"], "Goal");
        assert_eq!(nodes[&child]["kind"], "Goal");
        assert_eq!(nodes[&remote_text]["kind"], "Fact");
        assert_eq!(fake.take_reads(), [(viewer, viewer.as_user(), remote)], "only the remote leaf is read, as the viewer");

        let expected_edges: std::collections::BTreeSet<_> = [
            (goal.clone(), facts[0].clone(), "evidence_t"),
            (goal.clone(), facts[1].clone(), "evidence_t"),
            (goal.clone(), motivation.clone(), "motivated_by"),
            (child.clone(), goal.clone(), "dependency_t"),
            (motivation.clone(), facts[0].clone(), "refs"),
            (guided[0].clone(), goal.clone(), "guided_by"),
            (guided[0].clone(), facts[0].clone(), "refs"),
            (guided[0].clone(), remote_text.clone(), "reference"),
            (guided[1].clone(), goal.clone(), "guided_by"),
            (guided[1].clone(), facts[1].clone(), "refs"),
        ].into_iter().map(|(source, target, field)| (source, target, field.to_owned())).collect();
        assert_eq!(surroundings_edges(&whole), expected_edges, "{whole}");

        let detail_authz = space_authz(viewer, vec![viewer, shared], Role::viewer());
        let linked = read_test_model_resource(&tools, detail_authz.clone(), viewer, &format!("proxiima://goal/{goal}/surroundings?depth=2")).await?;
        let linked_nodes = surroundings_nodes(&linked);
        let uri = linked_nodes[&remote_text]["uri"].as_str().ok_or("remote URI")?;
        assert_eq!(uri, format!("proxiima://memory/{remote_text}"));
        let detail = read_test_model_resource(&tools, detail_authz, viewer, uri).await?;
        assert_eq!(detail["memory"], remote_text);
        assert_eq!(detail["kind"], "Fact");
        assert_eq!(fake.take_reads(), [(viewer, viewer.as_user(), remote); 2]);
        let shallow = read(serde_json::json!({"goal": goal, "depth": 1})).await?;
        assert_eq!(read(serde_json::json!({"goal": goal})).await?, shallow);
        assert!(!surroundings_nodes(&shallow).contains_key(&remote_text), "{shallow}");
        assert!(fake.take_reads().is_empty(), "a depth-one read never reaches the other store");
        let (mut shallow_nodes, mut shallow_edges) = (BTreeMap::new(), std::collections::BTreeSet::new());
        let mut shallow_cursor: Option<String> = None;
        for _ in 0..16 {
            let mut args = serde_json::json!({"goal": goal, "depth": 1, "limit": 2});
            if let Some(cursor) = &shallow_cursor { args["cursor"] = cursor.clone().into(); }
            let page = read(args).await?;
            shallow_nodes.extend(surroundings_nodes(&page));
            shallow_edges.extend(surroundings_edges(&page));
            shallow_cursor = page["next_cursor"].as_str().map(str::to_owned);
            if shallow_cursor.is_none() { break; }
        }
        assert!(shallow_cursor.is_none(), "depth one pages to its end");
        assert_eq!(shallow_nodes, surroundings_nodes(&shallow), "the default page and two-pin pages name the same nodes");
        assert_eq!(shallow_edges, surroundings_edges(&shallow), "and the same pins");

        let first = read(serde_json::json!({"goal": goal, "depth": 2, "limit": 6})).await?;
        assert_eq!(first["has_more"], true, "{first}");
        let cursor = first["next_cursor"].as_str().ok_or("continuation")?;
        let second = read(serde_json::json!({"goal": goal, "depth": 2, "limit": 6, "cursor": cursor})).await?;
        assert_eq!(second["has_more"], false, "{second}");
        assert!(second["next_cursor"].is_null(), "{second}");
        let mut paged_nodes = BTreeMap::new();
        let mut paged_edges = std::collections::BTreeSet::new();
        let mut unreadable = 0;
        for page in [&first, &second] {
            surroundings_hides(page, &hidden, hidden_title);
            paged_nodes.extend(surroundings_nodes(page));
            let edges = surroundings_edges(page);
            assert!(edges.len() <= 6, "{page}");
            for edge in edges { assert!(paged_edges.insert(edge), "no repeated pin across pages"); }
            unreadable += page["unreadable"].as_u64().ok_or("unreadable count")?;
        }
        assert_eq!(paged_nodes, nodes, "two calls answer every readable Brick");
        assert_eq!(paged_edges, expected_edges, "two calls answer every readable pin");
        assert_eq!(unreadable, 1);

        for args in [
            serde_json::json!({"goal": goal, "depth": 0}),
            serde_json::json!({"goal": goal, "depth": 9}),
            serde_json::json!({"goal": goal, "limit": 0}),
            serde_json::json!({"goal": goal, "expand_neighbors": true}),
            serde_json::json!({"goal": goal, "cursor": "not-a-cursor"}),
            serde_json::json!({"goal": goal, "depth": 1, "cursor": cursor}),
            serde_json::json!({"goal": other_goal, "depth": 2, "cursor": cursor}),
        ] {
            let refused = read(args).await.expect_err("invalid read selector refuses");
            assert_eq!(refused.kind(), proxiima::CoreMcpErrorKind::InvalidInput, "{refused}");
        }

        fake.put(1, remote, Entry::Denied);
        let denied = read(serde_json::json!({"goal": goal, "depth": 2})).await?;
        assert_eq!(denied["unreadable"], 2, "{denied}");
        surroundings_hides(&denied, &remote_text, "basis on another store");
        fake.put(1, remote, Entry::Unavailable);
        let unavailable = read(serde_json::json!({"goal": goal, "depth": 2})).await?;
        assert_eq!(unavailable["unreadable"], 1, "{unavailable}");
        assert_eq!(unavailable["unanswered"], serde_json::json!([
            {"store": 1, "reason": "store unavailable", "count": 1}
        ]), "{unavailable}");
        surroundings_hides(&unavailable, &remote_text, "basis on another store");
        assert_eq!(fake.graph_reads(), 0, "another store's memory is a leaf");
        built.shutdown().await;
        Ok(())
    }.await;
    result.expect("Goal surroundings workflow failed");
}

/// Rows of the derived-memory tables, counted as the platform role.
async fn row_counts(platform_url: &str) -> (i64, i64) {
    let pool = sqlx::PgPool::connect(platform_url)
        .await
        .expect("platform pool");
    let mut tx = pool.begin().await.expect("tx");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await
        .expect("platform scope");
    let memories: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory")
        .fetch_one(&mut *tx)
        .await
        .expect("count memory");
    let external: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory_external_origin")
            .fetch_one(&mut *tx)
            .await
            .expect("count external origins");
    tx.rollback().await.expect("rollback");
    pool.close().await;
    (memories, external)
}

/// The edge kind recorded for `(t, memory)` in `memory_external_origin`,
/// read as the platform role (#480).
async fn external_edge_kind(platform_url: &str, t: &str, memory: Uuid) -> String {
    let pool = sqlx::PgPool::connect(platform_url)
        .await
        .expect("platform pool");
    let mut tx = pool.begin().await.expect("tx");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await
        .expect("platform scope");
    let kind: String = sqlx::query_scalar(
        "SELECT edge_kind FROM proxiima_core.memory_external_origin WHERE t = $1 AND memory = $2",
    )
    .bind(t.parse::<Uuid>().expect("t"))
    .bind(memory)
    .fetch_one(&mut *tx)
    .await
    .expect("external edge kind");
    tx.rollback().await.expect("rollback");
    pool.close().await;
    kind
}

async fn set_external_edge_kind(platform_url: &str, t: &str, memory: Uuid, kind: &str) {
    let pool = sqlx::PgPool::connect(platform_url)
        .await
        .expect("platform pool");
    let mut tx = pool.begin().await.expect("tx");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await
        .expect("platform scope");
    sqlx::query(
        "UPDATE proxiima_core.memory_external_origin SET edge_kind = $3 WHERE t = $1 AND memory = $2",
    )
    .bind(t.parse::<Uuid>().expect("t"))
    .bind(memory)
    .bind(kind)
    .execute(&mut *tx)
    .await
    .expect("flip edge kind");
    tx.commit().await.expect("commit");
    pool.close().await;
}

fn edge_kind(lineage: &serde_json::Value, source: &str, target: Uuid) -> Option<String> {
    lineage["edges"]
        .as_array()?
        .iter()
        .find(|edge| edge["source"] == source && edge["target"] == target.to_string())
        .and_then(|edge| edge["kind"].as_str().map(str::to_owned))
}

fn node(lineage: &serde_json::Value, memory: impl AsRef<str>) -> Option<&serde_json::Value> {
    lineage["nodes"]
        .as_array()?
        .iter()
        .find(|node| node["memory"] == memory.as_ref())
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one end-to-end story: refuse, derive, walk, erase
async fn derive_from_a_local_and_a_remote_fact_names_both_and_survives_remote_erasure() {
    let split_db = clone_split_core_db("proxiima_other_stores_derive")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    remote_id(1, "fact-1"),
                    Entry::Readable(fact(remote_id(1, "fact-1"), "remote basis")),
                )
                .with(1, remote_id(1, "secret"), Entry::Denied),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());

        let local = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({"title":"local fact","body":"local basis","tags":[]}),
        )
        .await?;
        let local_handle = local["handle"].as_str().expect("handle").to_string();

        // A remote Fact the caller cannot read refuses the whole derive
        // before any write.
        let before = row_counts(&platform_url).await;
        let refused = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "unreadable basis",
                "body": "must not land",
                "source_handles": [local_handle, remote_id(1, "secret").to_string()],
                "model_id": "test-model"
            }),
        )
        .await
        .expect_err("an unreadable remote origin refuses");
        assert!(
            refused
                .to_string()
                .contains(&remote_id(1, "secret").to_string()),
            "{refused}"
        );
        assert_eq!(row_counts(&platform_url).await, before, "zero rows written");

        // Remote sources alone are not a derivation of this store.
        let alone = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "remote only",
                "body": "must not land either",
                "source_handles": [remote_id(1, "fact-1").to_string()],
                "model_id": "test-model"
            }),
        )
        .await
        .expect_err("remote-only sources refuse");
        assert!(
            alone
                .to_string()
                .contains("at least one memory of this store"),
            "{alone}"
        );
        assert_eq!(row_counts(&platform_url).await, before);

        let derived = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "cross-store pattern",
                "body": "local and remote agree",
                "source_handles": [local_handle, remote_id(1, "fact-1").to_string()],
                "model_id": "test-model"
            }),
        )
        .await?;
        let abstraction = derived["handle"].as_str().expect("handle").to_string();
        assert_eq!(derived["edge_count"], serde_json::json!(2), "{derived}");
        assert_eq!(row_counts(&platform_url).await.1, before.1 + 1);

        fake.rename(1, "renamed-wiki");
        let lineage_uri = format!("proxiima://memory/{abstraction}/lineage");
        let lineage = read_test_model_resource(&tools, authz.clone(), owner, &lineage_uri).await?;
        assert!(node(&lineage, &local_handle).is_some(), "{lineage}");
        let remote =
            node(&lineage, remote_id(1, "fact-1").to_string()).expect("remote origin node");
        assert_eq!(remote["store"], 1);
        assert_eq!(remote["kind"], "Fact");
        assert!(remote.get("status").is_none(), "{remote}");
        // The node names the owner the store reported.
        let reported = RemoteMemory::fixture(remote_id(1, "fact-1")).owner;
        assert_eq!(remote["space"], reported.to_string(), "{remote}");
        // #480: a remote source of a derivation is an origin.
        assert_eq!(
            external_edge_kind(&platform_url, &abstraction, remote_id(1, "fact-1")).await,
            "origin"
        );
        assert_eq!(
            edge_kind(&lineage, &abstraction, remote_id(1, "fact-1")).as_deref(),
            Some("origin"),
            "{lineage}"
        );
        let edges = lineage["edges"].as_array().expect("edges");
        for target in [local_handle.clone(), remote_id(1, "fact-1").to_string()] {
            assert!(
                edges
                    .iter()
                    .any(|edge| edge["source"] == abstraction.as_str() && edge["target"] == target),
                "edge to {target}: {lineage}"
            );
        }

        // The store erases its Fact: the walk renders an erased target that
        // names no memory, and the Abstraction still reads.
        fake.erase(1, remote_id(1, "fact-1"));
        let lineage = read_test_model_resource(&tools, authz.clone(), owner, &lineage_uri).await?;
        let erased = node(&lineage, "erased target").expect("erased node");
        assert_eq!(erased["status"], "erased");
        assert_eq!(erased["space"], serde_json::Value::Null, "{erased}");
        assert!(erased.get("store").is_none(), "{erased}");
        assert!(
            !lineage
                .to_string()
                .contains(&remote_id(1, "fact-1").to_string()),
            "{lineage}"
        );
        let read = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{abstraction}"),
        )
        .await?;
        assert_eq!(read["body"], "local and remote agree");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("cross-store derive test failed");
}

async fn assert_remote_and_batch_reads(
    tools: &proxiima::CoreMcpTools,
    authz: proxiima::AuthzContext,
    owner: OwnerId,
    local: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = dated_fact(remote_id(2, "c1"), "zebra account in the crm", 2);
    assert_ne!(expected.owner, owner);
    assert_ne!(expected.owner.into_inner(), expected.writer.by);
    assert_ne!(expected.occurred_at, Some(expected.created_at));
    let occurred_at = expected
        .occurred_at
        .expect("a Fact has an occurrence time")
        .format(&time::format_description::well_known::Rfc3339)?;
    // The UUID alone routes the read through the port.
    let remote = read_test_model_resource(
        tools,
        authz.clone(),
        owner,
        &format!("proxiima://memory/{}", remote_id(2, "c1")),
    )
    .await?;
    assert_eq!(remote["memory"], remote_id(2, "c1").to_string());
    assert_eq!(remote["owner"], serde_json::json!(expected.owner));
    assert_eq!(remote["space"], expected.owner.to_string());
    assert_eq!(remote["payload"], expected.payload);
    assert_eq!(remote["occurred_at"], occurred_at);
    assert_eq!(
        remote["created_at"],
        expected
            .created_at
            .format(&time::format_description::well_known::Rfc3339)?
    );
    assert_eq!(remote["body"], "zebra account in the crm");
    let batch = read_test_model_resource(
        tools,
        authz.clone(),
        owner,
        &format!(
            "proxiima://memories?ids={},{},{},{}",
            local,
            remote_id(1, "w1"),
            remote_id(2, "c1"),
            remote_id(2, "absent")
        ),
    )
    .await?;
    assert_eq!(batch["memories"].as_array().expect("memories").len(), 3);
    assert_eq!(batch["memories"][0]["memory"], local);
    assert_eq!(batch["memories"][0]["owner"], serde_json::json!(owner));
    assert_eq!(batch["memories"][0]["space"], "current");
    assert_eq!(
        batch["memories"][1]["memory"],
        remote_id(1, "w1").to_string()
    );
    assert_eq!(
        batch["memories"][2]["memory"],
        remote_id(2, "c1").to_string()
    );
    assert_eq!(batch["memories"][2], remote);
    let expected = dated_fact(remote_id(1, "w1"), "zebra crossing in the wiki", 3);
    assert_eq!(
        batch["memories"][1]["owner"],
        serde_json::json!(expected.owner)
    );
    assert_eq!(batch["memories"][1]["space"], expected.owner.to_string());
    assert_eq!(batch["memories"][1]["payload"], expected.payload);
    assert_eq!(batch["memories"][1]["occurred_at"], occurred_at);
    assert_eq!(
        batch["missing"],
        serde_json::json!([remote_id(2, "absent")])
    );
    assert_eq!(batch["unanswered"], serde_json::json!([]));

    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture, one fan-out, every assertion on its result
async fn search_fans_out_tags_stores_and_reports_the_slow_one_unanswered() {
    let split_db = clone_split_core_db("proxiima_other_stores_search")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    remote_id(1, "w1"),
                    Entry::Readable(dated_fact(
                        remote_id(1, "w1"),
                        "zebra crossing in the wiki",
                        3,
                    )),
                )
                .with(
                    2,
                    remote_id(2, "c1"),
                    Entry::Readable(dated_fact(
                        remote_id(2, "c1"),
                        "zebra account in the crm",
                        2,
                    )),
                )
                .with(
                    3,
                    remote_id(3, "s1"),
                    Entry::Readable(fact(remote_id(3, "s1"), "zebra that never arrives")),
                )
                .slow(3, Duration::from_secs(5)),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .services(SpiiceServices::with(
                        OtherStoresService::new(fake.clone())
                            .with_timeout(Duration::from_millis(300)),
                    ))
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let local = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({"title":"zebra","body":"a local zebra fact","tags":[]}),
        )
        .await?;

        let found = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","mode":"lexical"}),
        )
        .await?;
        let memories = found["memories"].as_array().expect("memories");
        let stores: std::collections::BTreeSet<u64> = memories
            .iter()
            .map(|hit| hit["store"].as_u64().expect("every hit names its store"))
            .collect();
        assert_eq!(stores, [0, 1, 2].into_iter().collect(), "{found}");
        assert!(
            memories
                .iter()
                .any(|hit| hit["memory"] == remote_id(1, "w1").to_string())
        );
        let slow = serde_json::json!([{"store": 3, "why": "deadline has elapsed"}]);
        assert_eq!(found["unanswered"], slow, "{found}");
        assert_eq!(found["ranking"], "rank");

        // An explicit selection searches only what it names.
        let only_wiki = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","mode":"lexical","stores":[1]}),
        )
        .await?;
        let memories = only_wiki["memories"].as_array().expect("memories");
        assert_eq!(memories.len(), 1, "{only_wiki}");
        assert_eq!(memories[0]["memory"], remote_id(1, "w1").to_string());

        assert_remote_and_batch_reads(
            &tools,
            authz.clone(),
            owner,
            local["handle"].as_str().expect("local UUID"),
        )
        .await?;

        assert_remote_search_intent(&tools, &authz, owner, &fake).await?;

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("search fan-out test failed");
}

/// A turn of another store, its words in the payload and not in the body.
fn remote_turn(handle: Uuid, conversation: &str, text: &str) -> Box<RemoteMemory> {
    Box::new(RemoteMemory {
        schema_id: "core/utterance-v1".into(),
        payload: serde_json::json!({
            "speaker": "agent", "conversation_id": conversation, "text": text
        }),
        created_at: time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(9),
        ..*fact(handle, text)
    })
}

/// Another store's turns stand apart as this store's do, each with the `turn`
/// a read by handle shows and the copies its store joined. A store that sends
/// no `turn` loses its turns and is named, and its notes stay, so a hit without
/// `turn` is no turn, in a listing too.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture: apart, named, listed, and an older store
async fn another_stores_turns_stand_apart_and_carry_their_turn() {
    let split_db = clone_split_core_db("proxiima_other_stores_turns")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let (note, turn, fork) = (remote_id(1, "n"), remote_id(1, "t"), remote_id(1, "f"));
        let copies = vec![TurnCopy {
            memory: fork,
            conversation_id: "codex/far-fork".into(),
        }];
        let said: Turn = serde_json::from_value(serde_json::json!({
            "speaker": "agent", "conversation_id": "codex/far", "tool": "codex",
            "said_at": "1969-12-31T00:00:00Z"
        }))?;
        let fake = Arc::new(
            FakeStores::default()
                .with(1, note, Entry::Readable(fact(note, "a zebra note")))
                .with(
                    1,
                    turn,
                    Entry::Turn(
                        remote_turn(turn, "codex/far", "a zebra turn"),
                        said,
                        copies.clone(),
                    ),
                )
                .declares(1, "core/utterance-v1"),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .services(SpiiceServices::with(OtherStoresService::new(fake.clone())))
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, name, args)
        };
        let ids = |list: &serde_json::Value| -> std::collections::BTreeSet<String> {
            list.as_array()
                .expect("a list")
                .iter()
                .map(|hit| hit["memory"].as_str().expect("memory").to_owned())
                .collect()
        };
        let set = |ids: &[&str]| -> std::collections::BTreeSet<String> {
            ids.iter().map(|id| (*id).to_owned()).collect()
        };
        let (note, turn_id) = (note.to_string(), turn.to_string());
        let local = call(
            "core_record_utterance",
            serde_json::json!({"speaker": "user", "conversation_id": "grok/near",
                "text": "a zebra nearby"}),
        )
        .await?;
        let local = local["handle"].as_str().ok_or("handle")?.to_owned();
        let query = serde_json::json!({"query": "zebra", "mode": "lexical", "limit": 5});

        let found = call("core_search_memories", query.clone()).await?;
        assert_eq!(ids(&found["memories"]), set(&[&note]), "{found}");
        assert_eq!(found["unanswered"], serde_json::json!([]), "{found}");
        let turns = &found["conversations"]["turns"];
        assert_eq!(ids(turns), set(&[&local, &turn_id]), "{found}");
        let by_handle = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{turn_id}"),
        )
        .await?;
        let far = turns
            .as_array()
            .and_then(|turns| turns.iter().find(|hit| hit["store"] == 1))
            .ok_or("the far turn")?;
        assert_eq!(far["turn"], by_handle["turn"], "{far}");
        assert_eq!(far["turn"]["tool"], "codex", "{far}");
        assert_eq!(far["turn"]["said_at"], by_handle["occurred_at"], "{far}");
        assert_eq!(far.get("title"), None, "a turn begins with it: {far}");
        assert_eq!(far["copies"], serde_json::json!(copies), "{far}");
        // Two questions to the store: the memories without the turns, then
        // the turns alone.
        let mut asked: Vec<_> = fake
            .searches()
            .into_iter()
            .map(|(_, request)| (request.schema_id, request.exclude_schema_ids, request.limit))
            .collect();
        asked.sort();
        let turns_schema = "core/utterance-v1".to_owned();
        assert_eq!(
            asked,
            [
                (None, vec![turns_schema.clone()], 5),
                (Some(turns_schema.clone()), Vec::new(), 20)
            ]
        );

        // Named, and in a listing, they stand among the memories, each with
        // its `turn`; the note has none.
        let mut named = query.clone();
        named["schema_id"] = serde_json::json!(turns_schema);
        let named = call("core_search_memories", named).await?;
        assert_eq!(ids(&named["memories"]), set(&[&local, &turn_id]), "{named}");
        let listed = call(
            "core_search_memories",
            serde_json::json!({"order": "recency", "limit": 50}),
        )
        .await?;
        let everything = set(&[&local, &note, &turn_id]);
        assert_eq!(ids(&listed["memories"]), everything, "{listed}");
        for page in [&named, &listed] {
            for hit in page["memories"].as_array().ok_or("memories")? {
                let is_turn = hit["schema_id"] == "core/utterance-v1";
                assert_eq!(hit.get("turn").is_some(), is_turn, "{hit}");
            }
        }

        // A server from before `turn` sends the turn without it.
        fake.put(
            1,
            turn,
            Entry::Readable(remote_turn(turn, "codex/far", "a zebra turn")),
        );
        for (request, notes, kept) in [
            (query.clone(), set(&[&note]), Some(set(&[&local]))),
            (
                serde_json::json!({"order": "recency", "limit": 50}),
                set(&[&local, &note]),
                None,
            ),
        ] {
            let answer = call("core_search_memories", request).await?;
            assert!(!answer.to_string().contains(&turn_id), "{answer}");
            assert_eq!(answer["unanswered"][0]["store"], 1, "{answer}");
            assert_eq!(answer["unanswered"].as_array().map(Vec::len), Some(1));
            assert_eq!(ids(&answer["memories"]), notes, "{answer}");
            let turns = answer
                .get("conversations")
                .map(|apart| ids(&apart["turns"]));
            assert_eq!(turns, kept, "{answer}");
        }

        // Asked alone, the other store answers in the same two lists.
        let mut alone = query;
        alone["stores"] = serde_json::json!([1]);
        let alone = call("core_search_memories", alone).await?;
        assert_eq!(ids(&alone["memories"]), set(&[&note]), "{alone}");
        assert_eq!(
            alone["conversations"]["turns"],
            serde_json::json!([]),
            "{alone}"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("another store's turns stand apart");
}

/// Newest first, another store's turn stands by when it was said, not by when
/// that store got it, and its next line is cut as this store's are.
#[tokio::test]
async fn another_stores_turn_is_ordered_by_the_time_said_and_its_line_cut() {
    use time::format_description::well_known::Rfc3339;

    let split_db = clone_split_core_db("proxiima_other_stores_said")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let turn = remote_id(1, "late");
        let now = time::OffsetDateTime::now_utc();
        // Said ten days ago, and the newest thing either store holds.
        let imported = Box::new(RemoteMemory {
            created_at: now + time::Duration::minutes(1),
            occurred_at: Some(now - time::Duration::days(10)),
            ..*remote_turn(turn, "codex/far", "a zebra long ago")
        });
        let said: Turn = serde_json::from_value(serde_json::json!({
            "speaker": "agent", "conversation_id": "codex/far", "tool": "codex",
            "said_at": (now - time::Duration::days(10)).format(&Rfc3339)?
        }))?;
        let long = "word ".repeat(80);
        let fake = Arc::new(
            FakeStores::default()
                .with(1, turn, Entry::Turn(imported, said, Vec::new()))
                .follows(
                    1,
                    turn,
                    NextTurn {
                        speaker: proxiima_core::Speaker::User,
                        line: format!("{long}\nand a second line"),
                    },
                )
                .declares(1, "core/utterance-v1"),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .services(SpiiceServices::with(OtherStoresService::new(fake.clone())))
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, name, args)
        };
        let local = call(
            "core_record_utterance",
            serde_json::json!({"speaker": "user", "conversation_id": "grok/near",
                "text": "a zebra yesterday",
                "observed_at": (now - time::Duration::days(1)).format(&Rfc3339)?}),
        )
        .await?;
        let local = local["handle"].as_str().ok_or("handle")?.to_owned();

        let found = call(
            "core_search_memories",
            serde_json::json!({"query": "zebra", "mode": "lexical", "order": "recency",
                "schema_id": "core/utterance-v1"}),
        )
        .await?;
        let order: Vec<_> = found["memories"]
            .as_array()
            .ok_or("memories")?
            .iter()
            .filter_map(|hit| hit["memory"].as_str())
            .collect();
        assert_eq!(order, [local, turn.to_string()], "{found}");
        assert_eq!(
            found["memories"][1]["next_turn"],
            serde_json::json!({
                "speaker": "user",
                "line": long.chars().take(160).collect::<String>(),
            }),
            "{found}"
        );
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("another store's turn, newest first");
}

/// A listing that skips its newest rows is a window over this store, as a
/// continuation page is: with no store named, a readable other store is not
/// asked and the window is this store's own; naming one beside it is refused.
#[tokio::test]
async fn a_skipped_listing_is_this_stores_own_window() {
    let split_db = clone_split_core_db("proxiima_other_stores_skip")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    remote_id(1, "w1"),
                    Entry::Readable(fact(remote_id(1, "w1"), "a wiki row")),
                )
                .declares(1, "remote/note"),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .services(SpiiceServices::with(OtherStoresService::new(fake.clone())))
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        for index in 0..3 {
            call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_remember",
                serde_json::json!({"title": format!("local {index}"), "body": "a local row", "tags": []}),
            )
            .await?;
        }
        let list = |args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, "core_search_memories", args)
        };
        let ids = |page: &serde_json::Value| -> Vec<String> {
            page["memories"]
                .as_array()
                .expect("memories")
                .iter()
                .map(|hit| hit["memory"].as_str().expect("id").to_owned())
                .collect()
        };
        let own = list(serde_json::json!({"order": "recency", "limit": 50, "stores": [0]})).await?;
        let own = ids(&own);
        assert_eq!(own.len(), 3, "{own:?}");
        let asked = fake.searches().len();

        let window = list(serde_json::json!({"order": "recency", "limit": 50, "skip": 1})).await?;
        assert_eq!(ids(&window), own[1..], "{window}");
        assert_eq!(fake.searches().len(), asked, "no other store is asked");

        // A schema only another store declares is still this store's window,
        // which holds none of it.
        let remote_schema = list(serde_json::json!({
            "order": "recency", "skip": 1, "schema_id": "remote/note"
        }))
        .await?;
        assert_eq!(ids(&remote_schema), Vec::<String>::new(), "{remote_schema}");
        assert_eq!(fake.searches().len(), asked, "no other store is asked");

        let refused = list(serde_json::json!({"order": "recency", "skip": 1, "stores": [0, 1]}))
            .await
            .expect_err("a named other store is not dropped in silence");
        assert!(refused.to_string().contains("pass stores: [0]"), "{refused}");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("skipped listing test failed");
}

async fn assert_remote_search_intent(
    tools: &proxiima::CoreMcpTools,
    authz: &proxiima_core::AuthzContext,
    owner: OwnerId,
    fake: &FakeStores,
) -> Result<(), Box<dyn std::error::Error>> {
    fake.set_search_outcome(1, true, None);
    let before = fake.searches().len();
    let found = call_test_model_tool(
        tools,
        authz.clone(),
        owner,
        "core_search_memories",
        serde_json::json!({
            "query":"zebra", "mode":"hybrid", "limit":1, "kind":"Fact", "include_body":true, "body_max_chars":64,
            "schema_id":"remote/note", "tags":[" ReMoTe ","remote"], "tag_match":"all",
            "since":"1970-01-02T00:00:00Z", "until":"1970-01-05T00:00:00Z",
            "time_basis":"created", "order":"recency", "supersession":"all", "min_score":0.2,
            "semantic_weight":0.7, "stores":[2,1]
        }),
    )
    .await?;
    assert_eq!(found["memories"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["memories"][0]["memory"],
        remote_id(1, "w1").to_string()
    );
    assert_eq!(found["memories"][0]["body"], "zebra crossing in the wiki");
    assert_eq!(found["degraded_to_lexical"], true);
    let expected = RemoteSearch {
        query: Some("zebra".into()),
        spaces: vec![ResolvedMemorySpace {
            key: "current".into(),
            label: "Your own space".into(),
            owner,
        }],
        limit: 1,
        kind: Some(EntityKind::Fact),
        schema_id: Some("remote/note".into()),
        exclude_schema_ids: Vec::new(),
        tags: vec!["remote".into()],
        tag_match: TagMatch::All,
        mode: SearchMode::Hybrid,
        time_basis: SearchTimeBasis::Created,
        since: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1)),
        until: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(4)),
        order: SearchOrder::Recency,
        supersession: SupersessionStatus::IncludeSuperseded,
        min_score: Some(0.2),
        semantic_weight: Some(0.7),
        include_body: true,
        body_max_chars: 64,
        neighbor_edges: proxiima_core::NeighborEdges::None,
    };
    let requests = fake.searches();
    assert_eq!(requests.len() - before, 2);
    for (_, request) in &requests[before..] {
        assert_eq!(request, &expected);
    }
    // It happened the day before it was stored: each clock admits it on its day.
    for (time_basis, admitted) in [("observed", 1), ("created", 0)] {
        let found = call_test_model_tool(
            tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({
                "query":"zebra crossing in the wiki", "mode":"lexical", "stores":[1],
                "since":"1969-12-30T00:00:00Z", "until":"1969-12-31T23:59:59Z",
                "time_basis":time_basis
            }),
        )
        .await?;
        let found = found["memories"].as_array().expect("memories").len();
        assert_eq!(found, admitted, "{time_basis}");
    }
    let empty = call_test_model_tool(
        tools,
        authz.clone(),
        owner,
        "core_search_memories",
        serde_json::json!({"query":"absent phrase", "mode":"hybrid", "stores":[1]}),
    )
    .await?;
    assert_eq!(empty["memories"], serde_json::json!([]));
    assert_eq!(empty["degraded_to_lexical"], true);

    fake.set_search_outcome(1, false, Some("tag filter unsupported"));
    let before = fake.searches().len();
    let refused = call_test_model_tool(
        tools,
        authz.clone(),
        owner,
        "core_search_memories",
        serde_json::json!({"query":"zebra", "mode":"lexical", "tags":["remote"], "stores":[1]}),
    )
    .await?;
    assert_eq!(refused["memories"], serde_json::json!([]));
    let why = "store cannot honor search: tag filter unsupported";
    assert_eq!(
        refused["unanswered"],
        serde_json::json!([{"store": 1, "why": why}])
    );
    assert_eq!(fake.searches().len(), before + 1, "no weaker retry");
    Ok(())
}

#[tokio::test]
async fn without_a_port_qualified_handles_and_other_stores_are_refused() {
    let split_db = clone_split_core_db("proxiima_other_stores_absent")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let local = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({"title":"zebra","body":"a local zebra fact","tags":[]}),
        )
        .await?;

        let refused = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "t",
                "body": "b",
                "source_handles": [local["handle"], remote_id(1, "fact-1").to_string()],
                "model_id": "test-model"
            }),
        )
        .await
        .expect_err("a qualified handle without a port refuses");
        assert!(refused.to_string().contains("not found"), "{refused}");

        let found = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","mode":"lexical"}),
        )
        .await?;
        assert!(found.get("unanswered").is_none(), "{found}");
        assert!(found["memories"][0].get("store").is_none(), "{found}");
        call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","mode":"lexical","stores":[0]}),
        )
        .await?;
        let unknown = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","stores":[1]}),
        )
        .await
        .expect_err("no port, no other store");
        assert!(
            unknown.to_string().contains("unknown store '1'"),
            "{unknown}"
        );
        read_test_model_resource(&tools, authz, owner, "proxiima://memory/wiki:abc")
            .await
            .expect_err("no port, no remote read");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("absent-port test failed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one cross-store interpret walk, end to end
async fn interpret_about_a_remote_memory_reads_it_first_and_walks_it_through_the_port() {
    let split_db = clone_split_core_db("proxiima_other_stores_interpret")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    remote_id(1, "page-1"),
                    Entry::Readable(fact(remote_id(1, "page-1"), "the remote subject")),
                )
                .with(1, remote_id(1, "secret"), Entry::Denied),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let local = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({"title":"local subject","body":"local subject body","tags":[]}),
        )
        .await?;
        let local_handle = local["handle"].as_str().expect("handle").to_string();

        let before = row_counts(&platform_url).await;
        for subjects in [
            serde_json::json!([local_handle, remote_id(1, "secret").to_string()]),
            serde_json::json!([remote_id(1, "page-1").to_string()]),
        ] {
            call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_interpret",
                serde_json::json!({
                    "claim": "must not land",
                    "confidence": 70,
                    "subjects": subjects,
                    "model_id": "test-model"
                }),
            )
            .await
            .expect_err("unreadable or remote-only subjects refuse");
            assert_eq!(row_counts(&platform_url).await, before, "zero rows written");
        }

        let interpreted = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_interpret",
            serde_json::json!({
                "claim": "both say the same thing",
                "confidence": 80,
                "subjects": [local_handle, remote_id(1, "page-1").to_string()],
                "model_id": "test-model"
            }),
        )
        .await?;
        let perspective = interpreted["handle"].as_str().expect("handle").to_string();
        assert!(perspective.parse::<Uuid>().is_ok(), "{interpreted}");
        assert_eq!(row_counts(&platform_url).await.1, before.1 + 1);

        let lineage_uri = format!("proxiima://memory/{perspective}/lineage");
        let lineage = read_test_model_resource(&tools, authz.clone(), owner, &lineage_uri).await?;
        let remote =
            node(&lineage, remote_id(1, "page-1").to_string()).expect("remote subject node");
        assert_eq!(remote["store"], 1);
        assert!(remote.get("status").is_none(), "{remote}");
        // #480: a remote subject of an interpretation is a reference, as a
        // local subject is.
        assert_eq!(
            external_edge_kind(&platform_url, &perspective, remote_id(1, "page-1")).await,
            "reference"
        );
        assert_eq!(
            edge_kind(&lineage, &perspective, remote_id(1, "page-1")).as_deref(),
            Some("reference"),
            "{lineage}"
        );
        // #480: core_think walks the same ancestor edges: both subjects,
        // each over a reference edge, the remote one a leaf of store 1.
        let think = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_think",
            serde_json::json!({"seeds": [perspective], "direction": "ancestors"}),
        )
        .await?;
        let visit = |handle: &str| {
            think["visits"]
                .as_array()
                .expect("visits")
                .iter()
                .find(|visit| visit["handle"] == handle)
                .cloned()
        };
        let local_visit = visit(&local_handle).expect("local subject visit");
        assert_eq!(local_visit["edge"], "reference", "{think}");
        assert!(local_visit.get("store").is_none(), "{think}");
        let remote_visit = visit(&remote_id(1, "page-1").to_string()).expect("remote visit");
        assert_eq!(remote_visit["edge"], "reference", "{think}");
        assert_eq!(remote_visit["store"], 1, "{think}");
        assert_eq!(remote_visit["kind"], "Fact", "{think}");
        assert_eq!(remote_visit["depth"], 1, "{think}");
        assert_eq!(
            remote_visit["space"],
            RemoteMemory::fixture(remote_id(1, "page-1"))
                .owner
                .to_string(),
            "{think}"
        );
        assert!(remote_visit.get("status").is_none(), "{think}");
        assert!(visit(&perspective).expect("seed").get("edge").is_none());
        // #480: lineage ancestors follow the same edges as core_think: the
        // local subject is a reference edge too, and both tools reach the
        // same (target, kind) set from the same seed.
        assert_eq!(
            edge_kind(&lineage, &perspective, local_handle.parse()?).as_deref(),
            Some("reference"),
            "{lineage}"
        );
        assert_eq!(
            lineage_edge_set(&lineage),
            think_edge_set(&think),
            "{lineage} vs {think}"
        );
        assert_replay_pins_external_edge_kinds(
            &tools,
            authz.clone(),
            owner,
            &platform_url,
            &perspective,
            &local_handle,
        )
        .await?;

        fake.erase(1, remote_id(1, "page-1"));
        let lineage = read_test_model_resource(&tools, authz.clone(), owner, &lineage_uri).await?;
        assert_eq!(
            node(&lineage, "erased target").expect("erased node")["status"],
            "erased"
        );
        let think = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_think",
            serde_json::json!({"seeds": [perspective], "direction": "ancestors"}),
        )
        .await?;
        let erased = think["visits"]
            .as_array()
            .expect("visits")
            .iter()
            .find(|visit| visit["handle"] == "erased target")
            .cloned()
            .expect("erased remote still visited");
        assert_eq!(erased["status"], "erased", "{think}");
        assert_eq!(erased["kind"], "", "{think}");
        assert!(erased.get("store").is_none(), "{think}");
        assert!(
            !think
                .to_string()
                .contains(&remote_id(1, "page-1").to_string()),
            "{think}"
        );
        read_test_model_resource(
            &tools,
            authz,
            owner,
            &format!("proxiima://memory/{perspective}"),
        )
        .await?;

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("cross-store interpret test failed");
}

/// A replay must declare the same external edges, kind included (#480).
async fn assert_replay_pins_external_edge_kinds(
    tools: &proxiima::CoreMcpTools,
    authz: proxiima::AuthzContext,
    owner: OwnerId,
    platform_url: &str,
    perspective: &str,
    local_handle: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // A replay must declare the same external edges, kind included: the
    // same interpretation replays; with its row's kind flipped it is a
    // conflict, not a silent second meaning.
    let args = serde_json::json!({
        "claim": "both say the same thing",
        "confidence": 80,
        "subjects": [local_handle, remote_id(1, "page-1").to_string()],
        "model_id": "test-model"
    });
    let replay =
        call_test_model_tool(tools, authz.clone(), owner, "core_interpret", args.clone()).await?;
    assert_eq!(replay["handle"], perspective, "{replay}");
    assert_eq!(replay["idempotent_replay"], true, "{replay}");
    set_external_edge_kind(platform_url, perspective, remote_id(1, "page-1"), "origin").await;
    let flipped = call_test_model_tool(tools, authz, owner, "core_interpret", args)
        .await
        .expect_err("a replay whose stored edge kind differs conflicts");
    assert!(flipped.to_string().contains("external edges"), "{flipped}");
    set_external_edge_kind(
        platform_url,
        perspective,
        remote_id(1, "page-1"),
        "reference",
    )
    .await;
    Ok(())
}

/// `(target, kind)` of every lineage edge.
fn lineage_edge_set(lineage: &serde_json::Value) -> std::collections::BTreeSet<(String, String)> {
    lineage["edges"]
        .as_array()
        .expect("edges")
        .iter()
        .map(|edge| {
            (
                edge["target"].as_str().expect("target").to_owned(),
                edge["kind"].as_str().expect("kind").to_owned(),
            )
        })
        .collect()
}

/// `(handle, edge)` of every non-seed `core_think` visit.
fn think_edge_set(think: &serde_json::Value) -> std::collections::BTreeSet<(String, String)> {
    think["visits"]
        .as_array()
        .expect("visits")
        .iter()
        .filter_map(|visit| {
            Some((
                visit["handle"].as_str()?.to_owned(),
                visit["edge"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// #480: a two-level ancestors walk over both edge kinds and two remote
/// leaves pages within `limit` (remote nodes counted) with no duplicate or
/// missing edge, and the pages together equal one unpaged walk.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one graph, walked whole and page by page
async fn lineage_ancestors_page_within_limit_over_references_and_remote_leaves() {
    let split_db = clone_split_core_db("proxiima_other_stores_lineage_pages")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    remote_id(1, "basis"),
                    Entry::Readable(fact(remote_id(1, "basis"), "remote basis")),
                )
                .with(
                    1,
                    remote_id(1, "subject"),
                    Entry::Readable(fact(remote_id(1, "subject"), "remote subject")),
                ),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, tool, args)
        };
        let mut facts = Vec::new();
        for title in ["first fact", "second fact"] {
            let made = call(
                "core_remember",
                serde_json::json!({"title": title, "body": title, "tags": []}),
            )
            .await?;
            facts.push(made["handle"].as_str().expect("handle").to_owned());
        }
        let derived = call(
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "derived",
                "body": "from two local facts and a remote one",
                "source_handles": [facts[0], facts[1], remote_id(1, "basis").to_string()],
                "model_id": "test-model"
            }),
        )
        .await?;
        let derived = derived["handle"].as_str().expect("handle").to_owned();
        let interpreted = call(
            "core_interpret",
            serde_json::json!({
                "claim": "about the derivation and a remote page",
                "confidence": 60,
                "subjects": [derived, remote_id(1, "subject").to_string()],
                "model_id": "test-model"
            }),
        )
        .await?;
        let perspective = interpreted["handle"].as_str().expect("handle").to_owned();

        let base = format!("proxiima://memory/{perspective}/lineage?direction=ancestors&depth=2");
        let whole =
            read_test_model_resource(&tools, authz.clone(), owner, &format!("{base}&limit=50"))
                .await?;
        let expected: std::collections::BTreeSet<(String, String, String)> = [
            (perspective.clone(), derived.clone(), "reference"),
            (
                perspective.clone(),
                remote_id(1, "subject").to_string(),
                "reference",
            ),
            (derived.clone(), facts[0].clone(), "origin"),
            (derived.clone(), facts[1].clone(), "origin"),
            (derived.clone(), remote_id(1, "basis").to_string(), "origin"),
        ]
        .into_iter()
        .map(|(source, target, kind)| (source, target, kind.to_owned()))
        .collect();
        let triples = |page: &serde_json::Value| -> Vec<(String, String, String)> {
            page["edges"]
                .as_array()
                .expect("edges")
                .iter()
                .map(|edge| {
                    (
                        edge["source"].as_str().expect("source").to_owned(),
                        edge["target"].as_str().expect("target").to_owned(),
                        edge["kind"].as_str().expect("kind").to_owned(),
                    )
                })
                .collect()
        };
        assert_eq!(
            triples(&whole)
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            expected,
            "{whole}"
        );
        assert_eq!(whole["has_more"], false, "{whole}");
        let remote_basis = node(&whole, remote_id(1, "basis").to_string()).expect("remote basis");
        assert_eq!(remote_basis["distance"], 2, "{whole}");
        assert_eq!(remote_basis["store"], 1, "{whole}");

        let mut paged = Vec::new();
        let mut cursor: Option<String> = None;
        let mut page_count = 0;
        loop {
            let uri = match &cursor {
                Some(cursor) => format!("{base}&limit=2&cursor={cursor}"),
                None => format!("{base}&limit=2"),
            };
            let page = read_test_model_resource(&tools, authz.clone(), owner, &uri).await?;
            let edges = triples(&page);
            assert!(edges.len() <= 2, "a page holds at most limit edges: {page}");
            for (_, target, _) in &edges {
                // every target, remote or local, is a node of its page
                assert!(node(&page, target).is_some(), "{page}");
            }
            paged.extend(edges);
            page_count += 1;
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
            assert!(page_count < 10, "paging must terminate");
        }
        assert_eq!(page_count, 3, "5 edges at limit 2");
        let unique: std::collections::BTreeSet<_> = paged.iter().cloned().collect();
        assert_eq!(unique.len(), paged.len(), "no duplicate edge: {paged:?}");
        assert_eq!(unique, expected, "no missing edge");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("lineage paging test failed");
}

/// #480 follow-up: every lineage node carries its real hop distance, as
/// edges do: a three-memory local chain renders 0, 1, 2 toward ancestors
/// and toward descendants, also when the deepest edge comes on its own page.
#[tokio::test]
async fn lineage_nodes_carry_their_hop_distance() {
    let split_db = clone_split_core_db("proxiima_lineage_node_distance")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, tool, args)
        };
        let handle = |made: serde_json::Value| made["handle"].as_str().expect("handle").to_owned();
        let fact = handle(
            call(
                "core_remember",
                serde_json::json!({"title": "root", "body": "root fact", "tags": []}),
            )
            .await?,
        );
        let mut chain = vec![fact];
        for title in ["first derivation", "second derivation"] {
            let made = call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": title,
                    "body": title,
                    "source_handles": [chain.last().expect("parent")],
                    "model_id": "test-model"
                }),
            )
            .await?;
            chain.push(handle(made));
        }
        let (root, middle, top) = (&chain[0], &chain[1], &chain[2]);
        let base = format!("proxiima://memory/{top}/lineage?direction=ancestors&depth=3");
        let whole = read_test_model_resource(&tools, authz.clone(), owner, &base).await?;
        let distance = |page: &serde_json::Value, memory: &str| {
            node(page, memory).map(|node| node["distance"].clone())
        };
        assert_eq!(distance(&whole, top), Some(0.into()), "{whole}");
        assert_eq!(distance(&whole, middle), Some(1.into()), "{whole}");
        assert_eq!(distance(&whole, root), Some(2.into()), "{whole}");

        let first =
            read_test_model_resource(&tools, authz.clone(), owner, &format!("{base}&limit=1"))
                .await?;
        let cursor = first["next_cursor"].as_str().expect("a second page");
        let second = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("{base}&limit=1&cursor={cursor}"),
        )
        .await?;
        assert_eq!(distance(&second, middle), Some(1.into()), "{second}");
        assert_eq!(distance(&second, root), Some(2.into()), "{second}");

        // Descendants (the storage walk the engine-level verb runs) carry
        // the same real distances: root 0, middle 1, top 2, across pages.
        let down = format!("proxiima://memory/{root}/lineage?direction=descendants&depth=3");
        let whole = read_test_model_resource(&tools, authz.clone(), owner, &down).await?;
        assert_eq!(distance(&whole, root), Some(0.into()), "{whole}");
        assert_eq!(distance(&whole, middle), Some(1.into()), "{whole}");
        assert_eq!(distance(&whole, top), Some(2.into()), "{whole}");
        let first =
            read_test_model_resource(&tools, authz.clone(), owner, &format!("{down}&limit=1"))
                .await?;
        assert_eq!(distance(&first, middle), Some(1.into()), "{first}");
        let cursor = first["next_cursor"]
            .as_str()
            .expect("a second descendants page");
        let second = read_test_model_resource(
            &tools,
            authz,
            owner,
            &format!("{down}&limit=1&cursor={cursor}"),
        )
        .await?;
        assert_eq!(distance(&second, middle), Some(1.into()), "{second}");
        assert_eq!(distance(&second, top), Some(2.into()), "{second}");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("lineage distance test failed");
}

/// A walk names another store's memory only to a reader that store admits:
/// a Fact-only reader walking a readable Fact, through its lineage or
/// `core_think`, gets the origin its store refuses that reader as a
/// redacted target, with its id on no page and in no cursor; a reader the
/// store admits gets the id.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one Fact walked by two readers, page by page
async fn a_walk_redacts_a_remote_leaf_its_store_refuses_the_reader() {
    let split_db = clone_split_core_db("proxiima_other_stores_redacted_leaf")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let author = OwnerId::from(UserId::new(Uuid::now_v7()));
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        let shared = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
        // Newest target first: the two refused origins lead the walk's
        // order, so a one-edge page would end on them.
        let mut leaves = [
            remote_id(1, "leaf-a"),
            remote_id(1, "leaf-b"),
            remote_id(1, "leaf-c"),
            remote_id(1, "leaf-d"),
        ];
        leaves.sort_unstable_by(|a, b| b.cmp(a));
        let [refused, refused_too, first, second] = leaves;
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    refused,
                    Entry::ReadableBy(author.as_user(), fact(refused, "the author's basis")),
                )
                .with(
                    1,
                    refused_too,
                    Entry::ReadableBy(author.as_user(), fact(refused_too, "more of it")),
                )
                .with(1, first, Entry::Readable(fact(first, "first basis")))
                .with(1, second, Entry::Readable(fact(second, "second basis"))),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .platform_database_url(split_db.platform_url())
                    .store_number(0)
                    .owner(author)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let author_authz = super::stored(
            split_db.name(),
            space_authz(author, vec![author, shared], Role::admin()),
        )
        .await?;
        let reader_authz = space_authz(reader, vec![reader, shared], Role::ingest());
        let made = call_test_model_tool(
            &tools,
            author_authz.clone(),
            author,
            "core_remember",
            serde_json::json!({
                "space": shared.to_string(), "title": "shared fact", "body": "shared fact",
            }),
        )
        .await?;
        let fact_handle = made["handle"].as_str().ok_or("handle")?.to_owned();
        let admin = sqlx::PgPool::connect(&split_db.admin_url()).await?;
        for leaf in leaves {
            proxiima_storage_pg::test_fixtures::create_external_origin(
                &admin,
                proxiima_core::MemoryId::new(fact_handle.parse()?),
                leaf,
            )
            .await?;
        }
        admin.close().await;
        let base = format!("proxiima://memory/{fact_handle}/lineage?direction=ancestors");

        // The Fact-only reader, one edge per page.
        let refused_id = refused.to_string();
        let refused_too_id = refused_too.to_string();
        let mut targets = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            let uri = match &cursor {
                Some(cursor) => format!("{base}&limit=1&cursor={cursor}"),
                None => format!("{base}&limit=1"),
            };
            let page = read_test_model_resource(&tools, reader_authz.clone(), reader, &uri).await?;
            assert!(!page.to_string().contains(&refused_id), "{page}");
            assert!(!page.to_string().contains(&refused_too_id), "{page}");
            for edge in page["edges"].as_array().ok_or("edges")? {
                assert_eq!(edge["source"], fact_handle.as_str(), "{page}");
                targets.push(edge["target"].as_str().ok_or("target")?.to_owned());
            }
            let Some(next) = page["next_cursor"].as_str() else {
                break;
            };
            let wrapped: serde_json::Value =
                proxiima_core::catalog::cursor::decode_token(next).ok_or("cursor")?;
            assert!(!wrapped.to_string().contains(&refused_id), "{wrapped}");
            assert!(!wrapped.to_string().contains(&refused_too_id), "{wrapped}");
            cursor = Some(next.to_owned());
        }
        // The first page runs past the refused edges and ends on a named one.
        assert_eq!(pages, 2, "{targets:?}");
        assert_eq!(
            targets,
            [
                "redacted target".to_owned(),
                "redacted target".to_owned(),
                first.to_string(),
                second.to_string()
            ],
            "every edge once, the refused ones redacted"
        );

        // The author, whom the store admits, gets the id.
        let page = read_test_model_resource(&tools, author_authz.clone(), author, &base).await?;
        assert_eq!(
            edge_kind(&page, &fact_handle, refused).as_deref(),
            Some("origin"),
            "{page}"
        );
        let leaf = node(&page, &refused_id).ok_or("the admitted leaf is a node")?;
        assert_eq!(leaf["store"], 1, "{leaf}");
        assert!(leaf.get("status").is_none(), "{leaf}");

        // The same reader thinks from the Fact, one visit per page.
        let think = |authz, owner, limit: u32, cursor: Option<String>| {
            let mut args = serde_json::json!({
                "seeds": [fact_handle.as_str()], "direction": "ancestors", "limit": limit,
            });
            if let Some(cursor) = cursor {
                args["cursor"] = cursor.into();
            }
            call_test_model_tool(&tools, authz, owner, "core_think", args)
        };
        let mut handles = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            let page = think(reader_authz.clone(), reader, 1, cursor.take()).await?;
            assert!(!page.to_string().contains(&refused_id), "{page}");
            assert!(!page.to_string().contains(&refused_too_id), "{page}");
            for visit in page["visits"].as_array().ok_or("visits")? {
                handles.push(visit["handle"].as_str().ok_or("handle")?.to_owned());
            }
            let Some(next) = page["next_cursor"].as_str() else {
                break;
            };
            let wrapped: serde_json::Value =
                proxiima_core::catalog::cursor::decode_token(next).ok_or("cursor")?;
            assert!(!wrapped.to_string().contains(&refused_id), "{wrapped}");
            assert!(!wrapped.to_string().contains(&refused_too_id), "{wrapped}");
            cursor = Some(next.to_owned());
        }
        // The second page runs past the refused leaves and ends on a named one.
        assert_eq!(pages, 3, "{handles:?}");
        assert_eq!(
            handles,
            [
                fact_handle.clone(),
                "redacted target".to_owned(),
                "redacted target".to_owned(),
                first.to_string(),
                second.to_string()
            ],
            "every visit once, the refused ones redacted"
        );

        // The author, whom the store admits, gets the id.
        let page = think(author_authz, author, 10, None).await?;
        let leaf = page["visits"]
            .as_array()
            .ok_or("visits")?
            .iter()
            .find(|visit| visit["handle"] == refused_id.as_str())
            .ok_or("the admitted leaf is a visit")?;
        assert_eq!(leaf["store"], 1, "{page}");
        assert_eq!(leaf["edge"], "origin", "{page}");
        assert!(leaf.get("status").is_none(), "{page}");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("redacted remote leaf test failed");
}

/// Other stores whose list never answers.
struct DownInventory;

impl OtherStores for DownInventory {
    fn stores<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
        Box::pin(async { Err(OtherStoresError::Unavailable("store list down".into())) })
    }

    fn search<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        store: u16,
        _args: &'a RemoteSearch,
    ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
        Box::pin(async move { panic!("store {store} searched without an inventory") })
    }

    fn read<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _id: Uuid,
        _at: ReadAt,
    ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
        Box::pin(async { Ok(RemoteRead::NotFound) })
    }
}

/// Acceptance 1a of #480: when the store list fails, a search still returns
/// the local hits, and says the inventory went unanswered instead of
/// passing for "there are no other stores". Naming a store is retryable.
#[tokio::test]
async fn a_failed_store_list_is_reported_on_search_and_refuses_named_stores() {
    let split_db = clone_split_core_db("proxiima_other_stores_inventory_down")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .services(SpiiceServices::with(OtherStoresService::new(Arc::new(
                        DownInventory,
                    ))))
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let local = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({"title":"zebra","body":"a local zebra fact","tags":[]}),
        )
        .await?;
        let found = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","mode":"lexical"}),
        )
        .await?;
        assert_eq!(found["inventory_unanswered"], true, "{found}");
        assert_eq!(found["unanswered"], serde_json::json!([]), "{found}");
        let memories = found["memories"].as_array().expect("memories");
        assert!(
            memories.iter().any(|hit| hit["memory"] == local["handle"]),
            "the local hit is still returned: {found}"
        );

        let named = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"query":"zebra","mode":"lexical","stores":[1]}),
        )
        .await
        .expect_err("a named store without an inventory");
        assert_eq!(
            named.kind(),
            proxiima::CoreMcpErrorKind::StoreUnavailable,
            "{named:?}"
        );

        // A skipped window is this store's own and reads no inventory: it
        // answers without the list, and a named other store is refused with
        // how to ask for this store's window.
        let window = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"order":"recency","skip":1}),
        )
        .await?;
        assert!(window.get("inventory_unanswered").is_none(), "{window}");
        let mixed = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({"order":"recency","skip":1,"stores":[0, 1]}),
        )
        .await
        .expect_err("a named other store beside a skip");
        assert!(mixed.to_string().contains("pass stores: [0]"), "{mixed}");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("failed inventory search test failed");
}

/// Number of `memory` rows this store holds under `t`, as the platform role.
async fn local_rows_named(platform_url: &str, t: Uuid) -> i64 {
    let pool = sqlx::PgPool::connect(platform_url)
        .await
        .expect("platform pool");
    let mut tx = pool.begin().await.expect("tx");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await
        .expect("platform scope");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE t = $1")
        .bind(t)
        .fetch_one(&mut *tx)
        .await
        .expect("count memory");
    tx.rollback().await.expect("rollback");
    pool.close().await;
    rows
}

/// #526: a goal names evidence held only in another store; the store revises
/// it; reading the named evidence at its head returns the newest version the
/// caller may read, and exact reads still return the version as written. An
/// unreadable memory and an unavailable store are refused before any write,
/// and nothing of the remote memory is stored locally.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one end-to-end story: name, revise, read, refuse
async fn goal_evidence_in_another_store_resolves_to_its_series_head() {
    let split_db = clone_split_core_db("proxiima_other_stores_goal_evidence")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let (v1, v2) = (remote_id(1, "basis-v1"), remote_id(1, "basis-v2"));
        let (secret, down) = (remote_id(1, "secret"), remote_id(2, "down"));
        let fake = Arc::new(
            FakeStores::default()
                .with(
                    1,
                    v1,
                    Entry::Readable(dated_fact(v1, "basis as written", 1)),
                )
                .with(1, secret, Entry::Denied)
                .with(2, down, Entry::Unavailable),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let goal = |evidence: Vec<String>, key: &str| {
            call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_goal",
                serde_json::json!({
                    "action": "set", "schema_id": "core/simple-text-v1",
                    "title": key, "text": key, "body": {},
                    "evidence": evidence, "idempotency_key": key,
                }),
            )
        };

        // Unreadable and unavailable evidence refuse the goal before it lands.
        let before = row_counts(&platform_url).await;
        let unreadable = goal(vec![secret.to_string()], "goal-unreadable")
            .await
            .expect_err("unreadable evidence refuses");
        assert_eq!(unreadable.kind(), proxiima::CoreMcpErrorKind::NotFound);
        assert!(unreadable.to_string().contains(&secret.to_string()));
        let unavailable = goal(vec![down.to_string()], "goal-unavailable")
            .await
            .expect_err("an unavailable store refuses");
        assert_eq!(
            unavailable.kind(),
            proxiima::CoreMcpErrorKind::StoreUnavailable,
            "{unavailable:?}"
        );
        assert_eq!(row_counts(&platform_url).await, before, "zero rows written");

        // The goal names the remote version; the memory is not copied.
        let set = goal(vec![v1.to_string()], "goal-remote").await?;
        assert_eq!(local_rows_named(&platform_url, v1).await, 0);
        let goals = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            "proxiima://goals?include_text=true",
        )
        .await?;
        let named: Vec<&str> = goals["goals"][0]["evidence"]
            .as_array()
            .expect("evidence")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(named, [v1.to_string()], "{goals}");

        // A modify that omits evidence keeps the remote id in force.
        let modified = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_goal",
            serde_json::json!({
                "action": "modify", "goal": set["handle"],
                "schema_id": "core/simple-text-v1", "title": "goal-remote-2",
                "text": "goal-remote-2", "body": {}, "idempotency_key": "goal-remote-2",
            }),
        )
        .await?;
        let goals = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            "proxiima://goals?include_text=true",
        )
        .await?;
        let kept = goals["goals"]
            .as_array()
            .expect("goals")
            .iter()
            .find(|item| item["goal"] == modified["handle"])
            .expect("the modified goal version");
        assert_eq!(kept["evidence"], serde_json::json!([v1.to_string()]));

        // The store revises the memory: a newer version of the same series.
        let series = fake_series(&fake, v1);
        fake.put(
            1,
            v2,
            Entry::Readable(Box::new(RemoteMemory {
                series,
                ..*dated_fact(v2, "basis revised", 2)
            })),
        );
        let memory = |query: &str| format!("proxiima://memory/{v1}{query}");
        let exact = read_test_model_resource(&tools, authz.clone(), owner, &memory("")).await?;
        assert_eq!(exact["memory"], v1.to_string());
        assert_eq!(exact["body"], "basis as written");
        let head = read_test_model_resource(&tools, authz.clone(), owner, &memory("?version=head"))
            .await?;
        assert_eq!(head["memory"], v2.to_string(), "{head}");
        assert_eq!(head["body"], "basis revised");
        assert_eq!(head["series"], exact["series"], "one series, two versions");
        assert_eq!(local_rows_named(&platform_url, v2).await, 0);

        // The head of an unreadable memory or of a store that is down is a
        // refusal, not an answer from some other version.
        for (id, kind) in [
            (secret, proxiima::CoreMcpErrorKind::NotFound),
            (down, proxiima::CoreMcpErrorKind::StoreUnavailable),
        ] {
            let refused = read_test_model_resource(
                &tools,
                authz.clone(),
                owner,
                &format!("proxiima://memory/{id}?version=head"),
            )
            .await
            .expect_err("head read refuses");
            assert_eq!(refused.kind(), kind, "{refused:?}");
        }

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("goal evidence in another store test failed");
}

fn fake_series(fake: &FakeStores, handle: Uuid) -> Uuid {
    let stores = fake.stores.lock().expect("lock");
    match stores
        .get(&proxiima_core::memory_store_number(handle))
        .and_then(|store| store.entries.get(&handle))
    {
        Some(Entry::Readable(memory)) => memory.series,
        _ => panic!("{handle} is not a readable version"),
    }
}

/// Another store that answers a read only once a second read has also
/// reached it: the reads of a goal's evidence must be in flight together.
/// Sequential reads leave the first waiting until it gives up.
struct RendezvousStore {
    meeting: tokio::sync::Barrier,
}

impl OtherStores for RendezvousStore {
    fn stores<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn search<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        store: u16,
        _args: &'a RemoteSearch,
    ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
        Box::pin(async move { panic!("store {store} searched") })
    }

    fn read<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        handle: Uuid,
        _at: ReadAt,
    ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
        Box::pin(async move {
            tokio::time::timeout(Duration::from_secs(1), self.meeting.wait())
                .await
                .map_err(|_| {
                    OtherStoresError::Unavailable("the other read never arrived".into())
                })?;
            Ok(RemoteRead::Found(fact(handle, "remote basis")))
        })
    }
}

/// A goal that names several memories of another store reads them at once,
/// so it takes the slowest read and not the sum of them.
#[tokio::test]
async fn goal_evidence_in_another_store_is_read_all_at_once() {
    let split_db = clone_split_core_db("proxiima_other_stores_evidence_concurrent")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url)
                    .store_number(0)
                    .platform_database_url(platform_url)
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(Arc::new(RendezvousStore {
                        meeting: tokio::sync::Barrier::new(2),
                    }))
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let evidence = vec![
            remote_id(1, "basis-a").to_string(),
            remote_id(1, "basis-b").to_string(),
        ];
        call_test_model_tool(
            &tools,
            authz,
            owner,
            "core_goal",
            serde_json::json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "two remote", "text": "two remote", "body": {},
                "evidence": evidence, "idempotency_key": "two-remote",
            }),
        )
        .await?;
        Ok(())
    }
    .await;
    drop(split_db);
    result.expect("concurrent evidence read test failed");
}

/// `authz` with a host read set naming each memory of another store.
fn reading_other_stores(
    authz: &proxiima::AuthzContext,
    memories: &[Uuid],
) -> proxiima::AuthzContext {
    let pins = memories.iter().map(|memory| proxiima::ReadPin::OtherStore {
        memory: proxiima_core::MemoryId::new(*memory),
    });
    authz
        .clone()
        .with_read_set(proxiima::ReadSet::new(pins).expect("read set"))
        .expect("the read set binds")
}

/// #677: a host read set naming a memory of another store is read as the
/// caller through the port, the same way an other-store origin is, and
/// recorded as a `read` pin with its store number. An unreadable one
/// refuses the whole write; a memory that is both a declared origin and a
/// read is stored once, as the origin.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one story: record, refuse, store once
async fn a_read_in_another_store_is_recorded_as_a_read() {
    let split_db = clone_split_core_db("proxiima_other_stores_reads")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let (seen, secret) = (remote_id(1, "seen"), remote_id(1, "secret"));
        let fake = Arc::new(
            FakeStores::default()
                .with(1, seen, Entry::Readable(fact(seen, "seen remotely")))
                .with(1, secret, Entry::Denied),
        );
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let remember = |authz: proxiima::AuthzContext, title: &'static str| {
            call_test_model_tool(
                &tools,
                authz,
                owner,
                "core_remember",
                serde_json::json!({"title": title, "body": title, "tags": []}),
            )
        };

        // Readable: recorded as a `read` with its store number.
        let fact_handle =
            remember(reading_other_stores(&authz, &[seen]), "after reading").await?["handle"]
                .as_str()
                .expect("handle")
                .to_owned();
        assert_eq!(
            external_edge_kind(&platform_url, &fact_handle, seen).await,
            "read"
        );
        let default_lineage = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{fact_handle}/lineage?direction=ancestors"),
        )
        .await?;
        assert_eq!(
            edge_kind(&default_lineage, &fact_handle, seen).as_deref(),
            None,
            "default structural lineage omits other-store read pins: {default_lineage}"
        );
        let lineage = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{fact_handle}/lineage?direction=ancestors&edges=all"),
        )
        .await?;
        assert_eq!(
            edge_kind(&lineage, &fact_handle, seen).as_deref(),
            Some("read"),
            "{lineage}"
        );
        assert_eq!(
            node(&lineage, seen.to_string()).expect("read node")["store"],
            1
        );

        // Unreadable: the whole write is refused and nothing lands.
        let before = row_counts(&platform_url).await;
        let refused = remember(reading_other_stores(&authz, &[seen, secret]), "refused")
            .await
            .expect_err("an unreadable read refuses");
        assert!(
            refused.to_string().contains(&secret.to_string()),
            "{refused}"
        );
        assert_eq!(row_counts(&platform_url).await, before, "zero rows written");

        // Origin and read at once: stored once, as the origin.
        let derived = call_test_model_tool(
            &tools,
            reading_other_stores(&authz, &[seen]),
            owner,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "origin and read",
                "body": "origin and read",
                "source_handles": [fact_handle, seen.to_string()],
                "model_id": "test-model"
            }),
        )
        .await?;
        let derived = derived["handle"].as_str().expect("handle").to_owned();
        assert_eq!(
            row_counts(&platform_url).await,
            (before.0 + 1, before.1 + 1),
            "one memory, one other-store row"
        );
        assert_eq!(
            external_edge_kind(&platform_url, &derived, seen).await,
            "origin"
        );
        let lineage = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{derived}/lineage?direction=ancestors&depth=1"),
        )
        .await?;
        assert_eq!(
            edge_kind(&lineage, &derived, seen).as_deref(),
            Some("origin"),
            "{lineage}"
        );
        built.shutdown().await;

        // No port: an other-store read is refused, not dropped.
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url)
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let before = row_counts(&platform_url).await;
        let refused = call_test_model_tool(
            &tools,
            reading_other_stores(&authz, &[seen]),
            owner,
            "core_remember",
            serde_json::json!({"title": "no port", "body": "no port", "tags": []}),
        )
        .await
        .expect_err("no port refuses");
        assert!(refused.to_string().contains("not found"), "{refused}");
        assert_eq!(row_counts(&platform_url).await, before, "zero rows written");
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("other-store read test failed");
}

/// Another store's Fact as it answers once it is a `core/goal-change-v1` Fact.
fn goal_change_fact(handle: Uuid) -> Entry {
    Entry::Readable(Box::new(RemoteMemory {
        schema_id: "core/goal-change-v1".into(),
        ..*fact(handle, "a goal changed")
    }))
}

/// `Proxiima.Goals.evidenceStatement`: a revision that omits its evidence
/// states nothing, so it reads no other store and copies nothing. The
/// evidence in force, another store's id included, stays as the earlier
/// version declared it, whatever that store answers now.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one story: a guest revision with the other store down, its replay, then a goal-change answer"
)]
async fn a_goal_revision_that_omits_evidence_reads_no_other_store() {
    let split_db = clone_split_core_db("proxiima_other_stores_evidence_kept")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let basis = remote_id(1, "kept-basis");
        let fake = Arc::new(FakeStores::default().with(
            1,
            basis,
            Entry::Readable(fact(basis, "remote basis")),
        ));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let local = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({"title": "local basis", "body": "local basis", "tags": []}),
        )
        .await?;
        let local = local["handle"].as_str().ok_or("handle")?.to_owned();
        let set = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_goal",
            serde_json::json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "kept", "text": "kept", "body": {},
                "evidence": [local.clone(), basis.to_string()], "idempotency_key": "kept",
            }),
        )
        .await?;
        assert_eq!(
            fake.take_reads().len(),
            1,
            "the set reads its remote evidence once"
        );

        // A Goal editor who cannot read the local evidence revises the Goal
        // with evidence omitted while the other store is down: nothing is
        // read, and the evidence in force stays as the set declared it.
        fake.put(1, basis, Entry::Unavailable);
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        built
            .host()
            .engine()
            .grant_goal_access(
                &authz,
                &proxiima_core::GoalAudienceGrantInput {
                    goal: proxiima_core::GoalHandle::new(Uuid::parse_str(
                        set["goal_handle"].as_str().ok_or("goal_handle")?,
                    )?),
                    subject: guest,
                    role: Role::editor(),
                    expires_at: None,
                },
            )
            .await?;
        let guest_authz = space_authz(guest, vec![guest], Role::admin());
        let revise = || {
            call_test_model_tool(
                &tools,
                guest_authz.clone(),
                guest,
                "core_goal",
                serde_json::json!({
                    "action": "modify", "goal": set["handle"],
                    "schema_id": "core/simple-text-v1", "title": "kept-again",
                    "text": "kept-again", "body": {}, "idempotency_key": "kept-again",
                }),
            )
        };
        let kept = revise().await?;
        assert_eq!(
            kept["edge_count"], 0,
            "the revision declares no evidence: {kept}"
        );
        assert!(
            fake.take_reads().is_empty(),
            "an omitted list reads no other store"
        );
        let goals = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            "proxiima://goals?include_text=true",
        )
        .await?;
        let version = goals["goals"]
            .as_array()
            .ok_or("goals")?
            .iter()
            .find(|item| item["goal"] == kept["handle"])
            .ok_or("the revised version")?;
        assert_eq!(
            version["evidence"],
            serde_json::json!([local, basis.to_string()]),
            "{version}"
        );
        let replayed = revise().await?;
        assert_eq!(replayed["handle"], kept["handle"]);
        assert_eq!(replayed["idempotent_replay"], true, "{replayed}");

        // The remote evidence now answers as a goal-change Fact. A revision
        // that omits evidence names nothing, so it is not refused for it.
        fake.put(1, basis, goal_change_fact(basis));
        let revised = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_goal",
            serde_json::json!({
                "action": "modify", "goal": kept["handle"],
                "schema_id": "core/simple-text-v1", "title": "revised",
                "text": "revised", "body": {}, "idempotency_key": "revised",
            }),
        )
        .await?;
        assert!(fake.take_reads().is_empty());
        let direct = built
            .host()
            .engine()
            .modify_goal(
                &authz,
                &proxiima_core::GoalModifyRequest {
                    prerequisites: None,
                    owner,
                    prior_goal_id: proxiima_core::GoalId::new(Uuid::parse_str(
                        revised["handle"].as_str().ok_or("handle")?,
                    )?),
                    replacement: proxiima_core::verbs::goal_write::GoalPayloadWrite::from_payload(
                        "revised",
                        "revised",
                        proxiima_core::SimpleTextGoalV1 {},
                    )?,
                    authorship: proxiima_core::verbs::goal_write::GoalAuthorship::User,
                    request_id: proxiima_core::verbs::goal_write::IdempotencyKey::new(
                        "revised-direct",
                    )?,
                    evidence: None,
                    motivated_by: None,
                    author_self_perspective_id: None,
                },
            )
            .await?;
        assert_eq!(direct.edge_count, 0);
        // A supplied list is read again: the goal-change answer refuses it.
        let refused = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_goal",
            serde_json::json!({
                "action": "modify", "goal": direct.goal_id.into_inner().to_string(),
                "schema_id": "core/simple-text-v1", "title": "restated",
                "text": "restated", "body": {}, "evidence": [basis.to_string()],
                "idempotency_key": "restated",
            }),
        )
        .await
        .expect_err("supplied goal-change evidence refuses");
        assert_eq!(
            refused.kind(),
            proxiima::CoreMcpErrorKind::InvalidInput,
            "{refused}"
        );
        assert!(refused.to_string().contains("goal-change"), "{refused}");
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("goal revision evidence test failed");
}

/// `Proxiima.Goals.mayDeclareEvidence`: a lifecycle change declares no
/// evidence, so it reads none. Another store erases a child's evidence while
/// the child is paused; the child still resumes and is abandoned, its parent
/// closes, and the child's head lists the erased id, which a read answers as
/// not found.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one story: decompose, pause, erase, resume, abandon, close"
)]
async fn a_lifecycle_change_reads_no_evidence_another_store_erased() {
    let split_db = clone_split_core_db("proxiima_other_stores_lifecycle_erased")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let basis = remote_id(1, "erased-basis");
        let fake = Arc::new(FakeStores::default().with(
            1,
            basis,
            Entry::Readable(fact(basis, "remote basis")),
        ));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let goal = |args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, "core_goal", args)
        };
        let parent = goal(serde_json::json!({
            "action": "set", "schema_id": "core/simple-text-v1",
            "title": "parent", "text": "parent", "body": {}, "idempotency_key": "parent",
        }))
        .await?;
        let split = goal(serde_json::json!({
            "action": "decompose", "goal": parent["handle"],
            "children": [{"schema_id": "core/simple-text-v1", "title": "child",
                "text": "child", "body": {}, "evidence": [basis.to_string()]}],
            "idempotency_key": "split",
        }))
        .await?;
        let child = split["children"][0]["handle"]
            .as_str()
            .ok_or("child handle")?
            .to_owned();
        assert_eq!(
            fake.take_reads().len(),
            1,
            "the decompose reads its evidence"
        );

        let paused = goal(serde_json::json!({
            "action": "pause", "goal": child, "pending": "keep",
            "reason": "waiting on the other store", "idempotency_key": "pause",
        }))
        .await?;
        fake.erase(1, basis);
        let resumed = goal(serde_json::json!({
            "action": "resume", "goal": paused["handle"], "idempotency_key": "resume",
        }))
        .await?;
        let abandoned = goal(serde_json::json!({
            "action": "abandon", "goal": resumed["handle"], "idempotency_key": "abandon",
        }))
        .await?;
        assert!(
            fake.take_reads().is_empty(),
            "no lifecycle change reads evidence"
        );
        goal(serde_json::json!({
            "action": "mark_achieved", "goal": parent["handle"], "idempotency_key": "close",
        }))
        .await?;

        let head = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!(
                "proxiima://goal/{}",
                abandoned["handle"].as_str().ok_or("handle")?
            ),
        )
        .await?;
        assert_eq!(head["state"], "Abandoned", "{head}");
        assert_eq!(
            head["evidence"],
            serde_json::json!([basis.to_string()]),
            "{head}"
        );
        let erased = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!("proxiima://memory/{basis}"),
        )
        .await
        .expect_err("an erased memory is not returned");
        assert_eq!(
            erased.kind(),
            proxiima::CoreMcpErrorKind::NotFound,
            "{erased:?}"
        );
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("lifecycle over erased evidence test failed");
}

/// `Proxiima.Goals.evidenceStatement`: an achieve appends its completion
/// evidence after the evidence in force. Naming another store's id already in
/// force reads it once and lists it once.
#[tokio::test]
async fn an_achieve_naming_evidence_in_force_lists_it_once() {
    let split_db = clone_split_core_db("proxiima_other_stores_achieve_in_force")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let basis = remote_id(1, "achieve-basis");
        let fake = Arc::new(FakeStores::default().with(
            1,
            basis,
            Entry::Readable(fact(basis, "remote basis")),
        ));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let goal = |args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, "core_goal", args)
        };
        let set = goal(serde_json::json!({
            "action": "set", "schema_id": "core/simple-text-v1",
            "title": "achieved", "text": "achieved", "body": {},
            "evidence": [basis.to_string()], "idempotency_key": "set",
        }))
        .await?;
        fake.take_reads();
        let achieved = goal(serde_json::json!({
            "action": "mark_achieved", "goal": set["handle"],
            "evidence": [basis.to_string()], "idempotency_key": "achieve",
        }))
        .await?;
        assert_eq!(
            fake.take_reads().len(),
            1,
            "the achieve reads its list once"
        );
        let head = read_test_model_resource(
            &tools,
            authz.clone(),
            owner,
            &format!(
                "proxiima://goal/{}",
                achieved["handle"].as_str().ok_or("handle")?
            ),
        )
        .await?;
        assert_eq!(head["state"], "Achieved", "{head}");
        assert_eq!(
            head["evidence"],
            serde_json::json!([basis.to_string()]),
            "{head}"
        );
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("achieve over evidence in force test failed");
}

/// `Proxiima.Goals.changeFactRead`: a fork reads the source's pins of another
/// store again, so a goal-change Fact there is refused as a fresh origin is;
/// the store copies no such pin unread.
#[tokio::test]
async fn a_fork_reads_another_stores_pins_again() {
    let split_db = clone_split_core_db("proxiima_other_stores_fork_pins")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let basis = remote_id(1, "fork-basis");
        let fake = Arc::new(FakeStores::default().with(
            1,
            basis,
            Entry::Readable(fact(basis, "remote basis")),
        ));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |name: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, name, args)
        };
        let local = call(
            "core_remember",
            serde_json::json!({"title": "local fact", "body": "local basis", "tags": []}),
        )
        .await?;
        let derived = call(
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction", "title": "both", "body": "both",
                "source_handles": [local["handle"], basis.to_string()],
                "model_id": "test-model",
            }),
        )
        .await?;
        let source = derived["handle"].as_str().ok_or("handle")?.to_owned();
        let fork = |key: &'static str| {
            call(
                "core_fork",
                serde_json::json!({
                    "source": source.clone(), "owner": owner.into_inner(), "idempotency_key": key,
                }),
            )
        };
        fork("ordinary-fork").await?;

        // The Abstraction predates the rule: its remote origin now answers as
        // a goal-change Fact.
        fake.put(1, basis, goal_change_fact(basis));
        let refused = fork("goal-change-fork")
            .await
            .expect_err("a goal-change pin of another store refuses the fork");
        assert_eq!(
            refused.kind(),
            proxiima::CoreMcpErrorKind::InvalidInput,
            "{refused}"
        );
        assert!(refused.to_string().contains("goal-change"), "{refused}");

        // A host call that names no read of the remote pin copies nothing.
        let direct = built
            .host()
            .engine()
            .fork_memory(
                &authz,
                &proxiima_core::ForkMemoryRequest {
                    source: proxiima_core::MemoryId::new(Uuid::parse_str(&source)?),
                    destination: proxiima_core::MemoryDestination::Owner(owner),
                    request_id: proxiima_core::verbs::idempotency::IdempotencyKey::new(
                        "unread-fork",
                    )?,
                    other_store_pins: Vec::new(),
                },
            )
            .await
            .expect_err("an unread remote pin refuses the fork");
        assert!(
            direct.message.contains(proxiima_core::FORK_PIN_NOT_READ),
            "{direct}"
        );
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("fork remote pin test failed");
}

/// `Proxiima.Goals.requestReplay`: the exact retry of a committed Goal that
/// names evidence of another store answers the stored Goal and reads no
/// other store, so it answers while that store is down.
#[tokio::test]
async fn a_replayed_goal_set_reads_no_other_store() {
    let split_db = clone_split_core_db("proxiima_other_stores_set_replay")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let basis = remote_id(1, "set-basis");
        let fake = Arc::new(FakeStores::default().with(
            1,
            basis,
            Entry::Readable(fact(basis, "remote basis")),
        ));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let set = || {
            call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_goal",
                serde_json::json!({
                    "action": "set", "schema_id": "core/simple-text-v1",
                    "title": "set once", "text": "set once", "body": {},
                    "evidence": [basis.to_string()], "idempotency_key": "set-once",
                }),
            )
        };
        let first = set().await?;
        assert!(
            !fake.take_reads().is_empty(),
            "a fresh Goal reads its evidence"
        );

        fake.put(1, basis, Entry::Unavailable);
        let replayed = set().await?;
        assert_eq!(replayed["handle"], first["handle"]);
        assert_eq!(replayed["idempotent_replay"], true, "{replayed}");
        assert_eq!(
            fake.take_reads(),
            Vec::new(),
            "the replay reads no other store"
        );
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("replayed goal set test failed");
}

/// An exact retry of a committed achievement, decomposition or episode Goal
/// that names evidence of another store answers its stored result and reads
/// no other store, as a Goal set does.
#[tokio::test]
async fn a_replayed_goal_write_reads_no_other_store() {
    let split_db = clone_split_core_db("proxiima_other_stores_write_replay")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let basis = remote_id(1, "write-basis");
        let readable = || Entry::Readable(fact(basis, "remote basis"));
        let fake = Arc::new(FakeStores::default().with(1, basis, readable()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
                    .other_stores(fake.clone())
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, tool, args)
        };
        let set = |key: &str| {
            call(
                "core_goal",
                serde_json::json!({
                    "action": "set", "schema_id": "core/simple-text-v1",
                    "title": key, "text": key, "body": {}, "idempotency_key": key,
                }),
            )
        };
        let goal = set("achieve-me").await?["handle"].clone();
        let parent = set("decompose-me").await?["handle"].clone();
        let revised = set("modify-me").await?["handle"].clone();
        let evidence = serde_json::json!([basis.to_string()]);
        let writes = [
            // A modify that supplies another store's id answers its exact
            // retry from the stored result before reading that store
            // (`Proxiima.Goals.requestReplay`).
            (
                "core_goal",
                serde_json::json!({
                    "action": "modify", "goal": revised,
                    "schema_id": "core/simple-text-v1", "title": "revised",
                    "text": "revised", "body": {},
                    "evidence": evidence, "idempotency_key": "modify-once",
                }),
            ),
            (
                "core_goal",
                serde_json::json!({
                    "action": "mark_achieved", "goal": goal,
                    "evidence": evidence, "idempotency_key": "achieve-once",
                }),
            ),
            (
                "core_goal",
                serde_json::json!({
                    "action": "decompose", "goal": parent,
                    "children": [{"schema_id": "core/simple-text-v1", "title": "child",
                        "text": "child", "body": {}, "evidence": evidence}],
                    "idempotency_key": "decompose-once",
                }),
            ),
            (
                "core_episode_commit",
                serde_json::json!({
                    "goal": [{"schema_id": "core/simple-text-v1", "title": "episode goal",
                        "text": "episode goal", "body": {}, "evidence": evidence,
                        "idempotency_key": "episode-goal-once"}],
                }),
            ),
        ];
        for (tool, args) in writes {
            fake.put(1, basis, readable());
            let first = call(tool, args.clone()).await?;
            assert!(!fake.take_reads().is_empty(), "a fresh write reads: {args}");

            fake.put(1, basis, Entry::Unavailable);
            let replayed = call(tool, args.clone()).await?;
            assert_eq!(
                fake.take_reads(),
                Vec::new(),
                "the replay reads no other store: {args}"
            );
            if tool == "core_episode_commit" {
                assert_eq!(replayed["goals"], first["goals"], "{replayed}");
                assert_eq!(replayed["replayed"], first["goals"], "{replayed}");
            } else {
                assert_eq!(replayed["handle"], first["handle"], "{replayed}");
                assert_eq!(
                    replayed["children"][0]["handle"], first["children"][0]["handle"],
                    "{replayed}"
                );
                assert_eq!(replayed["idempotent_replay"], true, "{replayed}");
            }
        }
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("replayed goal write test failed");
}
