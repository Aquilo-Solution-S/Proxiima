use super::{
    EntityKind, MemorySearchRequest, OwnerId, SearchCursor, SearchMode, SupersessionStatus,
};

/// A page's window covers the rows before it, the page and one more, and
/// changes only when it doubles; the client's `seen` cannot overflow it.
#[test]
fn the_relevance_window_grows_by_doubling_up_to_the_cap() {
    let window = |seen| {
        super::overfetch(
            10,
            1_000,
            Some(SearchCursor::Relevance {
                time_basis: proxiima_core::verbs::query::SearchTimeBasis::Created,
                score_bits: 0,
                memory_id: proxiima_core::MemoryId::new(uuid::Uuid::nil()),
                seen,
            }),
        )
    };
    assert_eq!(super::overfetch(10, 1_000, None), 200);
    for (seen, want) in [
        (10, 200),
        (189, 200),
        (190, 400),
        (389, 400),
        (390, 800),
        (790, 1_000),
        (u32::MAX, 1_000),
    ] {
        assert_eq!(window(seen), want, "after {seen} rows");
    }
}

/// The plan pins test the migrated candidate functions, so the scan must
/// call them: with either one dropped, the search that reaches it fails.
/// A note the ranked arm does not find reaches the substring arm; a store that
/// holds none of the schema does not.
#[tokio::test]
async fn each_scan_arm_calls_its_migrated_candidate_function() {
    use proxiima_core::storage_ports::MemoryReadPort;

    let owner = OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
    let note = proxiima_core::SpiiceRegistry::new()
        .freeze_or_panic_for_tests()
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("the core note projection")
        .clone();
    let mut req = request_with_tags();
    req.read_owners = vec![owner];
    req.scope = proxiima_core::verbs::query::MemorySearchScope::Owner(owner);
    req.tags.clear();
    for (function, holds_note, answers) in [
        (None, true, true),
        (Some("search_lexical_candidates"), false, false),
        (Some("search_substring_candidates"), true, false),
        (Some("search_substring_candidates"), false, true),
    ] {
        let (pg, _db) = crate::test_fixtures::fresh_pg("search_arm_fns").await;
        if holds_note {
            crate::test_fixtures::TestNote::new("Unrelated", "Says something else")
                .create(&pg, owner)
                .await
                .expect("a note");
        }
        if let Some(function) = function {
            let mut drop = proxiima_core::SqlText::new(
                "DO $$ BEGIN EXECUTE 'DROP FUNCTION ' || (
                         SELECT oid::regprocedure::text FROM pg_proc
                          WHERE proname = '",
            );
            drop.push(function).push(
                "'
                            AND pronamespace = 'proxiima_core'::regnamespace); END $$",
            );
            sqlx::query(drop)
                .execute(pg.pool_for_tests())
                .await
                .expect("drop the candidate function");
        }
        let found = pg
            .search_memories(Some(&scope), &req, std::slice::from_ref(&note))
            .await;
        assert_eq!(
            found.is_ok(),
            answers,
            "{function:?}, holds a note: {holds_note}: {found:?}"
        );
    }
}

/// One poll, so a combinator that waits on a future that never ends shows
/// as pending instead of hanging the test.
fn poll_once<F: Future>(future: F) -> std::task::Poll<F::Output> {
    std::pin::pin!(future).poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

/// A lexical error answers at once and drops what is already running beside
/// it, here a host index future that has been polled once and stays pending.
#[test]
fn a_lexical_error_drops_what_runs_beside_the_lexical_leg() {
    struct DropFlag<'a>(&'a std::cell::Cell<bool>);
    impl Drop for DropFlag<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let started = std::cell::Cell::new(false);
    let dropped = std::cell::Cell::new(false);
    let (beside_started, lexical_may_fail) = tokio::sync::oneshot::channel();
    let mut combined = std::pin::pin!(super::beside_lexical(
        async {
            lexical_may_fail.await.ok();
            Err(proxiima_core::StorageError::Unavailable("lexical".into()))
        },
        async {
            let _guard = DropFlag(&dropped);
            started.set(true);
            beside_started.send(()).ok();
            std::future::pending::<Result<(), proxiima_core::StorageError>>().await
        },
    ));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(matches!(
        combined.as_mut().poll(&mut cx),
        std::task::Poll::Pending
    ));
    assert!(
        started.get(),
        "the remote read started before lexical failed"
    );
    assert!(!dropped.get(), "the remote read is still pending");
    let found = combined.as_mut().poll(&mut cx);
    assert!(matches!(
        found,
        std::task::Poll::Ready(Err(proxiima_core::StorageError::Unavailable(fault)))
            if fault == "lexical"
    ));
    assert!(
        dropped.get(),
        "beside_lexical dropped the pending remote read on lexical error"
    );
}

/// An error beside the lexical leg waits for the lexical statements to end,
/// and their error comes first.
#[test]
fn an_error_beside_the_lexical_leg_waits_for_its_statements() {
    let (beside_ended, lexical_may_end) = tokio::sync::oneshot::channel();
    let found = poll_once(super::beside_lexical(
        async {
            lexical_may_end.await.ok();
            Err(proxiima_core::StorageError::Unavailable("lexical".into()))
        },
        async {
            beside_ended.send(()).ok();
            Err::<(), _>(proxiima_core::StorageError::Internal("beside".into()))
        },
    ));
    assert!(matches!(
        found,
        std::task::Poll::Ready(Err(proxiima_core::StorageError::Unavailable(fault)))
            if fault == "lexical"
    ));
}

