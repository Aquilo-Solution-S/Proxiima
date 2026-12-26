//! Persistent memory of conversations a person erased
//! (`Proxiima.Erased`).
//!
//! Two tables keep what a person deleted without keeping any words or title
//! (`Proxiima.Erased.keptOfAnErase`, `Proxiima.Erased.Kept`):
//! - `proxiima_core.erased_conversation`: `(owner_id, conversation_id, until_t, said_until)`
//! - `proxiima_core.erased_utterance_key`: `(owner_id, source_id, key_digest)`
//!
//! Every write checks both tables only AFTER taking the owner's shared fence,
//! while `begin_conversation_erase` and `erase_conversation_turns` take the
//! owner's exclusive fence first.

use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::idempotency::{KeyScope, RequestKey};
use proxiima_core::verbs::own_erase::{ConversationErasure, SeriesSelection};
use proxiima_core::{
    FactPayload as _, MemoryId, MemoryUuidGenerator, OwnerId, StorageError, StorageRule,
    UtteranceV1,
};
use sqlx::{Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::PgPlatformScope;
use crate::error::{internal, map_err, with_bounded_retry};

fn utterance_erased(detail: &'static str) -> StorageError {
    StorageError::Refused {
        rule: StorageRule::UtteranceErased,
        detail: detail.into(),
    }
}

/// Hold the per-conversation advisory lock for `(owner_id, conversation_id)`
/// (`hashtextextended('proxiima-conversation:' || owner || ':' || id, 0)`),
/// taken after the owner's exclusive fence and before sentence row locks.
pub(crate) async fn lock_conversation_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    conversation_id: &str,
) -> Result<(), StorageError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-conversation:' || $1::uuid || ':' || $2::text, 0))",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Hold the per-conversation advisory locks for every conversation touched by
/// `turns`, in ascending `conversation_id` order, after the owner's exclusive
/// fence and before sentence row locks.
pub(crate) async fn lock_conversations_of_turns_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    turns: &[Uuid],
) -> Result<(), StorageError> {
    if turns.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-conversation:' || $1::uuid || ':' || c.conversation_id, 0))
           FROM (SELECT DISTINCT conversation_id
                   FROM proxiima_core.utterance_v1
                  WHERE t = ANY($2::uuid[])
                  ORDER BY conversation_id) c",
    )
    .bind(owner_id)
    .bind(turns)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Record that `owner` chose to delete `conversation_id`, minting a
/// [`MemoryId`] strictly above every id the store holds, reading the database's
/// `clock_timestamp()` in the same transaction, and storing
/// `(owner, conversation_id, until_t, said_until)` under `owner`'s exclusive
/// fence (`Proxiima.Erased.idOfTheYes`,
/// `Proxiima.Erased.the_yes_passes_what_was_stored_before`,
/// `Proxiima.Erased.beforeTheYesIsJudgedBy`,
/// `Proxiima.Erased.a_message_after_the_yes_is_not_refused_by_a_fast_id`).
pub(crate) async fn begin_conversation_erase(
    platform: &PgPlatformScope,
    store_number: u16,
    uuid_generator: &MemoryUuidGenerator,
    owner: OwnerId,
    conversation_id: &str,
) -> Result<ConversationErasure, StorageError> {
    let conversation_id = conversation_id.trim().to_owned();
    if conversation_id.is_empty() {
        return Err(StorageError::ConstraintViolation(
            "conversation_id must be non-empty".into(),
        ));
    }
    with_bounded_retry(move || {
        let conversation_id = conversation_id.clone();
        async move {
            let mut tx = platform.begin().await?;
            crate::platform_scope::set_local_lock_timeout(
                tx.as_mut(),
                platform.fence_lock_timeout(),
            )
            .await?;
            // Exclusive owner fence first, then the conversation advisory lock:
            // any write under way finishes before the store's highest id and
            // database clock are read, and any write that arrives next waits
            // until this row commits (`Proxiima.Erased.idOfTheYes`).
            crate::access::fences::lock_owner_fences_exclusive_tx(&mut tx, &[owner]).await?;
            sqlx::query("SET LOCAL lock_timeout TO DEFAULT")
                .execute(tx.as_mut())
                .await
                .map_err(map_err)?;
            lock_conversation_tx(&mut tx, owner.into_inner(), &conversation_id).await?;
            crate::access::owner_registry::ensure_owner_row(&mut tx, &owner).await?;

            // Highest memory id anywhere in the store, read through the B-tree
            // indexes (`uuid` has `<`/`>` ordering, not a `max(uuid)` aggregate),
            // alongside the database's own `clock_timestamp()` for `said_until`.
            let (max_memory, max_conv, max_pin, said_until): (
                Option<Uuid>,
                Option<Uuid>,
                Option<Uuid>,
                OffsetDateTime,
            ) = sqlx::query_as(
                "SELECT (SELECT t FROM proxiima_core.memory_including_forgotten ORDER BY t DESC LIMIT 1),
                        (SELECT until_t FROM proxiima_core.erased_conversation ORDER BY until_t DESC LIMIT 1),
                        (SELECT t FROM proxiima_core.erased_pin_target ORDER BY t DESC LIMIT 1),
                        clock_timestamp()",
            )
            .fetch_one(tx.as_mut())
            .await
            .map_err(map_err)?;

            let floor = [max_memory, max_conv, max_pin].into_iter().flatten().max();
            let until_t = match floor {
                Some(floor) => uuid_generator
                    .new_uuid_after(store_number, floor)
                    .ok_or_else(|| {
                        StorageError::ConstraintViolation(
                            "memory UUID timestamp range exhausted".into(),
                        )
                    })?,
                None => uuid_generator.new_uuid(store_number),
            };

            upsert_erased_conversation(
                &mut tx,
                owner.into_inner(),
                &conversation_id,
                until_t,
                said_until,
            )
            .await?;
            tx.commit().await.map_err(map_err)?;
            Ok(ConversationErasure {
                until: MemoryId::new(until_t),
                said_until,
            })
        }
    })
    .await
}

