//! Decisions of one space that list the same sentence, as a correction and the
//! decision it corrects do, and what an act about one leaves in the others.

use proxiima_core::owner_inverse::{ExportAuthorization, OwnerExportTarget};
use proxiima_core::storage_ports::WriteSessionFactory;
use proxiima_core::verbs::own_erase::{
    EraseCause, EraseMode, GivenWords, SeriesEraseOutcome, SeriesEraseRequest,
    SeriesEraseSelection, SeriesSelection,
};
use proxiima_core::verbs::query::SidecarAtom;
use proxiima_core::{AuthzContext, Engine, OwnerRoles, SchemaId, SourceId};

use super::*;

const OTHER: &str = "The oven is slow.";

/// A correction of `earlier` that rests on `kept`, under a handle of its own.
async fn correct(
    pg: &PgStorage,
    owner: OwnerId,
    earlier: MemoryId,
    kept: &[Uuid],
    new: Vec<NewSentence>,
) -> TestResult<MemoryId> {
    let basis = DecisionBasis {
        corrects: Some(earlier),
        kept: kept.to_vec(),
        new,
    };
    write(pg, owner, "core/correct", basis, None).await
}

/// The search text of `decision`, which its projection has too.
async fn text_of(pool: &sqlx::PgPool, decision: MemoryId) -> TestResult<Option<String>> {
    let (text, indexed): (Option<String>, bool) = sqlx::query_as(
        "SELECT d.given_text, p.search_tsv = proxiima_core.lexical_tsv(p.lexical_language,
                    proxiima_core.lexical_join(VARIADIC ARRAY[d.statement, d.given_text]))
           FROM proxiima_core.decision_v1 d
           JOIN proxiima_core.projection p ON p.memory_id = d.t WHERE d.t = $1",
    )
    .bind(decision.into_inner())
    .fetch_one(pool)
    .await?;
    if indexed {
        Ok(text)
    } else {
        Err(format!("the search index has another text: {text:?}").into())
    }
}

/// What somebody does to the shared decision a correction was made from.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    TakeBack,
    MoveOn,
    EraseVersion,
    EraseDecision,
    EraseSource,
    /// The sayer deletes the conversation, for a decision in their own space.
    DeleteConversation,
}

/// A sayer whose decision a group holds, with one sentence given.
struct Shared {
    sayer: OwnerId,
    group: OwnerId,
    admin: OwnerId,
    decision: MemoryId,
    slot: Uuid,
}

impl Shared {
    /// The same decision before it was shared: its sayer's space holds it.
    async fn unshared(pg: &PgStorage) -> TestResult<Self> {
        let pool = pg.pool_for_tests();
        let said = sentence(WORDS, 1, None);
        let slot = said.slot;
        let sayer = owner(pool, "personal").await?;
        Ok(Self {
            sayer,
            group: sayer,
            admin: owner(pool, "personal").await?,
            decision: decide_on(pg, sayer, vec![said], None).await?,
            slot,
        })
    }

    async fn new(pg: &PgStorage) -> TestResult<Self> {
        let pool = pg.pool_for_tests();
        let said = sentence(WORDS, 1, None);
        let slot = said.slot;
        let sayer = owner(pool, "personal").await?;
        let (group, admin) = (owner(pool, "group").await?, owner(pool, "personal").await?);
        let decision = decide_on(pg, sayer, vec![said], None).await?;
        move_to(pg, decision, sayer, group).await?;
        give(pool, &[slot]).await?;
        Ok(Self {
            sayer,
            group,
            admin,
            decision,
            slot,
        })
    }