/// The core contract's own projected sidecars stay declared alongside
/// the other spiices an unscoped request can reach.
#[test]
fn the_core_contract_declares_its_projected_sidecars() {
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    for projection in registry.search_projections().iter().filter(|projection| {
        proxiima_core::SPIICE_0.declares_sidecar_table(&projection.sidecar_table)
    }) {
        assert!(
            matches!(
                projection.band_comparability,
                proxiima_core::spiice::BandComparability::CoreBands
            ) && projection.rank_source.is_projection(),
            "spiice #0's own schemas must pass the gate they define"
        );
    }
    let mut by_contract = registry
        .search_projections()
        .iter()
        .map(|projection| projection.sidecar_table.as_str())
        .filter(|table| proxiima_core::SPIICE_0.declares_sidecar_table(table))
        .collect::<Vec<_>>();
    by_contract.sort_unstable();
    by_contract.dedup();
    assert_eq!(
        by_contract,
        vec![
            "proxiima_core.agent_derivation_v1",
            "proxiima_core.agent_note_v1",
            "proxiima_core.decision_v1",
            "proxiima_core.interpretation_v1",
            "proxiima_core.upload_v1",
            "proxiima_core.utterance_v1",
        ],
    );
    let mut by_prefix = registry
        .search_projections()
        .iter()
        .map(|projection| projection.sidecar_table.as_str())
        .filter(|table| table.starts_with("proxiima_core."))
        // A Goal's row, whose payload schemas are not spiice #0's sidecars.
        .filter(|table| *table != "proxiima_core.goal")
        .collect::<Vec<_>>();
    by_prefix.sort_unstable();
    by_prefix.dedup();
    assert_eq!(
        by_contract, by_prefix,
        "the ordinal and the schema-name prefix must still agree on core's own sidecars"
    );
}

/// Where each arm's owner predicate sits, and that the placeholders did
/// not shift when the LIKE bind left the ranked arm.
///
/// The ranked arm does not join `memory` at all: its owner is
/// `p.owner_id`, on the projection, which is the only spelling the
/// composite `gin(owner_id, search_tsv)` can serve. The substring arm's
/// sits on `memory`, at candidate time and not only at admit — a
/// sidecar carries no `owner_id`, so the loop drives from the owner
/// index and probes the sidecar by `t`.
///
/// The numbering is the mechanical hazard: `$7` is the owner set and
/// `$8` the participating-schema array, and a shift by one puts each
/// where the other belongs. This asserts the EMITTED SQL, so a shift
/// fails here.
#[test]
fn every_bind_is_where_the_scan_binds_it() {
    let note = proxiima_core::SpiiceRegistry::new()
        .freeze_or_panic_for_tests()
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("core/agent-note-v1 is a search surface")
        .clone();
    let mut req = request_with_tags();
    let spiice = super::SpiiceScan::new(vec![&note]).expect("fixture head declares render bands");

    let ranked = super::ranked_projection_sql(&spiice, &req, true).expect("ranked");
    let ranked = ranked.as_str();
    assert!(ranked.contains("lexical_scrub($1)"), "$1 is the query");
    assert!(ranked.contains("LIMIT $2"), "$2 is the overfetch budget");
    assert!(
        ranked.contains("p.tag && $3::text[]"),
        "$3 is the tag array"
    );
    // By COMPARISON, not by cast. `>= $4` / `<= $5` and `>= $5` /
    // `<= $4` cast identically and bind identically; only the direction
    // tells `since` from `until`, and swapping them leaves every other
    // test in the workspace green.
    assert!(
        ranked.contains("proxiima_core.memory_created_at(p.memory_id) >= $4"),
        "$4 is `since` — a LOWER bound"
    );
    assert!(
        ranked.contains("proxiima_core.memory_created_at(p.memory_id) <= $5"),
        "$5 is `until` — an UPPER bound"
    );
    assert!(
        ranked.contains("($6::uuid IS NULL OR p.memory_id < $6)"),
        "$6 is the recency cursor, and it pages DOWNWARD"
    );
    assert!(
        ranked.contains("p.owner_id = ANY($7::uuid[])"),
        "$7 is the owner set, ON THE PROJECTION, for the composite GIN"
    );
    assert!(
        ranked.contains("p.schema_id = ANY($8::text[])"),
        "$8 is the participating schema set, a row predicate now"
    );
    assert_binds_the_observed_window(ranked);
    assert!(
        !ranked.contains("length("),
        "the unused-parameter guard went with the LIKE bind it kept alive"
    );
    // The ranked arm's OWNER never comes through a join — that is what
    // the composite `gin(owner_id, search_tsv)` needs. The head
    // restriction names `memory` and `memory_head` in an EXISTS, so the
    // property is asserted directly rather than by a blanket string
    // test for `proxiima_core.live_memory`.
    assert!(
        !ranked.contains("m.owner_id"),
        "the ranked arm's owner is on the projection, never reached through memory"
    );
    assert!(
        ranked.contains("FROM proxiima_core.projection p, q"),
        "the projection is the driving relation"
    );

    let substring = super::substring_sql_for_tests(&[&note], &req).expect("substring");
    let substring = substring.as_str();
    assert!(substring.contains("LIKE $1 ESCAPE"), "$1 is the pattern");
    assert!(substring.contains("LIMIT $2"), "$2 is the overfetch budget");
    assert!(substring.contains("c.tags && $3::text[]"), "$3 is the tags");
    assert!(
        substring.contains("proxiima_core.memory_created_at(m.t) >= $4"),
        "$4 is `since` — a LOWER bound"
    );
    assert!(
        substring.contains("proxiima_core.memory_created_at(m.t) <= $5"),
        "$5 is `until` — an UPPER bound"
    );
    assert!(
        substring.contains("($6::uuid IS NULL OR m.t < $6)"),
        "$6 is the recency cursor, and it pages DOWNWARD"
    );
    assert!(
        substring.contains("FROM proxiima_core.live_memory source")
            && substring.contains("ON c.t = m.t"),
        "a sidecar carries no owner; the leg must drive from memory"
    );
    assert!(
        substring.contains("source.owner_id = ANY($7::uuid[])"),
        "$7 is the owner set, at candidate time and not only at admit"
    );
    assert!(
        substring.contains("source.schema_id = ANY($8::text[])"),
        "$8 is the MISSING schema set"
    );
    assert_binds_the_observed_window(substring);
    assert!(
        !substring.contains("websearch_to_tsquery"),
        "the substring arm referenced a query-side CTE it never read"
    );

    // Without tags the tag predicate is absent from both, and nothing
    // else moves: `$3` simply goes unmentioned.
    req.tags.clear();
    let untagged = super::ranked_projection_sql(&spiice, &req, true).expect("ranked");
    let untagged = untagged.as_str();
    assert!(!untagged.contains("p.tag"));
    assert!(untagged.contains("p.owner_id = ANY($7::uuid[])"));
}