async fn upsert_erased_conversation(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    conversation_id: &str,
    until_t: Uuid,
    said_until: OffsetDateTime,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO proxiima_core.erased_conversation
             (owner_id, conversation_id, until_t, said_until)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (owner_id, conversation_id) DO UPDATE
            SET until_t = CASE
                WHEN proxiima_core.erased_conversation.until_t > EXCLUDED.until_t
                    THEN proxiima_core.erased_conversation.until_t
                ELSE EXCLUDED.until_t
            END,
            said_until = GREATEST(proxiima_core.erased_conversation.said_until, EXCLUDED.said_until)",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(until_t)
    .bind(said_until)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Remember what a `PersonDeleted` conversation-turn erase destroyed: request
/// key digests (`r:...`) of the erased turns, and the conversation's
/// `(until_t, said_until)` row when the selection is
/// [`SeriesSelection::ConversationTurnsUntil`] (so a repeat after a restore
/// puts both columns back). Never stores digests of message words (receipt or
/// fingerprint rows). Called inside the erase transaction BEFORE
/// `erase_memory_series` deletes `proxiima_core.ingest_keys`
/// (`Proxiima.Erased.keptOfAnErase`,
/// `Proxiima.Erased.only_a_persons_erase_is_remembered`).
pub(crate) async fn record_person_deleted_erase(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    ts: &[Uuid],
    selection: &SeriesSelection,
) -> Result<(), StorageError> {
    let owner_id = owner.into_inner();
    if !ts.is_empty() {
        let utterance_source = KeyScope::Utterance.ledger_source();
        let request_like = format!(
            "{}%",
            proxiima_core::ledger!(Proxiima.Admission.requestRowPrefix)
        );
        sqlx::query(
            "INSERT INTO proxiima_core.erased_utterance_key (owner_id, source_id, key_digest)
             SELECT $1, source_id, ingest_key
               FROM proxiima_core.ingest_keys
              WHERE owner_id = $1
                AND t = ANY($2::uuid[])
                AND source_id = $3
                AND ingest_key LIKE $4
             ON CONFLICT (owner_id, source_id, key_digest) DO NOTHING",
        )
        .bind(owner_id)
        .bind(ts)
        .bind(&utterance_source)
        .bind(&request_like)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    }

    if let SeriesSelection::ConversationTurnsUntil {
        conversation_id,
        erasure,
    } = selection
    {
        let conversation_id = conversation_id.trim();
        if !conversation_id.is_empty() {
            crate::access::owner_registry::ensure_owner_row(tx.as_mut(), owner).await?;
            upsert_erased_conversation(
                tx,
                owner_id,
                conversation_id,
                erasure.until.into_inner(),
                erasure.said_until,
            )
            .await?;
        }
    }

    Ok(())
}

/// An arriving conversation turn, as far as an erase can have named it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ArrivingTurn<'a> {
    pub(crate) request: Option<&'a RequestKey>,
    pub(crate) conversation_id: Option<&'a str>,
    pub(crate) said_at: Option<OffsetDateTime>,
}