    async fn act(&self, pg: &PgStorage, act: Act) -> TestResult {
        match act {
            Act::TakeBack => {
                let cleared = pg
                    .take_back_sentences(&sayer_permit(self.sayer), &[self.slot])
                    .await?;
                assert_eq!(cleared, [self.slot]);
            }
            Act::MoveOn => move_to(pg, self.decision, self.group, self.admin).await?,
            Act::EraseVersion => {
                let context = PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?;
                let mut tx = pg.pool_for_tests().begin().await?;
                let version = self.decision.into_inner();
                erase_memory(&mut tx, &core_pg_sidecars(), &context, &self.group, version).await?;
                tx.commit().await?;
            }
            Act::EraseDecision => erase(pg, self.group, self.decision).await?,
            Act::EraseSource => {
                let source = SourceId::new("core/decide");
                let group_id = self.group.as_group();
                let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::GroupSourceScope {
                    group_id,
                    source_id: source.clone(),
                });
                let erased = pg
                    .erase_group_source_scope(&auth, group_id, &source, &surfaces())
                    .await?;
                assert!(
                    matches!(erased, OwnerEraseOutcome::Completed { .. }),
                    "{erased:?}"
                );
            }
            Act::DeleteConversation => {
                let selection = SeriesSelection::SidecarEquals {
                    schema: SchemaId::new(UtteranceV1::SCHEMA_ID.into()),
                    predicates: vec![(
                        "conversation_id".into(),
                        SidecarAtom::Text("codex/7f3a".into()),
                    )],
                };
                let given = GivenWords::Leave;
                let request = SeriesEraseRequest {
                    own_schemas: &[UtteranceV1::SCHEMA_ID.into()],
                    selection: SeriesEraseSelection::ConversationTurns(
                        &selection,
                        EraseCause::PersonDeleted { given },
                    ),
                    sidecar_table: UtteranceV1::sidecar_table(),
                    max_series: 1,
                    max_versions: 1,
                    mode: EraseMode::Erase,
                };
                let permit = OwnerWritePermit::admin_for_tests(self.sayer);
                let mut session = pg.begin_series_erase(&permit).await?;
                let erased = session.erase_series(&permit, &request).await?;
                assert!(
                    matches!(erased, SeriesEraseOutcome::Erased(_)),
                    "{erased:?}"
                );
                session.commit().await?;
            }
        }
        Ok(())
    }
}

/// Replays `Proxiima.Decisions.textFollows` for each act. A mark in the search
/// text of every decision of the group tells which ones the act made anew. The
/// correction came into the group after the words were given.
#[tokio::test]
async fn share_every_decision_that_lists_a_sentence_follows() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let rows = vectors["Proxiima.Decisions.textFollows"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 3);
    for act in [
        Act::TakeBack,
        Act::MoveOn,
        Act::EraseVersion,
        Act::EraseDecision,
        Act::EraseSource,
    ] {
        let shared = Shared::new(&pg).await?;
        let other = sentence(OTHER, 2, None);
        let others = [other.slot];
        let correction = correct(
            &pg,
            shared.sayer,
            shared.decision,
            &[shared.slot],
            vec![other],
        )
        .await?;
        move_to(&pg, correction, shared.sayer, shared.group).await?;
        give(pool, &others).await?;
        let both = format!("{WORDS}\n{OTHER}");
        assert_eq!(text_of(pool, correction).await?, Some(both), "{act:?}");
        let apart = correct(&pg, shared.group, shared.decision, &others, Vec::new()).await?;
        sqlx::query("UPDATE proxiima_core.decision_v1 SET given_text = 'a mark' WHERE t = ANY($1)")
            .bind([shared.decision, correction, apart].map(MemoryId::into_inner))
            .execute(pool)
            .await?;

        shared.act(&pg, act).await?;

        for row in rows {
            let decision = match row["in"][0].as_str().unwrap() {
                "named" => shared.decision,
                "besideIt" => correction,
                "listsItNot" => apart,
                unknown => panic!("unknown listing {unknown}"),
            };
            let text: Option<Option<String>> =
                sqlx::query_scalar("SELECT given_text FROM proxiima_core.decision_v1 WHERE t = $1")
                    .bind(decision.into_inner())
                    .fetch_optional(pool)
                    .await?;
            // None is left of an erased decision.
            let Some(text) = text else {
                assert_eq!(decision, shared.decision, "{act:?}");
                continue;
            };
            let followed = text.as_deref() != Some("a mark");
            assert_eq!(row["out"], followed, "{act:?} {row}: {text:?}");
        }
        assert_eq!(
            text_of(pool, correction).await?.as_deref(),
            Some(OTHER),
            "{act:?}: the words given beside stay"
        );
    }
    drop_db(&name).await?;
    Ok(())
}