/// `$13` and `$14` are when a row happened, from and to. `$9` to `$12` are the
/// function's own switches, which neither arm reads; past `$14` is a shift.
#[track_caller]
fn assert_binds_the_observed_window(sql: &str) {
    assert!(
        sql.contains(">= $13") && !sql.contains("<= $13"),
        "$13 is `observed_since`, a lower bound: {sql}"
    );
    assert!(
        sql.contains("<= $14") && !sql.contains(">= $14"),
        "$14 is `observed_until`, an upper bound: {sql}"
    );
    for unbound in ["$9", "$10", "$11", "$12", "$15"] {
        assert!(!sql.contains(unbound), "{unbound} is a shift: {sql}");
    }
}

/// One `EXISTS` probe per participating spiice, against THAT spiice's
/// projection table with THAT spiice's schema set, OR'ed — and no
/// table name reaches the SQL except through `PgIdent`.
#[test]
fn the_semantic_arm_probes_each_participating_spiice() {
    let note = proxiima_core::SpiiceRegistry::new()
        .freeze_or_panic_for_tests()
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("core/agent-note-v1 is a search surface")
        .clone();
    let mut req = request_with_tags();

    // Two spiices: one probe each, OR'ed, each with its own schema set.
    let mut docs = note.clone();
    docs.projection_table = "proxiima_docs.projection".into();
    let spiices = [
        super::SpiiceScan::new(vec![&note]).expect("fixture head declares render bands"),
        super::SpiiceScan::new(vec![&docs]).expect("fixture head declares render bands"),
    ];
    let two = super::semantic_candidate_admission_sql(&spiices, &req).expect("semantic");
    let two = two.as_str();
    let core = two
        .find("FROM proxiima_core.projection p")
        .expect("core probe");
    let foreign = two
        .find("FROM proxiima_docs.projection p")
        .expect("docs probe");
    assert!(core < foreign, "probes render in `spiices` order");
    assert!(two.contains(") OR EXISTS ("), "one probe per spiice, OR'ed");
    let first = two.find("p.schema_id = ANY($9::text[])").expect("$9");
    let second = two.find("p.schema_id = ANY($10::text[])").expect("$10");
    assert!(
        core < first && first < foreign && foreign < second,
        "$9 and $10 are the schema sets of the first and second spiice, in that order"
    );
    assert!(
        !two.contains("$11"),
        "two spiices bind ten parameters; an eleventh is a shift"
    );

    // The table name reaches the SQL only through `PgIdent`.
    let mut spliced = note.clone();
    spliced.projection_table = "proxiima_docs.projection p; DROP TABLE x".into();
    let hostile =
        [super::SpiiceScan::new(vec![&spliced]).expect("fixture head declares render bands")];
    assert!(
        super::semantic_candidate_admission_sql(&hostile, &req).is_err(),
        "an invalid projection table identifier is refused, not spliced"
    );

    // Without tags the same per-spiice probes remain, with schema sets
    // starting at `$8`.
    req.tags.clear();
    let untagged = super::semantic_candidate_admission_sql(&spiices, &req).expect("semantic");
    let untagged = untagged.as_str();
    assert!(untagged.contains("FROM proxiima_core.projection p"));
    assert!(untagged.contains("p.schema_id = ANY($8::text[])"));
    assert!(untagged.contains("FROM proxiima_docs.projection p"));
    assert!(untagged.contains("p.schema_id = ANY($9::text[])"));
    assert!(!untagged.contains("p.tag"));
    assert!(super::semantic_candidate_admission_sql(&hostile, &req).is_err());
}