/// What the erases of its space leave of an arriving turn that is not stored
/// yet (`Proxiima.Erased.answers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// It may be stored. `floor` is the id its own has to pass, where its
    /// conversation was erased (`Proxiima.Erased.idOfALaterMessage`).
    Admitted { floor: Option<Uuid> },
    /// Its person erased it, for this reason.
    Erased(&'static str),
}

/// Judge `turns` against the remembered erased request keys and the
/// `(until_t, said_until)` rows of their conversations, one arrival per turn
/// in their order.
///
/// MUST be called AFTER the write's fences (while the owner's shared fence is
/// held), never before: a write that waited behind `begin_conversation_erase`
/// or `erase_conversation_turns` then observes the committed row
/// (`Proxiima.Erased.answers`, `Proxiima.Erased.idOfALaterMessage`,
/// `Proxiima.Erased.what_is_stored_after_the_yes_stays`,
/// `Proxiima.Erased.beforeTheYesIsJudgedBy`).
pub(crate) async fn judge_arrivals(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    turns: &[ArrivingTurn<'_>],
) -> Result<Vec<Arrival>, StorageError> {
    let keys: Vec<Option<String>> = turns
        .iter()
        .map(|turn| {
            let request = turn.request?;
            (request.scope() == KeyScope::Utterance).then(|| request.request_row_key())
        })
        .collect();
    let conversations: Vec<Option<&str>> = turns.iter().map(|turn| turn.conversation_id).collect();
    let remembered: Vec<(bool, Option<Uuid>, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT erased.key_digest IS NOT NULL, conversation.until_t, conversation.said_until
           FROM unnest($3::text[], $4::text[]) WITH ORDINALITY AS arrived(key, conversation_id, n)
           LEFT JOIN proxiima_core.erased_utterance_key erased
             ON erased.owner_id = $1 AND erased.source_id = $2
            AND erased.key_digest = arrived.key
           LEFT JOIN proxiima_core.erased_conversation conversation
             ON conversation.owner_id = $1
            AND conversation.conversation_id = arrived.conversation_id
          ORDER BY arrived.n",
    )
    .bind(owner_id)
    .bind(KeyScope::Utterance.ledger_source())
    .bind(&keys)
    .bind(&conversations)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(turns
        .iter()
        .zip(remembered)
        .map(|(turn, (key_erased, until_t, said_until))| {
            // The key counts under another conversation id or with changed
            // text too (`Proxiima.Erased.Arrives.underAnErasedMessagesKey`).
            if key_erased {
                return Arrival::Erased("utterance key was erased by its person");
            }
            // Never reads a time out of `until_t`.
            if let (Some(said_at), Some(said_until)) = (turn.said_at, said_until)
                && said_at < said_until
            {
                return Arrival::Erased("utterance was said before its conversation was erased");
            }
            Arrival::Admitted { floor: until_t }
        })
        .collect())
}

/// [`judge_arrivals`] for one Fact write, whatever its schema: the id floor of
/// an admitted turn, or the refusal of an erased one.
pub(crate) async fn check_utterance_admission(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    draft: &FactWriteCommand,
    conversation_id: Option<&str>,
) -> Result<Option<Uuid>, StorageError> {
    let is_utterance = conversation_id.is_some()
        || draft.schema_id.as_str() == UtteranceV1::SCHEMA_ID
        || draft
            .request
            .as_ref()
            .is_some_and(|request| request.scope() == KeyScope::Utterance);
    if !is_utterance {
        return Ok(None);
    }
    let turn = ArrivingTurn {
        request: draft.request.as_ref(),
        conversation_id,
        said_at: draft.occurred_at,
    };
    match judge_arrivals(tx, owner_id, &[turn]).await?.first() {
        Some(Arrival::Admitted { floor }) => Ok(*floor),
        Some(Arrival::Erased(detail)) => Err(utterance_erased(detail)),
        None => Err(internal("an arriving turn has no verdict".to_owned())),
    }
}

/// Floor for a `core/decision-v1` write whose new sentences name one or more
/// conversations: if any of those conversations has an `erased_conversation`
/// row, the decision's `t` (which becomes `noted_in`) is minted above the
/// highest `until_t`, even on a process whose clock runs behind.
pub(crate) async fn erased_conversation_floor_for_decision(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    conversation_ids: &[&str],
) -> Result<Option<Uuid>, StorageError> {
    if conversation_ids.is_empty() {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT until_t FROM proxiima_core.erased_conversation
          WHERE owner_id = $1 AND conversation_id = ANY($2::text[])
          ORDER BY until_t DESC
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(conversation_ids)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)
}

/// Oldest turns of one conversation under `owner_id` whose newest version id
/// is below `until` (`t < until`), live or forgotten, of the series `within`
/// alone where it names some.
pub(crate) async fn conversation_turns_until_seeds(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    conversation_id: &str,
    until: Uuid,
    within: Option<&[Uuid]>,
    limit: i64,
) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar(
        "WITH matching AS (
             SELECT DISTINCT m.handle
               FROM proxiima_core.utterance_v1 said
               JOIN proxiima_core.memory_including_forgotten m ON m.t = said.t
              WHERE m.owner_id = $1
                AND m.schema_id = $2
                AND said.conversation_id = $3
                AND ($5::uuid[] IS NULL OR m.handle = ANY($5))
         ), newest AS (
             SELECT DISTINCT ON (m.handle) m.handle, m.t
               FROM proxiima_core.memory_including_forgotten m
               JOIN matching USING (handle)
              ORDER BY m.handle, m.t DESC
         )
         SELECT t FROM newest
          WHERE t < $4
          ORDER BY t
          LIMIT $6",
    )
    .bind(owner_id)
    .bind(UtteranceV1::SCHEMA_ID)
    .bind(conversation_id)
    .bind(until)
    .bind(within)
    .bind(limit)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)
}