/// Stops the first transaction that runs a statement of kind `$event` on
/// `$table`, right behind it, for as long as the test holds the lock 4711. A
/// transaction beside it goes on: it does not get the lock 4712.
macro_rules! stop_at {
    ($pool:expr, $table:literal, $event:literal) => {{
        for statement in [
            "CREATE OR REPLACE FUNCTION public.stop_here() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN
                 IF pg_try_advisory_xact_lock(4712) THEN
                     PERFORM pg_advisory_xact_lock_shared(4711);
                 END IF;
                 RETURN NULL;
             END $$",
            concat!(
                "CREATE TRIGGER stop_here AFTER ",
                $event,
                " ON proxiima_core.",
                $table,
                " FOR EACH STATEMENT EXECUTE FUNCTION public.stop_here()"
            ),
        ] {
            sqlx::query(statement).execute($pool).await?;
        }
    }};
}

/// How many backends of this database wait for a lock.
async fn waiting(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
          WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await?)
}

/// Run `first` until it stops with its rows written and nothing committed, then
/// `second` until it waits for the first or is done, and let the first go on.
async fn beside(
    pool: &sqlx::PgPool,
    first: impl Future<Output = TestResult>,
    second: impl Future<Output = TestResult>,
) -> TestResult {
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(4711)")
        .execute(&mut *gate)
        .await?;
    behind(pool, gate, first, second).await
}

/// [`beside`], where the first stops at what `gate` holds.
async fn behind(
    pool: &sqlx::PgPool,
    gate: sqlx::Transaction<'_, sqlx::Postgres>,
    first: impl Future<Output = TestResult>,
    second: impl Future<Output = TestResult>,
) -> TestResult {
    let done = std::sync::atomic::AtomicBool::new(false);
    let reached = async |count| -> TestResult {
        for _ in 0..500 {
            if done.load(std::sync::atomic::Ordering::SeqCst) || waiting(pool).await? >= count {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err(format!("{count} acts never waited").into())
    };
    let started = tokio::sync::Notify::new();
    let (first, second, opened) = tokio::join!(
        first,
        async {
            started.notified().await;
            let ended = second.await;
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            ended
        },
        async {
            let stands = reached(1).await;
            started.notify_one();
            stands?;
            reached(2).await?;
            gate.commit().await?;
            TestResult::Ok(())
        }
    );
    first?;
    second?;
    opened
}

/// A correction is written in the group, or moved there, beside a take back, a
/// move and an erase, each of the two first once. It ends without the words.
#[tokio::test]
async fn share_a_correction_beside_an_act_has_no_words() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    stop_at!(pool, "decision_v1", "INSERT OR UPDATE");
    let mut left = Vec::new();
    for act in [Act::TakeBack, Act::MoveOn, Act::EraseDecision] {
        for moved in [false, true] {
            for act_first in [false, true] {
                let case = format!("{act:?}, moved {moved}, act first {act_first}");
                let shared = Shared::new(&pg).await?;
                let (from, kept) = (shared.decision, [shared.slot]);
                let private = if moved {
                    Some(correct(&pg, shared.sayer, from, &kept, Vec::new()).await?)
                } else {
                    None
                };
                let arrived = std::sync::OnceLock::new();
                let arrive = async {
                    let correction = match private {
                        Some(private) => {
                            move_to(&pg, private, shared.sayer, shared.group).await?;
                            private
                        }
                        None => correct(&pg, shared.group, from, &kept, Vec::new()).await?,
                    };
                    arrived.set(correction).expect("one arrival");
                    TestResult::Ok(())
                };
                let done = if act_first {
                    Box::pin(beside(pool, shared.act(&pg, act), arrive)).await
                } else {
                    Box::pin(beside(pool, arrive, shared.act(&pg, act))).await
                };
                done.map_err(|error| format!("{case}: {error}"))?;
                let correction = *arrived.get().expect("an arrival");
                if !matches!(text_of(pool, correction).await, Ok(None)) {
                    left.push(case);
                }
            }
        }
    }
    assert!(left.is_empty(), "words are left: {left:#?}");
    drop_db(&name).await?;
    Ok(())
}

/// A forgotten correction is restored beside an act that takes the words away,
/// each of the two first once. Its search row ends without the words.
#[tokio::test]
async fn share_a_restore_beside_an_act_has_no_words() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    // The last row either of them writes, so what it wrote is all there.
    stop_at!(pool, "projection", "INSERT OR UPDATE");
    let mut left = Vec::new();
    for act in [
        Act::TakeBack,
        Act::MoveOn,
        Act::EraseDecision,
        Act::EraseSource,
        Act::DeleteConversation,
    ] {
        for act_first in [false, true] {
            let case = format!("{act:?}, act first {act_first}");
            let shared = if act == Act::DeleteConversation {
                Shared::unshared(&pg).await?
            } else {
                Shared::new(&pg).await?
            };
            let kept = [shared.slot];
            let correction = correct(&pg, shared.group, shared.decision, &kept, Vec::new()).await?;
            assert_eq!(text_of(pool, correction).await?.as_deref(), Some(WORDS));
            let permit = sayer_permit(shared.group);
            pg.forget_memory(&permit, correction).await?;
            let restore = async {
                let spaces = WriteSpaces::declined();
                assert!(pg.restore_memory(&permit, correction, &spaces).await?);
                TestResult::Ok(())
            };
            let done = if act_first {
                Box::pin(beside(pool, shared.act(&pg, act), restore)).await
            } else {
                Box::pin(beside(pool, restore, shared.act(&pg, act))).await
            };
            done.map_err(|error| format!("{case}: {error}"))?;
            // The index as well as the text it was made from.
            if !matches!(text_of(pool, correction).await, Ok(None)) {
                left.push(case);
            }
        }
    }
    assert!(left.is_empty(), "words are left: {left:#?}");
    drop_db(&name).await?;
    Ok(())
}