/// Admission's filters are on the CANDIDATE side, in both arms, and
/// only when the request asked for them.
///
/// `request_with_tags` is `HeadsOnly` with `kind = Fact` — the tool
/// default and what `core_recall` sends. `IncludeSuperseded` must render
/// no head restriction: that request wants the revisions, so restricting
/// its window would be a different bug in the other direction. The two
/// filters are INDEPENDENT: a kind-filtered `IncludeSuperseded` request
/// is reachable
/// (`core_search_memories` takes both parameters) and still needs its
/// kind mirror.
#[test]
fn the_candidate_window_is_not_spent_on_rows_admit_will_drop() {
    let note = proxiima_core::SpiiceRegistry::new()
        .freeze_or_panic_for_tests()
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("core/agent-note-v1 is a search surface")
        .clone();
    let mut req = request_with_tags();
    let spiice = super::SpiiceScan::new(vec![&note]).expect("fixture head declares render bands");

    let ranked = super::ranked_projection_sql(&spiice, &req, true).expect("ranked");
    let ranked = ranked.as_str();
    assert!(
        ranked.contains("JOIN proxiima_core.memory_head hh")
            && ranked.contains("ON hh.handle = hm.handle AND hh.t = hm.t")
            && ranked.contains("WHERE hm.t = p.memory_id"),
        "HeadsOnly must reach the head through the memory row's handle, \
             not spend the window on superseded revisions"
    );
    let substring = super::substring_sql_for_tests(&[&note], &req).expect("substring");
    let substring = substring.as_str();
    assert!(
        substring.contains("FROM proxiima_core.memory_head hh")
            && substring.contains("WHERE hh.handle = m.handle AND hh.t = m.t"),
        "the substring window is shared across the missing schemas now; \
             it must not be spent on superseded revisions either"
    );

    assert!(
        ranked.contains("AND hm.kind = 'fact'"),
        "the projection has no kind column, so the kind filter admit \
             applies has to be mirrored through the memory row"
    );
    assert!(
        substring.contains("AND m.kind = 'fact'"),
        "…and the substring leg already holds that row, so it is a plain \
             column predicate there"
    );

    req.supersession = SupersessionStatus::IncludeSuperseded;
    let ranked = super::ranked_projection_sql(&spiice, &req, true).expect("ranked");
    let ranked = ranked.as_str();
    assert!(
        !ranked.contains("memory_head"),
        "IncludeSuperseded keeps the unfiltered window"
    );
    assert!(
        ranked.contains("AND hm.kind = 'fact'"),
        "…but the kind filter is independent of it: this request shape is \
             reachable and admit still applies the kind"
    );
    let substring = super::substring_sql_for_tests(&[&note], &req).expect("substring");
    let substring = substring.as_str();
    assert!(
        !substring.contains("memory_head"),
        "IncludeSuperseded keeps the unfiltered window"
    );

    req.kind = None;
    let ranked = super::ranked_projection_sql(&spiice, &req, true).expect("ranked");
    let ranked = ranked.as_str();
    assert_eq!(
        ranked
            .split_whitespace()
            .filter(|token| *token == "proxiima_core.live_memory")
            .count(),
        1,
        "with neither filter the ranked arm reads the memory of a match only \
             for a window on when it happened"
    );

    // ONE schema id registered under TWO kinds: `schema_id` cannot
    // narrow it away, so only the kind predicate keeps the doomed rows
    // out of the window.
    req.kind = Some(EntityKind::Perspective);
    let ranked = super::ranked_projection_sql(&spiice, &req, true).expect("ranked");
    let ranked = ranked.as_str();
    assert!(
        ranked.contains("FROM proxiima_core.live_memory hm\n") && !ranked.contains("memory_head"),
        "a kind-only restriction probes the memory row and nothing else"
    );
    assert!(
        ranked.contains("AND hm.kind = 'perspective'"),
        "the literal is the REQUEST's kind, not a constant"
    );
}

/// How `search_admit_sql` spells a top-level conjunct: a newline, the
/// WHERE body's indentation, and `AND `. The `OR` continuation lines
/// inside a predicate are indented further, so they do not count.
const ADMIT_PREDICATE_PREFIX: &str = "\n            AND ";

/// Admit's filters: owner, kind, `schema_id`, since, until — plus the
/// candidate id set itself, which is `m.t = ANY($1)` in the WHERE and
/// therefore not one of these. Five, and supersession makes six by
/// changing the FROM clause rather than adding a predicate.
///
/// This number exists to be hard to raise by accident. Raising it is a
/// claim that the candidate window already applies whatever was added.
const ADMIT_PREDICATES: usize = 5;

/// The class guard: every filter `search_admit_sql` applies is mirrored
/// on the candidate side.
///
/// Admit narrowing the hit set by something the candidate window
/// already spent slots on is the defect class this closes, and a claim
/// that the remaining filters are mirrored is exactly what cannot be
/// trusted in prose. So: enumerate admit's binds, require each to be
/// accounted for, and FAIL when admit grows one more.
///
/// Counting BINDS is not enough — a filter needs no bind at all.
/// `AND m.forgotten_at IS NULL` adds a predicate and no `$n`, so the
/// PREDICATE count is pinned as well.
#[test]
fn every_admit_filter_is_mirrored_on_the_candidate_side() {
    // Admit's binds, and where the candidate side answers each.
    const MIRRORS: &[(&str, &str)] = &[
        ("$1", "the candidate id set itself — this IS the window"),
        ("$2", "m.owner_id — `p.owner_id = ANY($7::uuid[])`"),
        (
            "$3",
            "kind — `admit_side_restriction` renders `hm.kind`/`m.kind`",
        ),
        ("$4", "schema_id — `p.schema_id = ANY($8::text[])`"),
        (
            "$5",
            "since — a `proxiima_core.memory_created_at(...) >= $4` row predicate",
        ),
        (
            "$6",
            "until — a `proxiima_core.memory_created_at(...) <= $5` row predicate",
        ),
    ];
    for heads_only in [false, true] {
        let admit = super::search_admit_sql(
            super::Searched::Memories,
            heads_only,
            super::SearchTimeBasis::Created,
        );
        let admit = admit.as_str();
        for (bind, why) in MIRRORS {
            assert!(
                admit.contains(bind),
                "admit no longer binds {bind} ({why}); re-derive the mirror"
            );
        }
        assert!(
            !admit.contains("$7"),
            "admit grew a seventh filter. Mirror it in \
                 `admit_side_restriction` or prove the candidate side already \
                 applies it, then extend MIRRORS. Do not delete this line."
        );
        // The bind-free door. `search_admit_sql` renders every top-level
        // conjunct at one indentation, so counting that spelling counts
        // the filters — including the ones that carry no `$n` and would
        // otherwise walk past MIRRORS unnoticed.
        assert_eq!(
            admit.matches(ADMIT_PREDICATE_PREFIX).count(),
            ADMIT_PREDICATES,
            "admit's predicate count moved. A filter with no bind is \
                 still a filter the candidate window has to know about: \
                 mirror it in `admit_side_restriction`, or prove the \
                 candidate side already applies it, then update this count \
                 and MIRRORS together. Do not delete this line."
        );
    }
    // …and supersession, which is not a bind but a shape.
    assert_ne!(
        super::search_admit_sql(
            super::Searched::Memories,
            true,
            super::SearchTimeBasis::Created
        ),
        super::search_admit_sql(
            super::Searched::Memories,
            false,
            super::SearchTimeBasis::Created
        ),
        "supersession is admit's seventh filter, spelled as a FROM clause"
    );
    assert!(
        super::search_admit_sql(
            super::Searched::Memories,
            true,
            super::SearchTimeBasis::Created
        )
        .as_str()
        .contains("EXISTS (SELECT 1 FROM proxiima_core.memory_head h"),
        "…and that is the shape `admit_side_restriction` mirrors"
    );
}

