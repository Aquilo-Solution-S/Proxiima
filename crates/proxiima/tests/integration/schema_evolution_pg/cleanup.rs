use super::*;

#[tokio::test]
async fn chain_cleanup_leaves_standard_rls_and_reruns_after_old_tables_are_gone() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 12,
        text: "cleanup-chain".into(),
    }])
    .await;
    let platform_url = seeded.db.platform_url().to_owned();
    let pg = PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let mut registry = SpiiceRegistry::new();
    register_v3(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let sidecars = sidecars_v3();
    let frozen = sidecars.freeze_against(&registry).unwrap();

    proxiima::run_core_and_spiice_migrations(&pg, AppV3::migrators(), &frozen)
        .await
        .unwrap();
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    let old_tables: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT to_regclass('evolution_test.fact_v1')::text, to_regclass('evolution_test.fact_v2')::text",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(old_tables, (None, None));
    let (v3_rls, v3_policy): (bool, i64) = sqlx::query_as(
        "SELECT c.relrowsecurity, (SELECT count(*) FROM pg_policies WHERE schemaname='evolution_test' AND tablename='fact_v3') FROM pg_class c WHERE c.oid='evolution_test.fact_v3'::regclass",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    assert!(v3_rls);
    assert!(v3_policy > 0);

    proxiima::run_core_and_spiice_migrations(&pg, AppV3::migrators(), &frozen)
        .await
        .unwrap();
    let completed: Vec<String> = sqlx::query_scalar(
        "SELECT evolution_id FROM proxiima_core.schema_evolution ORDER BY evolution_id",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    assert_eq!(completed, vec!["fact-v1-to-v2", "fact-v2-to-v3"]);
}

/// Release 1 moves version 1 to new ids and drops its table. Release 2 adds
/// the step to version 3. A store that skips release 1 runs both steps in one
/// run, with the drop between them.
#[tokio::test]
async fn a_table_dropped_between_two_pending_steps_does_not_stop_the_second() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 12,
        text: "skipped a release".into(),
    }])
    .await;
    let mut migrator = migrator(evolve_new_v1_to_v2);
    migrator.migrations.to_mut().push(Migration::new(
        ANCHOR_V3,
        Cow::Borrowed("drop version 1, create version 3"),
        MigrationType::Simple,
        "DROP TRIGGER memory_declares_evolution_test_fact_v1 ON proxiima_core.memory;
         DROP TABLE evolution_test.fact_v1;
         DELETE FROM proxiima_core.spiice_surface WHERE table_name = 'evolution_test.fact_v1';
         CREATE TABLE evolution_test.fact_v3 (
             t uuid PRIMARY KEY REFERENCES proxiima_core.memory(t) ON DELETE CASCADE,
             task_id uuid NOT NULL, ended_at bigint NOT NULL, text text NOT NULL
         );
         SELECT proxiima_core.install_sidecar('evolution_test', 'fact_v3', 'evolution-test');"
            .into_sql_str(),
        false,
    ));
    let pg = PgMigrationStorage::connect_with_config(
        seeded.db.platform_url(),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let mut registry = SpiiceRegistry::new();
    register_v3(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let frozen = sidecars_v3_with(evolve_new_v1_to_v2, evolve_v2_to_v3)
        .freeze_against(&registry)
        .unwrap();

    proxiima::run_core_and_spiice_migrations(
        &pg,
        vec![NamedMigrator::new(SPIICE, migrator)],
        &frozen,
    )
    .await
    .expect("both steps run");

    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    let stored: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT m.t, m.schema_id, f.text
           FROM proxiima_core.memory m LEFT JOIN evolution_test.fact_v3 f USING (t)",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    assert_eq!(stored.len(), 1, "the source memory is gone: {stored:?}");
    let (t, schema, text) = &stored[0];
    assert_ne!(*t, seeded.ids[0]);
    assert_eq!(schema, FactV3::SCHEMA_ID);
    assert_eq!(text, "skipped a release");
}