/// A colleague's corrections of a decision are imported, and the group moves the
/// decision meanwhile. The words the corrections list stay in the group, so the
/// move ends while the import stands behind its first search row, and neither
/// can wait for the other (`hold_listed`).
#[tokio::test]
async fn share_a_groups_move_waits_for_no_import_of_a_correction() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let sayer = owner(pool, "personal").await?;
    let (group, admin) = (owner(pool, "group").await?, owner(pool, "personal").await?);
    let said = vec![sentence(WORDS, 1, None), sentence("It rained.", 2, None)];
    let slots: Vec<Uuid> = said.iter().map(|said| said.slot).collect();
    let decision = decide_on(&pg, sayer, said, None).await?;
    move_to(&pg, decision, sayer, group).await?;
    give(pool, &slots).await?;
    // They wrote them in another store that held the same decision.
    let (elsewhere, theirs) = fresh().await?;
    let colleague = owner(theirs.pool_for_tests(), "personal").await?;
    let mut corrections = Vec::new();
    // Against the order of the move, so each could hold what the other wants.
    for kept in [slots[1], slots[0]] {
        let other = sentence(OTHER, 3, None);
        corrections.push(correct(&theirs, colleague, decision, &[kept], vec![other]).await?);
    }
    let target = OwnerExportTarget::PersonalOwner {
        user_id: colleague.as_user(),
    };
    let mut stream = Vec::new();
    let export = ExportAuthorization::new_for_tests(target);
    theirs
        .export_owner(&export, &surfaces(), &mut stream)
        .await?;
    let (engine, witness) = Engine::new_with_system_authority_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        std::sync::Arc::new(pg.clone()).storage_ports(),
    );
    let operator = AuthzContext::for_system(
        &witness,
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    stop_at!(pool, "projection", "INSERT");

    let mut gate = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(4711)")
        .execute(&mut *gate)
        .await?;
    let mut archive = stream.as_slice();
    let (imported, moved) = tokio::join!(engine.import_owner(&operator, &mut archive), async {
        for _ in 0..500 {
            if waiting(pool).await? > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let stands = waiting(pool).await? == 1;
        let moving = move_to(&pg, decision, group, admin);
        let moved = tokio::time::timeout(std::time::Duration::from_secs(5), moving).await;
        gate.commit().await?;
        moved.map_err(|_| "the move waits for the import")??;
        TestResult::Ok(stands)
    });
    imported.map_err(|error| format!("{error:?}"))?;
    assert!(moved?, "the import stopped nowhere");
    for correction in corrections {
        assert_eq!(text_of(pool, correction).await?.as_deref(), Some(OTHER));
    }
    drop_db(&elsewhere).await?;
    drop_db(&name).await?;
    Ok(())
}

/// Two sentences that a correction lists, one of each decision, are taken back
/// at once. Neither take back writes the words of the other again.
#[tokio::test]
async fn share_two_take_backs_beside_each_other_leave_no_word() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let shared = Shared::new(&pg).await?;
    let other = sentence(OTHER, 2, None);
    let slots = [shared.slot, other.slot];
    let correction = correct(&pg, shared.sayer, shared.decision, &slots[..1], vec![other]).await?;
    move_to(&pg, correction, shared.sayer, shared.group).await?;
    give(pool, &slots[1..]).await?;
    stop_at!(pool, "decision_v1", "UPDATE");
    let permit = sayer_permit(shared.sayer);
    let take = async |slot: &[Uuid]| -> TestResult {
        assert_eq!(pg.take_back_sentences(&permit, slot).await?, slot);
        Ok(())
    };
    beside(pool, take(&slots[..1]), take(&slots[1..])).await?;
    assert_eq!(text_of(pool, correction).await?, None);
    drop_db(&name).await?;
    Ok(())
}