/// A request the builders can render every clause of.
pub(super) fn request_with_tags() -> MemorySearchRequest {
    let owner = OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::nil()));
    MemorySearchRequest {
        read_owners: vec![owner],
        kind: Some(EntityKind::Fact),
        tags: vec!["bucket-0".into()],
        ..MemorySearchRequest::matching(
            proxiima_core::verbs::query::MemorySearchScope::Owner(owner),
            "needle".into(),
            SearchMode::Lexical,
            8,
        )
    }
}

/// Reachability follows the projection contract, including without tags.
/// Comparable scores and the supported renderer remain separate gates.
#[test]
fn the_merge_admits_only_spiices_that_declare_a_comparable_shape() {
    let frozen = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let note = frozen
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("the core note projection")
        .clone();
    let mut foreign = note.clone();
    foreign.schema_id = proxiima_core::SchemaId::new("search-notes/note-v1".into());
    foreign.sidecar_table = "search_notes.note_v1".into();
    foreign.projection_table = "search_notes.projection".into();
    foreign.tag_column = None;
    let mut divergent = foreign.clone();
    divergent.band_comparability = proxiima_core::spiice::BandComparability::Divergent {
        why: "scores have another scale",
    };
    let mut divergent_core = note.clone();
    divergent_core.band_comparability = divergent.band_comparability;
    let mut unsupported = foreign.clone();
    unsupported.rank_source = proxiima_core::spiice::RankSource::SidecarWithProjectionOwner {
        why: "the spiice supplies its own renderer",
    };
    unsupported.render_bands = None;
    let mut request = request_with_tags();
    request.tags.clear();
    let reaches =
        |request: &MemorySearchRequest,
         projection: &proxiima_core::verbs::schema::MemorySearchProjection| {
            !super::core_search_spiices(request, std::slice::from_ref(projection)).is_empty()
        };
    for (shape, projection, expected) in [
        ("core", &note, true),
        ("comparable foreign without tags", &foreign, true),
        ("divergent core", &divergent_core, false),
        ("divergent", &divergent, false),
        ("unsupported renderer", &unsupported, false),
    ] {
        assert_eq!(reaches(&request, projection), expected, "{shape}");
    }
    let projections = [note.clone(), foreign.clone()];
    assert_eq!(super::core_search_spiices(&request, &projections).len(), 2);
    request.schema_id = Some(foreign.schema_id.clone());
    assert!(reaches(&request, &foreign));
    request.schema_id = Some(note.schema_id.clone());
    assert!(
        !reaches(&request, &foreign),
        "schema selection still narrows"
    );
    request.schema_id = None;
    request.kind = Some(EntityKind::Abstraction);
    assert!(!reaches(&request, &foreign), "kind selection still narrows");
    request.kind = None;
    assert!(reaches(&request, &foreign));
    request.tags = vec!["bucket-0".into()];
    assert!(
        !reaches(&request, &foreign),
        "a tag filter needs a tag column"
    );
    foreign.tag_column = Some("tags".into());
    assert!(reaches(&request, &foreign));
}

async fn insert_test_vector(
    pg: &crate::PgStorage,
    owner: OwnerId,
    entity: uuid::Uuid,
    space: &proxiima_core::EmbeddingSpace,
    x: f32,
) -> i64 {
    use proxiima_core::storage_ports::{EmbeddingWrite, EmbeddingWritePort, EmbeddingWriteProof};
    use proxiima_core::{EmbeddableEntityRef, MemoryId, MemoryKind, SpaceVector};

    let mut values = vec![0.0_f32; 384];
    values[0] = x;
    values[1] = (1.0 - x * x).max(0.0).sqrt();
    let vecs = [SpaceVector::new(space.clone(), values).unwrap()];
    pg.insert_embeddings(&[EmbeddingWrite {
        owner: &owner,
        entity: EmbeddableEntityRef::Memory {
            kind: MemoryKind::Fact,
            memory_id: MemoryId::new(entity),
        },
        vectors: &vecs,
        route_revision: None,
        proof: EmbeddingWriteProof::for_direct_write_for_tests(),
    }])
    .await
    .unwrap();
    sqlx::query_scalar(
        "SELECT vector_generation FROM proxiima_core.embedding_heads WHERE entity_id = $1",
    )
    .bind(entity)
    .fetch_one(pg.pool_for_tests())
    .await
    .unwrap()
}