#[cfg(test)]
mod tests {
    use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactWriteCommand};
    use proxiima_core::verbs::idempotency::{
        ContentFingerprint, IdempotencyKey, KeyScope, KeyVerdict, RequestKey,
    };
    use proxiima_core::verbs::own_erase::{
        EraseCause, EraseMode, GivenWords, SeriesEraseOutcome, SeriesEraseRequest,
        SeriesEraseSelection, SeriesSelection,
    };
    use proxiima_core::{
        FactPayload as _, MemoryId, OwnerId, SidecarPayload, Speaker, StorageError, StorageRule,
        UserId, UtteranceV1, WriteSpaces,
    };
    use sqlx::{Postgres, Transaction};
    use uuid::Uuid;

    use super::{begin_conversation_erase, check_utterance_admission};
    use crate::test_fixtures::{create_user, fresh_pg};
    use proxiima_core::storage_ports::{
        FactIngestPort as _, OwnerWritePermit, WriteSessionFactory,
    };

    fn utterance_request(key: &str, conversation: &str, text: &str) -> RequestKey {
        let key = IdempotencyKey::new(key).expect("valid key");
        let fp = ContentFingerprint::builder(KeyScope::Utterance)
            .text("body", text)
            .bytes("speaker", Speaker::User.as_str().as_bytes())
            .text("conversation_id", conversation)
            .tags(std::iter::empty::<&str>())
            .build();
        RequestKey::new(KeyScope::Utterance, key, fp)
    }

    async fn assert_erased_in_tx(
        tx: &mut Transaction<'_, Postgres>,
        owner: OwnerId,
        key: &str,
        conversation: &str,
        text: &str,
    ) {
        let payload = UtteranceV1 {
            speaker: Speaker::User,
            conversation_id: conversation.into(),
            text: text.into(),
        };
        let draft = FactWriteCommand::from_payload("core/conversation/2", &payload)
            .request_key(utterance_request(key, conversation, text));
        let err = check_utterance_admission(tx, owner.into_inner(), &draft, Some(conversation))
            .await
            .expect_err("erased key must be refused");
        assert!(matches!(
            err,
            StorageError::Refused {
                rule: StorageRule::UtteranceErased,
                ..
            }
        ));
    }

    async fn store_utterance_for_test(
        pg: &crate::PgStorage,
        owner: OwnerId,
        key: &str,
        conversation: &str,
        text: &str,
    ) -> MemoryId {
        try_store_utterance(pg, owner, key, conversation, text, None)
            .await
            .expect("store turn")
            .memory_id
    }

    async fn fresh_pg_isolated_clock(
        prefix: &str,
        offset: time::Duration,
    ) -> (crate::PgStorage, proxiima_pg_testkit::DbGuard) {
        let (pg, database) = fresh_pg(prefix).await;
        (pg.with_clock_offset_for_tests(offset), database)
    }

    /// Inside the exact same transaction as `erase_series` (before commit),
    /// an erased key is already refused with `StorageRule::UtteranceErased` —
    /// including under another conversation id and with changed text.
    #[tokio::test]
    async fn erased_key_is_refused_in_the_same_transaction_and_after_commit() {
        let (pg, _database) =
            fresh_pg_isolated_clock("erased_key_same_tx", time::Duration::ZERO).await;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pg.pool_for_tests(), user)
            .await
            .expect("register user");

        let stored_id = store_utterance_for_test(
            &pg,
            owner,
            "turn-k1",
            "codex/harbour",
            "Keep the gate shut.",
        )
        .await;

        let erasure = begin_conversation_erase(
            &pg.platform_scope_for_host(),
            pg.store_number(),
            pg.uuid_generator(),
            owner,
            "codex/harbour",
        )
        .await
        .expect("begin erase");
        assert!(erasure.until.into_inner() > stored_id.into_inner());

        let selection = SeriesSelection::ConversationTurnsUntil {
            conversation_id: "codex/harbour".into(),
            erasure,
        };
        let request = SeriesEraseRequest {
            own_schemas: &[UtteranceV1::SCHEMA_ID.to_owned()],
            selection: SeriesEraseSelection::ConversationTurns(
                &selection,
                EraseCause::PersonDeleted {
                    given: GivenWords::Leave,
                },
            ),
            sidecar_table: None,
            max_series: 16,
            max_versions: 16,
            mode: EraseMode::Erase,
        };
        let context = crate::PgHostStateEraseContext::for_surfaces_for_tests(pg.surfaces().clone())
            .expect("erase context");

        // Run erase_series and check inside the SAME transaction before commit.
        let mut tx = pg.platform_transaction().await.expect("platform tx");
        context
            .lock_before_physical_erase(&mut tx, &owner)
            .await
            .expect("erase locks");
        let crate::verbs::series_erase::SeriesEraseWork::Applied {
            outcome: SeriesEraseOutcome::Erased(report),
            ..
        } = crate::verbs::series_erase::erase_series(
            &mut tx,
            pg.sidecars(),
            &context,
            &owner,
            &request,
            false,
        )
        .await
        .expect("erase_series")
        else {
            panic!("expected erased outcome");
        };
        assert_eq!(report.versions, [stored_id]);

        assert_erased_in_tx(
            &mut tx,
            owner,
            "turn-k1",
            "codex/other-fork",
            "Completely different text.",
        )
        .await;
        tx.commit().await.expect("commit erase");

        // Later transaction sees the same refusal.
        let mut later_tx = pg.platform_transaction().await.expect("later tx");
        assert_erased_in_tx(
            &mut later_tx,
            owner,
            "turn-k1",
            "codex/other-fork",
            "Completely different text.",
        )
        .await;
    }

    fn erased_vectors(name: &str) -> Vec<serde_json::Value> {
        let all: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        all[format!("Proxiima.Erased.{name}")]
            .as_array()
            .unwrap_or_else(|| panic!("missing vectors for {name}"))
            .clone()
    }

    async fn try_store_utterance(
        pg: &crate::PgStorage,
        owner: OwnerId,
        key: &str,
        conversation: &str,
        text: &str,
        occurred_at: Option<time::OffsetDateTime>,
    ) -> Result<proxiima_core::FactIngestOutcome, StorageError> {
        let write = utterance_write(owner, key, conversation, text, occurred_at);
        pg.ingest_authorized_fact(&write, &WriteSpaces::declined())
            .await
    }

    fn utterance_write(
        owner: OwnerId,
        key: &str,
        conversation: &str,
        text: &str,
        occurred_at: Option<time::OffsetDateTime>,
    ) -> AuthorizedFactWrite {
        let payload = UtteranceV1 {
            speaker: Speaker::User,
            conversation_id: conversation.into(),
            text: text.into(),
        };
        let mut draft = FactWriteCommand::from_payload("core/conversation/1", &payload)
            .with_lexical_language(Some("english".into()))
            .request_key(utterance_request(key, conversation, text));
        if let Some(at) = occurred_at {
            draft = draft.occurred_at(at);
        }
        AuthorizedFactWrite::new_for_tests(
            OwnerWritePermit::new_for_tests(owner, proxiima_core::MemoryKind::Fact),
            draft,
            UtteranceV1::sidecar_table().map(str::to_owned),
            Vec::new(),
        )
        .with_sidecar_payloads_for_tests(vec![SidecarPayload::fact(payload)])
    }

    async fn run_erase_once(
        pg: &crate::PgStorage,
        owner: OwnerId,
        selection: &SeriesSelection,
        cause: EraseCause,
    ) {
        let request = SeriesEraseRequest {
            own_schemas: &[UtteranceV1::SCHEMA_ID.to_owned()],
            selection: SeriesEraseSelection::ConversationTurns(selection, cause),
            sidecar_table: None,
            max_series: 16,
            max_versions: 16,
            mode: EraseMode::Erase,
        };
        let context = crate::PgHostStateEraseContext::for_surfaces_for_tests(pg.surfaces().clone())
            .expect("erase context");
        let mut tx = pg.platform_transaction().await.expect("platform tx");
        context
            .lock_before_physical_erase(&mut tx, &owner)
            .await
            .expect("erase locks");
        let work = crate::verbs::series_erase::erase_series(
            &mut tx,
            pg.sidecars(),
            &context,
            &owner,
            &request,
            false,
        )
        .await
        .expect("erase_series");
        assert!(matches!(
            work,
            crate::verbs::series_erase::SeriesEraseWork::Applied {
                outcome: SeriesEraseOutcome::Erased(_),
                ..
            }
        ));
        tx.commit().await.expect("commit erase");
    }

    /// A unit repeats a stored turn, and the erase takes it between the unit's
    /// read of the key and its read of the memory. The unit gets the refusal
    /// of an erased turn, not a failure to run again.
    #[tokio::test]
    async fn a_turn_erased_while_its_key_is_read_is_refused_as_erased() {
        let (pg, _database) =
            fresh_pg_isolated_clock("erased_mid_judgement", time::Duration::ZERO).await;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pg.pool_for_tests(), user)
            .await
            .expect("register user");
        store_utterance_for_test(&pg, owner, "k-1", "codex/mid", "Words.").await;
        let erasure = begin_conversation_erase(
            &pg.platform_scope_for_host(),
            pg.store_number(),
            pg.uuid_generator(),
            owner,
            "codex/mid",
        )
        .await
        .expect("begin erase");

        let write = utterance_write(owner, "k-1", "codex/mid", "Words.", None);
        let mut unit = WriteSessionFactory::begin(&pg, write.owner_write_permit().owner_scope())
            .await
            .expect("begin unit");
        let gate =
            crate::pause_point::arm(crate::pause_point::AFTER_LEDGER_READ, owner.into_inner());
        let declined = WriteSpaces::declined();
        let erase = async {
            gate.reached().await;
            run_erase_once(
                &pg,
                owner,
                &SeriesSelection::ConversationTurnsUntil {
                    conversation_id: "codex/mid".into(),
                    erasure,
                },
                EraseCause::PersonDeleted {
                    given: GivenWords::Leave,
                },
            )
            .await;
            gate.resume().await;
        };
        let (repeated, ()) = tokio::join!(unit.ingest_authorized_fact(&write, &declined), erase);
        assert!(
            matches!(
                repeated,
                Err(StorageError::Refused {
                    rule: StorageRule::UtteranceErased,
                    ..
                })
            ),
            "{repeated:?}"
        );
    }

    /// A schema evolution gives the key of a memory to its successor and
    /// deletes the memory, between a read of the key and the read of the
    /// memory. The key was claimed all the while, so it answers the successor.
    #[tokio::test]
    async fn a_key_that_moves_to_another_memory_while_it_is_read_answers_that_one() {
        let (pg, _database) =
            fresh_pg_isolated_clock("moved_mid_judgement", time::Duration::ZERO).await;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pg.pool_for_tests(), user)
            .await
            .expect("register user");
        let first = store_utterance_for_test(&pg, owner, "k-1", "codex/mid", "Words.").await;
        let successor = store_utterance_for_test(&pg, owner, "k-2", "codex/mid", "Words.").await;

        let request = utterance_request("k-1", "codex/mid", "Words.");
        let gate =
            crate::pause_point::arm(crate::pause_point::AFTER_LEDGER_READ, owner.into_inner());
        let mut tx = pg.platform_transaction().await.expect("platform tx");
        let evolve = async {
            gate.reached().await;
            let mut evolution = pg.pool_for_tests().begin().await.expect("begin evolution");
            sqlx::query("SET LOCAL session_replication_role = replica")
                .execute(evolution.as_mut())
                .await
                .expect("move without the guards");
            for change in [
                "UPDATE proxiima_core.ingest_keys SET t = $2 WHERE t = $1",
                "DELETE FROM proxiima_core.memory WHERE t = $1 AND t <> $2",
            ] {
                sqlx::query(change)
                    .bind(first.into_inner())
                    .bind(successor.into_inner())
                    .execute(evolution.as_mut())
                    .await
                    .expect("move the key");
            }
            evolution.commit().await.expect("commit evolution");
            gate.resume().await;
        };
        let (judged, ()) = tokio::join!(
            crate::verbs::request_keys::judge_request(&mut tx, &owner, &request),
            evolve
        );
        let KeyVerdict::Replay(replay) = judged.expect("judged") else {
            panic!("the key is claimed");
        };
        assert_eq!(replay.memory_id, successor.into_inner());
    }

    /// Replays `Proxiima.Erased.keptOfAnErase` against real PostgreSQL erases
    /// (`Proxiima.Erased.Kept`, `Proxiima.Erased.only_a_persons_erase_is_remembered`).
    #[tokio::test]
    async fn erased_kept_of_an_erase_matches_ledger_vectors() {
        let (pg, _database) =
            fresh_pg_isolated_clock("erased_kept_vectors", time::Duration::ZERO).await;
        let rows = erased_vectors("keptOfAnErase");
        assert_eq!(rows.len(), 3);
        for row in rows {
            let user = UserId::new(Uuid::now_v7());
            let owner = OwnerId::from(user);
            create_user(pg.pool_for_tests(), user)
                .await
                .expect("register user");
            store_utterance_for_test(&pg, owner, "k-1", "codex/v", "Words.").await;
            let (selection, cause) = match &row["in"][0] {
                serde_json::Value::String(s) if s == "aged" => (
                    SeriesSelection::ConversationTurnsBefore {
                        cutoff: time::OffsetDateTime::now_utc() + time::Duration::minutes(5),
                        kept_conversations: Vec::new(),
                    },
                    EraseCause::Aged,
                ),
                serde_json::Value::Object(map) => {
                    let erasure = begin_conversation_erase(
                        &pg.platform_scope_for_host(),
                        pg.store_number(),
                        pg.uuid_generator(),
                        owner,
                        "codex/v",
                    )
                    .await
                    .expect("begin erase");
                    let given = match map.get("personDeleted").and_then(|v| v[0].as_str()) {
                        Some("leave") => GivenWords::Leave,
                        Some("takeBack") => GivenWords::TakeBack,
                        other => panic!("unknown personDeleted {other:?}"),
                    };
                    (
                        SeriesSelection::ConversationTurnsUntil {
                            conversation_id: "codex/v".into(),
                            erasure,
                        },
                        EraseCause::PersonDeleted { given },
                    )
                }
                other => panic!("unknown cause {other}"),
            };
            run_erase_once(&pg, owner, &selection, cause).await;
            let (convs, keys): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM proxiima_core.erased_conversation WHERE owner_id = $1),
                        (SELECT count(*) FROM proxiima_core.erased_utterance_key WHERE owner_id = $1)",
            )
            .bind(owner.into_inner())
            .fetch_one(pg.pool_for_tests())
            .await
            .expect("counts");
            let kept = match (convs > 0, keys > 0) {
                (true, true) => "itsKeysAndTheYes",
                (false, true) => "itsKeysAlone",
                (false, false) => "nothing",
                (true, false) => "convOnly",
            };
            assert_eq!(row["out"], kept, "{row}");
        }
    }

    /// Replays `Proxiima.Erased.answers` against real PostgreSQL writes
    /// (`Proxiima.Erased.Arrives`, `Proxiima.Erased.Answered`,
    /// `Proxiima.Erased.what_was_said_before_the_yes_stays_away`,
    /// `Proxiima.Erased.an_erased_conversation_can_go_on`,
    /// `Proxiima.Erased.no_other_conversation_loses_a_message`).
    #[tokio::test]
    async fn erased_answers_match_ledger_vectors() {
        let (pg, _database) =
            fresh_pg_isolated_clock("erased_answers_vectors", time::Duration::ZERO).await;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pg.pool_for_tests(), user)
            .await
            .expect("register user");

        store_utterance_for_test(&pg, owner, "k-kept", "codex/kept", "Kept words.").await;
        store_utterance_for_test(&pg, owner, "k-gone", "codex/gone", "Gone words.").await;
        let erasure = begin_conversation_erase(
            &pg.platform_scope_for_host(),
            pg.store_number(),
            pg.uuid_generator(),
            owner,
            "codex/gone",
        )
        .await
        .expect("begin erase");
        run_erase_once(
            &pg,
            owner,
            &SeriesSelection::ConversationTurnsUntil {
                conversation_id: "codex/gone".into(),
                erasure,
            },
            EraseCause::PersonDeleted {
                given: GivenWords::Leave,
            },
        )
        .await;

        let rows = erased_vectors("answers");
        assert_eq!(rows.len(), 6);
        for row in rows {
            let res = match row["in"][0].as_str() {
                Some("newInAConversationNeverErased") => {
                    try_store_utterance(&pg, owner, "k-new", "codex/fresh", "Fresh.", None).await
                }
                Some("storedAlready") => {
                    try_store_utterance(&pg, owner, "k-kept", "codex/kept", "Kept words.", None)
                        .await
                }
                Some("underAnErasedMessagesKey") => {
                    try_store_utterance(&pg, owner, "k-gone", "codex/other", "Changed.", None).await
                }
                Some("saidBeforeTheYes") => {
                    try_store_utterance(
                        &pg,
                        owner,
                        "k-pre",
                        "codex/gone",
                        "Earlier.",
                        Some(erasure.said_until - time::Duration::seconds(5)),
                    )
                    .await
                }
                Some("saidAfterTheYes") => {
                    try_store_utterance(
                        &pg,
                        owner,
                        "k-post",
                        "codex/gone",
                        "Later.",
                        Some(erasure.said_until + time::Duration::seconds(5)),
                    )
                    .await
                }
                Some("withNoTimeInAnErasedConversation") => {
                    try_store_utterance(&pg, owner, "k-untimed", "codex/gone", "Untimed.", None)
                        .await
                }
                other => panic!("unknown arrives {other:?}"),
            };
            let answered = match res {
                Ok(out) if out.idempotent_replay => "asStoredBefore",
                Ok(_) => "stored",
                Err(StorageError::Refused {
                    rule: StorageRule::UtteranceErased,
                    ..
                }) => "erased",
                Err(err) => panic!("unexpected error for {row}: {err}"),
            };
            assert_eq!(row["out"], answered, "{row}");
        }
    }

    /// Replays `Proxiima.Erased.afterYesJudgedBy` on PostgreSQL
    /// (`Proxiima.Erased.YesClock`, `Proxiima.Erased.IdAgainstClock`,
    /// `Proxiima.Erased.beforeTheYesIsJudgedBy`,
    /// `Proxiima.Erased.a_message_after_the_yes_is_not_refused_by_a_fast_id`):
    /// when a fast writer pulls `until_t` an hour ahead of the database clock,
    /// `check_utterance_admission` still admits a message said 1s after
    /// `said_until`, whereas reading the time from `until_t` would refuse it.
    #[tokio::test]
    async fn erased_after_yes_judged_by_matches_ledger_vectors() {
        let (behind_pg, _db_behind) =
            fresh_pg_isolated_clock("erased_yes_clock_behind", time::Duration::ZERO).await;
        let (ahead_pg, _db_ahead) =
            fresh_pg_isolated_clock("erased_yes_clock_ahead", time::Duration::ZERO).await;
        let rows = erased_vectors("afterYesJudgedBy");
        assert_eq!(rows.len(), 4);
        for row in rows {
            let id_clock = row["in"][1].as_str().expect("idClock");
            let pg = if id_clock == "ahead" {
                &ahead_pg
            } else {
                &behind_pg
            };
            let user = UserId::new(Uuid::now_v7());
            let owner = OwnerId::from(user);
            create_user(pg.pool_for_tests(), user)
                .await
                .expect("register user");
            let writer = pg.with_clock_offset_for_tests(if id_clock == "ahead" {
                time::Duration::hours(1)
            } else {
                time::Duration::hours(-1)
            });
            store_utterance_for_test(&writer, owner, "k-seed", "codex/clk", "Seed.").await;
            let erasure = begin_conversation_erase(
                &pg.platform_scope_for_host(),
                pg.store_number(),
                pg.uuid_generator(),
                owner,
                "codex/clk",
            )
            .await
            .expect("begin erase");
            let said_at = erasure.said_until + time::Duration::seconds(1);
            let answered = match row["in"][0].as_str() {
                Some("theStoresClock") => {
                    match try_store_utterance(
                        pg,
                        owner,
                        "k-after",
                        "codex/clk",
                        "Right after yes.",
                        Some(said_at),
                    )
                    .await
                    {
                        Ok(_) => "stored",
                        Err(StorageError::Refused {
                            rule: StorageRule::UtteranceErased,
                            ..
                        }) => "erased",
                        Err(err) => panic!("unexpected error for {row}: {err}"),
                    }
                }
                Some("timeInTheId") => {
                    if said_at < erasure.until.created_at() {
                        "erased"
                    } else {
                        "stored"
                    }
                }
                other => panic!("unknown yesClock {other:?}"),
            };
            assert_eq!(row["out"], answered, "{row}");
        }
    }
}