/// Replays `Proxiima.Decisions.afterArrival`: a decision leaves a group for the
/// space of the person who said the sentence, or for that of another admin. What
/// somebody else said in it stays.
#[tokio::test]
async fn share_an_arrival_matches_ledger_vectors() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))?;
    let rows = vectors["Proxiima.Decisions.afterArrival"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 8);
    for row in rows {
        let shared = Shared::new(&pg).await?;
        // The group's own space stands for another person who said something.
        let theirs = sentence(OTHER, 2, None);
        let newest = decide_on(&pg, shared.group, vec![theirs], Some(shared.decision)).await?;
        if row["in"][1] == "deleted" {
            delete_original(pool, shared.slot).await?;
        }
        if row["in"][2] == "blank" {
            pg.take_back_sentences(&sayer_permit(shared.sayer), &[shared.slot])
                .await?;
        }
        let place = place_of(pool, shared.slot).await?;
        let to = match row["in"][0].as_str().unwrap() {
            "atItsSayer" => shared.sayer,
            "elsewhere" => shared.admin,
            unknown => panic!("unknown arrival {unknown}"),
        };
        move_to(&pg, shared.decision, shared.group, to).await?;

        let filled = row["out"] == "filled";
        let words: Option<String> =
            sqlx::query_scalar("SELECT words FROM proxiima_core.decision_sentence WHERE slot = $1")
                .bind(shared.slot)
                .fetch_one(pool)
                .await?;
        assert_eq!(words.is_some(), filled, "{row}");
        let text = if filled {
            format!("{WORDS}\n{OTHER}")
        } else {
            OTHER.to_owned()
        };
        assert_eq!(text_of(pool, newest).await?, Some(text), "{row}");
        let kept = place.filter(|_| row["in"][1] == "held" || filled);
        assert_eq!(place_of(pool, shared.slot).await?, kept, "{row}");
    }
    drop_db(&name).await?;
    Ok(())
}

/// What holds two sentences of one space until it commits.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Holds {
    /// A correction that lists both.
    Correction,
    TakeBack,
    /// A turn that proves both.
    Turn,
    /// An erase by source of the decision that introduced both.
    Erase,
}

impl Holds {
    async fn run(
        self,
        pg: &PgStorage,
        [sayer, holder]: [OwnerId; 2],
        decision: MemoryId,
        slots: &[Uuid],
    ) -> TestResult {
        match self {
            Self::Correction => {
                correct(pg, holder, decision, slots, Vec::new()).await?;
            }
            Self::TakeBack => {
                let cleared = pg.take_back_sentences(&sayer_permit(sayer), slots).await?;
                assert_eq!(cleared.len(), 2);
            }
            Self::Turn => store_turn(pg, sayer, format!("{WORDS} {OTHER}")).await?,
            Self::Erase => {
                let source = SourceId::new("core/decide");
                let user_id = sayer.as_user();
                let auth =
                    EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalSourceScope {
                        user_id,
                        source_id: source.clone(),
                        drop_event_id: "dropped".into(),
                    });
                let erased = pg
                    .erase_personal_source_scope(&auth, user_id, &source, &surfaces())
                    .await?;
                assert!(
                    matches!(erased, OwnerEraseOutcome::Completed { .. }),
                    "{erased:?}"
                );
            }
        }
        Ok(())
    }
}