/// The one admission of a hybrid search checks each host-index score's
/// generation: if `G+1` committed after the index answered, the score is
/// dropped, with the memory unless a word found it.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hybrid_admission_drops_superseded_remote_generation_and_preserves_lexical_hit() {
    use proxiima_core::storage_ports::InMemoryVectorIndex;
    use proxiima_core::{EmbeddingDim, EmbeddingSpace, SpaceVector, UserId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let index = Arc::new(InMemoryVectorIndex::default());
    let (pg, _db) =
        crate::test_fixtures::fresh_pg_host_index("hybrid_stale_gen", index.clone()).await;
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
    let space = EmbeddingSpace::new("hybrid-gen", EmbeddingDim::D384);
    let seed = |title: &str| {
        let pg = pg.clone();
        let title = title.to_owned();
        async move {
            crate::test_fixtures::TestNote::new(&title, "body")
                .create(&pg, owner)
                .await
                .unwrap()
                .memory_id
                .into_inner()
        }
    };
    let both_superseded = seed("needle").await;
    let semantic_only_superseded = seed("unrelated").await;
    let both_current = seed("needle").await;
    let g_both_old = insert_test_vector(&pg, owner, both_superseded, &space, 0.6).await;
    let g_sem_old = insert_test_vector(&pg, owner, semantic_only_superseded, &space, 0.6).await;
    let g_cur = insert_test_vector(&pg, owner, both_current, &space, 0.6).await;

    // Commit G+1 for the two superseded memories after the index answered.
    let _ = insert_test_vector(&pg, owner, both_superseded, &space, 0.99).await;
    let _ = insert_test_vector(&pg, owner, semantic_only_superseded, &space, 0.99).await;

    let mut req = request_with_tags();
    req.read_owners = vec![owner];
    req.scope = proxiima_core::verbs::query::MemorySearchScope::Owner(owner);
    req.mode = SearchMode::Hybrid;
    req.tags.clear();
    let mut query_vals = vec![0.0_f32; 384];
    query_vals[0] = 1.0;
    let query = SpaceVector::new(space, query_vals).unwrap();
    req.semantic = Some(query.clone());

    let candidate = |t, score, generation| proxiima_core::storage_ports::VectorCandidate {
        memory_id: proxiima_core::MemoryId::new(t),
        similarity_score: score,
        generation,
    };
    let round = proxiima_core::storage_ports::VectorCandidatePage::new(
        vec![
            candidate(both_superseded, 0.95, g_both_old),
            candidate(semantic_only_superseded, 0.99, g_sem_old),
            candidate(both_current, 0.75, g_cur),
        ],
        proxiima_core::storage_ports::CandidateBound::Complete,
    );
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let spiices = super::core_search_spiices(&req, registry.search_projections());
    let lexical = super::HitBatch {
        rows: vec![
            super::Hit::lexical(both_superseded, 0.8),
            super::Hit::lexical(both_current, 0.5),
        ],
        ..super::HitBatch::empty()
    };
    let mut tx = crate::owner_scope::begin_owner_transaction(pg.pool_for_tests(), &scope)
        .await
        .unwrap();
    let leg = super::SemanticLeg::new(
        &req,
        &spiices,
        &query,
        super::SemanticCandidates::Remote {
            index: index.as_ref(),
            routes: Vec::new(),
        },
        super::semantic_candidate_admission_sql_mode(&spiices, &req, true).unwrap(),
        200,
        Some(super::CandidateRound {
            page: round,
            left_out: f32::NEG_INFINITY,
        }),
    );
    let semantic = leg.scan(&mut tx, &req, &lexical).await.unwrap();
    tx.commit().await.unwrap();
    let mut hits = super::SearchHits {
        rows: BTreeMap::new(),
        bound: proxiima_core::storage_ports::CandidateBound::Complete,
        recency_resume_before: None,
    };
    super::merge_hits(&mut hits, lexical);
    super::merge_hits(&mut hits, semantic.batch);
    let mut admitted = super::admitted_results(&req, &hits.rows, semantic.admitted);
    super::hybrid::apply_hybrid_fusion(&req, &mut admitted, &hits.rows);

    let by_id: BTreeMap<uuid::Uuid, _> = admitted
        .into_iter()
        .map(|row| (row.memory_id.into_inner(), row))
        .collect();
    assert!(!by_id.contains_key(&semantic_only_superseded));
    let preserved = by_id
        .get(&both_superseded)
        .expect("independently admitted lexical hit must be preserved");
    assert_eq!(preserved.similarity_score.to_bits(), 0.0_f32.to_bits());
    assert_eq!(preserved.lexical_score.to_bits(), 0.8_f32.to_bits());
    assert_eq!(preserved.score.to_bits(), (0.5_f32 / 21.0_f32).to_bits());
    let current = by_id
        .get(&both_current)
        .expect("current generation hit stays admitted");
    assert_eq!(current.similarity_score.to_bits(), 0.75_f32.to_bits());
    assert_eq!(
        current.score.to_bits(),
        (0.5_f32 / 21.0_f32 + 0.5_f32 / 22.0_f32).to_bits(),
    );
}

#[test]
fn recency_min_score_scan_budget_bounds_batches_and_total_rows() {
    let max_scan_cap = 1_000_u32;
    let mut batch_budget = 20_u32;
    let mut scanned = 0_usize;
    let mut batches = Vec::new();
    while let Some(next) = super::next_recency_scan_batch(batch_budget, scanned, max_scan_cap) {
        batches.push(next);
        scanned += usize::try_from(next).unwrap();
        batch_budget = batch_budget.saturating_mul(2).min(max_scan_cap);
    }
    assert_eq!(batches, vec![20, 40, 80, 160, 320, 380]);
    assert_eq!(scanned, 1_000);
    assert_eq!(
        super::next_recency_scan_batch(batch_budget, scanned, max_scan_cap),
        None
    );
}

#[test]
fn rendered_band_score_matches_sql_rounding_for_substring_pruning() {
    let rendered = super::rendered_band_score(0.256);
    assert_eq!(rendered.to_bits(), 0.26_f32.to_bits());
    assert!(
        0.26_f32 <= rendered,
        "min_score=0.26 must not prune a substring band that renders as 0.26::real"
    );
    assert!(0.27_f32 > rendered);

    let band = proxiima_core::spiice::Band {
        name: "rescue",
        floor: 0.256,
        ceiling: 0.472,
        normalization: proxiima_core::spiice::TS_RANK_NORMALIZATION_NONE,
    };
    let rendered_max = super::rendered_band_max(band);
    assert_eq!(rendered_max.to_bits(), 0.48_f32.to_bits());
    assert!(
        0.475_f32 <= rendered_max,
        "min_score=0.475 must not prune a rescue band whose floor+width renders as 0.48::real"
    );
    assert!(0.49_f32 > rendered_max);
}

async fn forget(pg: &crate::PgStorage, owner: OwnerId, memory: proxiima_core::MemoryId) {
    let mut tx = pg.pool_for_tests().begin().await.unwrap();
    forget_on(&mut tx, owner, memory).await;
    tx.commit().await.unwrap();
}

async fn forget_on(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    owner: OwnerId,
    memory: proxiima_core::MemoryId,
) {
    let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(
        &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
    );
    crate::verbs::forget::forget_memory(
        tx,
        &crate::sidecars::core_pg_sidecars(),
        &surfaces,
        memory.into_inner(),
        owner.into_inner(),
    )
    .await
    .unwrap();
}

/// The rows go between a listing's statement and its admission, in that order
/// by construction. The page is empty, says there is more, and the listing
/// goes on at the row after them.
#[tokio::test]
async fn a_row_forgotten_during_a_listing_does_not_end_it() {
    use proxiima_core::verbs::query::{MemorySearchScope, SearchCursor, SearchTimeBasis};

    let (pg, _db) = crate::test_fixtures::fresh_pg("listing_forgotten").await;
    let frozen = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    for time_basis in [SearchTimeBasis::Created, SearchTimeBasis::Observed] {
        let owner = OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
        let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
        let mut written = Vec::new();
        for title in ["a", "b", "c", "d"] {
            written.push(
                crate::test_fixtures::TestNote::new(title, "body")
                    .create(&pg, owner)
                    .await
                    .unwrap()
                    .memory_id,
            );
        }
        let mut req = MemorySearchRequest::listing(MemorySearchScope::Owner(owner), 2);
        req.read_owners = vec![owner];
        req.kind = Some(EntityKind::Fact);
        req.time_basis = time_basis;
        let spiices = super::core_search_spiices(&req, frozen.search_projections());
        let mut tx = crate::owner_scope::begin_owner_transaction(pg.pool_for_tests(), &scope)
            .await
            .unwrap();

        let listed = super::list_on_connection(&mut tx, &req, &spiices, 2)
            .await
            .unwrap();
        forget(&pg, owner, written[3]).await;
        forget(&pg, owner, written[2]).await;
        let page = super::admit_listed_on_connection(&mut tx, &req, listed, 2)
            .await
            .unwrap();
        assert!(page.results.is_empty(), "{time_basis:?}: {page:?}");
        assert!(page.has_more, "{time_basis:?}: the listing has not ended");
        let (recency_at, memory_id) = page.recency_resume_before.expect("where it goes on");
        assert_eq!(memory_id, written[2], "{time_basis:?}");

        req.after = Some(SearchCursor::Recency {
            time_basis,
            recency_at,
            memory_id,
            seen: 0,
        });
        let next = super::listing_on_connection(&mut tx, &req, &spiices, 2)
            .await
            .unwrap();
        let read: Vec<_> = next.results.iter().map(|row| row.memory_id).collect();
        assert_eq!(read, [written[1], written[0]], "{time_basis:?}");
        assert!(!next.has_more, "{time_basis:?}");
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
async fn a_payload_read_leaves_out_a_memory_forgotten_since_its_search() {
    use proxiima_core::storage_ports::MemoryReadPort as _;
    use proxiima_core::{AgentNoteV1, FactPayload as _, MemoryGraphIdentity, SchemaVersion};

    let (pg, _db) = crate::test_fixtures::fresh_pg("payload_forgotten").await;
    let owner = OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
    let mut identities = Vec::new();
    for title in ["gone", "kept"] {
        identities.push(MemoryGraphIdentity {
            memory_id: crate::test_fixtures::TestNote::new(title, "body")
                .create(&pg, owner)
                .await
                .unwrap()
                .memory_id,
            owner,
            kind: EntityKind::Fact,
            schema_id: AgentNoteV1::schema_id(),
        });
    }
    let schemas = [proxiima_core::read_models::MemorySchemaSpec::new(
        EntityKind::Fact,
        AgentNoteV1::schema_id(),
        SchemaVersion::new(AgentNoteV1::SCHEMA_VERSION),
        AgentNoteV1::sidecar_table().map(str::to_owned),
    )];
    forget(&pg, owner, identities[0].memory_id).await;
    let rows = pg
        .load_memory_graph_payloads(Some(&scope), &identities, &schemas, true, &[])
        .await
        .expect("a forgotten memory is no error");
    let read: Vec<_> = rows.iter().map(|row| row.memory_id).collect();
    assert_eq!(read, [identities[1].memory_id]);
}

/// What `read` answers when `memory_id` is forgotten between its first
/// statement and its read of the note table: a lock on that table holds the
/// read there until the forgetting has committed.
async fn forgotten_during<T>(
    pg: &crate::PgStorage,
    owner: OwnerId,
    memory_id: proxiima_core::MemoryId,
    read: impl Future<Output = T>,
) -> T {
    let mut forgetting = pg.pool_for_tests().begin().await.unwrap();
    sqlx::query("LOCK TABLE proxiima_core.agent_note_v1 IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *forgetting)
        .await
        .unwrap();
    let forget_while_read_waits = async {
        // Other tests' databases carry the same table under the same OID.
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_database d ON d.oid = l.database
              WHERE d.datname = current_database() AND NOT l.granted
                AND l.relation = 'proxiima_core.agent_note_v1'::regclass)",
        )
        .fetch_one(pg.pool_for_tests())
        .await
        .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        forget_on(&mut forgetting, owner, memory_id).await;
        forgetting.commit().await.unwrap();
    };
    let (read, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(read, forget_while_read_waits)
    })
    .await
    .expect("the read reaches the note table");
    read
}

/// The schema of the notes these tests forget.
fn note_schemas() -> [proxiima_core::read_models::MemorySchemaSpec; 1] {
    use proxiima_core::{AgentNoteV1, FactPayload as _, SchemaVersion};

    [proxiima_core::read_models::MemorySchemaSpec::new(
        EntityKind::Fact,
        AgentNoteV1::schema_id(),
        SchemaVersion::new(AgentNoteV1::SCHEMA_VERSION),
        AgentNoteV1::sidecar_table().map(str::to_owned),
    )]
}