/// Ends when two backends of this database wait for each other.
async fn crossed(pool: &sqlx::PgPool) -> TestResult {
    loop {
        let crossed: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity a, unnest(pg_blocking_pids(a.pid)) AS b(pid)
                  WHERE a.datname = current_database() AND a.pid = ANY(pg_blocking_pids(b.pid)))",
        )
        .fetch_one(pool)
        .await?;
        if crossed {
            return Err("they wait for each other".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A take back, a correction and a turn that proves them hold two sentences in
/// one order, whatever the order they were said or stored in, and so do an erase
/// by source and that turn. The one that is last in that order is held by a third
/// while two of them run: the first waits for it and the second for the first,
/// so when it is free, both end. The server looks for a deadlock only after a
/// minute here, so the test sees one before a retry repairs it.
///
/// An erase by source beside a correction is no pair here: it deletes the rows in
/// no order, so the two can wait for each other, and the one the server stops
/// runs again.
#[tokio::test]
async fn share_a_take_back_a_correction_and_a_turn_hold_two_sentences_in_one_order() -> TestResult {
    const ROW: &str = "SELECT 1 FROM proxiima_core.decision_sentence WHERE slot =
        (SELECT max(slot::text)::uuid FROM proxiima_core.decision_sentence WHERE slot = ANY($1))
        FOR UPDATE";
    const ORIGINAL: &str = "SELECT 1 FROM proxiima_core.decision_sentence_original
        WHERE slot = ANY($1) ORDER BY t DESC, slot DESC LIMIT 1 FOR UPDATE";
    let name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&name).await?;
    let admin = sqlx::PgPool::connect(&db_url(&name)).await?;
    sqlx::query(
        "DO $$ BEGIN
             EXECUTE format('ALTER DATABASE %I SET deadlock_timeout = %L', current_database(), '60s');
         END $$",
    )
    .execute(&admin)
    .await?;
    admin.close().await;
    let pg = PgStorage::connect_for_tests(db_url(&name)).await?;
    let pool = pg.pool_for_tests();
    for (acts, last) in [
        ([Holds::TakeBack, Holds::Correction], ROW),
        ([Holds::Correction, Holds::TakeBack], ROW),
        ([Holds::Turn, Holds::Correction], ROW),
        ([Holds::Correction, Holds::Turn], ROW),
        ([Holds::Erase, Holds::Turn], ORIGINAL),
        ([Holds::Turn, Holds::Erase], ORIGINAL),
    ] {
        for (later_first, two_versions) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let case = format!("{acts:?}, later first {later_first}, two versions {two_versions}");
            let sayer = owner(pool, "personal").await?;
            let mut said = vec![sentence(WORDS, 1, None), sentence(OTHER, 2, None)];
            said.sort_by_key(|said| said.slot);
            if later_first {
                said.reverse();
            }
            for (at, said) in said.iter_mut().enumerate() {
                said.place = SentencePlace::new(OffsetDateTime::UNIX_EPOCH, None, at);
            }
            let slots: Vec<Uuid> = said.iter().map(|said| said.slot).collect();
            let next = said.split_off(if two_versions { 1 } else { 2 });
            let mut decision = decide_on(&pg, sayer, said, None).await?;
            if two_versions {
                decision = decide_on(&pg, sayer, next, Some(decision)).await?;
            }
            let mut holder = sayer;
            if acts.contains(&Holds::TakeBack) {
                holder = owner(pool, "group").await?;
                move_to(&pg, decision, sayer, holder).await?;
                give(pool, &slots).await?;
            }
            let mut gate = pool.begin().await?;
            let held = sqlx::query(last).bind(&slots).execute(&mut *gate).await?;
            assert_eq!(held.rows_affected(), 1, "{case}");

            let [first, second] = acts.map(|act| act.run(&pg, [sayer, holder], decision, &slots));
            let both = Box::pin(behind(pool, gate, first, second));
            let done = tokio::select! {
                done = both => done,
                crossed = crossed(pool) => crossed,
            };
            done.map_err(|error| format!("{case}: {error}"))?;

            let proven: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM proxiima_core.decision_sentence_original o
                   JOIN proxiima_core.decision_sentence s USING (t, slot)
                  WHERE slot = ANY($1) AND o.proof = 'proven' AND s.proof = 'proven'",
            )
            .bind(&slots)
            .fetch_one(pool)
            .await?;
            let kept = acts.contains(&Holds::Turn) && !acts.contains(&Holds::Erase);
            assert_eq!(proven, if kept { 2 } else { 0 }, "{case}");
        }
    }
    drop_db(&name).await?;
    Ok(())
}