/// One snapshot shows a memory that goes during its read whole, in a search
/// and in a read by id.
#[tokio::test]
async fn a_memory_forgotten_during_its_read_is_read_whole() {
    use proxiima_core::storage_ports::{MemoryInspectPort as _, MemoryReadPort as _};
    use proxiima_core::{AgentNoteV1, FactPayload as _, MemoryGraphIdentity};

    let (pg, _db) = crate::test_fixtures::fresh_pg("payload_snapshot").await;
    let owner = OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
    let schemas = note_schemas();

    let found = crate::test_fixtures::TestNote::new("found", "body")
        .create(&pg, owner)
        .await
        .unwrap()
        .memory_id;
    let identities = [MemoryGraphIdentity {
        memory_id: found,
        owner,
        kind: EntityKind::Fact,
        schema_id: AgentNoteV1::schema_id(),
    }];
    let payloads = || pg.load_memory_graph_payloads(Some(&scope), &identities, &schemas, true, &[]);
    let rows = forgotten_during(&pg, owner, found, payloads())
        .await
        .expect("a memory forgotten during the read is no error");
    let [row] = rows.as_slice() else {
        panic!("the memory was there when the read began: {rows:?}")
    };
    assert_eq!(row.memory_id, found);
    assert_eq!(row.title.as_deref(), Some("found"));
    let after = payloads().await.unwrap();
    assert!(after.is_empty(), "it was forgotten: {after:?}");

    let named = crate::test_fixtures::TestNote::new("named", "body")
        .create(&pg, owner)
        .await
        .unwrap()
        .memory_id;
    let by_id = || pg.load_memory_by_id(Some(&scope), named, &schemas);
    let read = forgotten_during(&pg, owner, named, by_id())
        .await
        .expect("a memory forgotten during its read by id is no error")
        .expect("the memory was there when the read began");
    assert!(read.payload.is_some(), "{read:?}");
    assert!(by_id().await.unwrap().is_none(), "it was forgotten");
}

/// The same for the reads of several, by their ids and by the object they
/// cite: the others of the batch stay, before and after.
#[tokio::test]
async fn a_batch_reads_a_memory_forgotten_during_it_whole() {
    use proxiima_core::storage_ports::{CitationPort as _, MemoryInspectPort as _};

    let (pg, _db) = crate::test_fixtures::fresh_pg("batch_snapshot").await;
    let owner = OwnerId::from(proxiima_core::UserId::new(uuid::Uuid::now_v7()));
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
    let (owners, schemas) = ([owner], note_schemas());
    // The owner is known from its first memory on.
    crate::test_fixtures::TestNote::new("first", "body")
        .create(&pg, owner)
        .await
        .unwrap();
    let object: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/bytes-v1', $2) RETURNING blob_id",
    )
    .bind(owner.into_inner())
    .bind([7_u8; 32].as_slice())
    .fetch_one(pg.pool_for_tests())
    .await
    .unwrap();
    let citing = async |title| {
        crate::test_fixtures::TestNote::new(title, "body")
            .blob(object)
            .create(&pg, owner)
            .await
            .unwrap()
            .memory_id
    };
    let ids = |read: Vec<proxiima_core::read_models::MemorySnapshot>| {
        assert!(
            read.iter().all(|memory| memory.payload.is_some()),
            "{read:?}"
        );
        let ids = read.iter().map(|memory| memory.memory_id);
        ids.collect::<std::collections::HashSet<_>>()
    };

    let (kept, going) = (citing("kept").await, citing("going").await);
    let both = [kept, going];
    let by_ids = || pg.load_memories_by_ids(Some(&scope), &owners, &both, &schemas);
    let read = forgotten_during(&pg, owner, going, by_ids())
        .await
        .expect("a memory forgotten during its read among several is no error");
    assert_eq!(ids(read), both.into());
    assert_eq!(ids(by_ids().await.unwrap()), [kept].into());

    let going = citing("going too").await;
    let of_object = || pg.facts_citing_object(Some(&scope), &owners, object, &schemas, None, 10);
    let read = forgotten_during(&pg, owner, going, of_object())
        .await
        .expect("a Fact forgotten while the Facts of its object are read is no error");
    assert_eq!(ids(read.facts), [kept, going].into());
    assert_eq!(ids(of_object().await.unwrap().facts), [kept].into());
}

#[test]
fn lower_bound_past_the_last_whole_tick_is_refused() {
    let mut req = MemorySearchRequest::listing(super::MemorySearchScope::Readable, 1);
    req.time_basis = super::SearchTimeBasis::Observed;
    req.since = Some(time::PrimitiveDateTime::MAX.assume_utc());
    assert!(matches!(
        super::align_bounds(&mut req),
        Err(proxiima_core::StorageError::ConstraintViolation(_))
    ));
}

/// `Proxiima.Search.windowHoldsTurn` as the statements apply it.
#[test]
fn window_holds_turn_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors are valid JSON");
    let rows = vectors["Proxiima.Search.windowHoldsTurn"]
        .as_array()
        .expect("ledger rows");
    assert_eq!(rows.len(), 8);
    for row in rows {
        let [ranked, windowed, sent] = [0, 1, 2].map(|at| row["in"][at].as_bool().expect("a flag"));
        assert_eq!(
            row["out"],
            super::window_holds_turn(ranked, windowed, sent),
            "{row}"
        );
    }
}

/// A Fact admitted at the last instant its day may lie ahead is stored under an
/// id that tells the millisecond alone. The narrowing by storing keeps it.
#[test]
fn a_fact_at_the_edge_of_the_future_is_stored_within_its_window() {
    let millisecond = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000);
    let now = millisecond + time::Duration::microseconds(500);
    let day = now + proxiima_core::OCCURRED_AT_FUTURE_BOUND;
    let minted = super::since_floor(millisecond);
    let first = super::stored_since(Some(day)).map(super::since_floor);
    assert_eq!(first, Some(minted));
}
