//! A forget or restore that names no space acts in the memory's own home
//! when the caller writes it, so a handle read across spaces needs no space
//! beside it. Outside the caller's write reach, a host write veto included,
//! it answers as an absent memory does.

use super::goal_evidence_kinds::{Env, handle_of};
use super::*;
use proxiima::spiice::{AuthorizationHook, AuthzInput, AuthzOperation, AuthzVeto};
use serde_json::json;
use std::sync::Mutex;

/// Owners the hook vetoes every write on. Each test uses fresh owners.
static WRITE_VETOED: Mutex<Vec<OwnerId>> = Mutex::new(Vec::new());

#[derive(Debug)]
struct WriteVetoHook;

impl AuthorizationHook for WriteVetoHook {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        let vetoed = WRITE_VETOED
            .lock()
            .expect("veto set")
            .contains(input.resolved);
        if vetoed && matches!(input.operation, AuthzOperation::Write { .. }) {
            return Err(AuthzVeto("host veto on this owner".into()));
        }
        Ok(())
    }
}

struct WriteVetoApp;

impl SpiiceBundle for WriteVetoApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), proxiima_core::SpiiceRegistryError> {
        registry.add_authorization_hook(Arc::new(WriteVetoHook));
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for WriteVetoApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "write-veto-test",
            title: "Write Veto Test",
            version: "1",
        }
    }
}

/// What a caller observes of a refused call, with the id it named replaced,
/// so two refusals compare equal iff the caller cannot tell them apart.
fn observed(err: &proxiima::CoreMcpError, id: &str) -> String {
    format!("{err:?}").replace(id, "<id>")
}

/// A well-formed local id that names nothing: `existing` with its random
/// tail flipped, so the store number still says "this store".
fn absent_local_id(existing: &str) -> String {
    let mut bytes = *existing.parse::<Uuid>().expect("a memory id").as_bytes();
    for byte in &mut bytes[12..] {
        *byte ^= 0xff;
    }
    Uuid::from_bytes(bytes).to_string()
}

#[tokio::test]
async fn a_group_memory_is_forgotten_and_restored_by_its_handle_alone() {
    let db = clone_split_core_db("proxiima_forget_by_handle")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let writer = OwnerId::from(UserId::new(Uuid::now_v7()));
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(writer)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let pg = storage(&db).await?;
        seed_group_membership(&pg, &group, Relation::Editor, &writer).await;
        seed_group_membership(&pg, &group, Relation::Viewer, &reader).await;
        let editor = space_authz(writer, vec![writer, group], Role::editor());
        let viewer = space_authz(reader, vec![reader, group], Role::viewer());

        let kept = call_test_model_tool(
            &tools,
            editor.clone(),
            writer,
            "core_remember",
            serde_json::json!({"space": group.to_string(), "title": "group note", "body": "kept in the group", "tags": []}),
        )
        .await?;
        let memory = kept["handle"].as_str().expect("handle").to_owned();
        let absent = absent_local_id(&memory);
        let call = |authz, at, tool: &'static str, id: &str| {
            call_test_model_tool(&tools, authz, at, tool, serde_json::json!({"memory": id}))
        };

        // The group memory is readable but not writable for the viewer: its
        // forget and restore are refused as for a memory that does not exist.
        for tool in ["core_forget", "core_restore"] {
            let refused = call(viewer.clone(), reader, tool, &memory)
                .await
                .expect_err("outside write reach");
            let missing = call(viewer.clone(), reader, tool, &absent)
                .await
                .expect_err("absent memory");
            assert_eq!(
                refused.kind(),
                proxiima::CoreMcpErrorKind::NotFound,
                "{tool}: {refused:?}"
            );
            assert_eq!(observed(&refused, &memory), observed(&missing, &absent), "{tool}");
        }

        // The editor's session is bound to its personal owner; the handle
        // alone forgets and restores the memory in the group.
        let forgotten = call(editor.clone(), writer, "core_forget", &memory).await?;
        assert_eq!(forgotten, serde_json::json!({"forgotten": [memory]}));
        let refused = call(viewer.clone(), reader, "core_restore", &memory)
            .await
            .expect_err("a forgotten memory outside write reach");
        let missing = call(viewer, reader, "core_restore", &absent)
            .await
            .expect_err("absent memory");
        assert_eq!(observed(&refused, &memory), observed(&missing, &absent));
        let restored = call(editor, writer, "core_restore", &memory).await?;
        assert_eq!(restored, serde_json::json!({"restored": [memory]}));

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("forget by handle test failed");
}

/// The scope gate does not judge an omitted space by the session's owner: a
/// session bound to a group its caller only views forgets and restores, by
/// handle, a memory in another group the caller edits. A caller whose
/// palette leaves the tool out is still refused the tool.
#[tokio::test]
async fn a_viewer_session_forgets_by_handle_a_memory_its_caller_edits_elsewhere() {
    let db = clone_split_core_db("proxiima_forget_by_handle_viewer_session")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let person = OwnerId::from(UserId::new(Uuid::now_v7()));
        let viewed = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let edited = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(person)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let pg = storage(&db).await?;
        seed_group_membership(&pg, &viewed, Relation::Viewer, &person).await;
        seed_group_membership(&pg, &edited, Relation::Editor, &person).await;
        let roles = [(viewed, Role::viewer()), (edited, Role::editor())];
        let authz = verified(AuthzContext::for_subject_with_role(
            person.as_user(),
            roles,
            AuthPath::HostBearer,
        ));
        let kept = call_test_model_tool(
            &tools,
            authz.clone(),
            person,
            "core_remember",
            serde_json::json!({"space": edited.to_string(), "title": "edited note", "body": "kept where the caller edits", "tags": []}),
        )
        .await?;
        let memory = kept["handle"].as_str().expect("handle").to_owned();
        let by_handle = serde_json::json!({"memory": memory});

        let forgotten =
            call_test_model_tool(&tools, authz.clone(), viewed, "core_forget", by_handle.clone())
                .await?;
        assert_eq!(forgotten, serde_json::json!({"forgotten": [memory]}));
        let restored =
            call_test_model_tool(&tools, authz, viewed, "core_restore", by_handle.clone()).await?;
        assert_eq!(restored, serde_json::json!({"restored": [memory]}));

        let palette = verified(
            AuthzContext::for_subject_with_role(person.as_user(), roles, AuthPath::HostBearer)
                .with_tool_scope(palette_of(&["core_remember"])),
        );
        let denied = call_test_model_tool(&tools, palette, viewed, "core_forget", by_handle)
            .await
            .expect_err("a tool outside the palette");
        assert_eq!(
            denied.kind(),
            proxiima::CoreMcpErrorKind::NotAuthorized,
            "{denied:?}"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("viewer session forget test failed");
}

/// A host write veto on the memory's home refuses a forget or restore that
/// names no space exactly as an absent memory is refused. A call that names
/// the space keeps the veto's own refusal.
#[tokio::test]
async fn a_write_veto_on_the_home_reads_as_an_absent_memory() {
    let db = clone_split_core_db("proxiima_forget_by_handle_veto")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let person = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<WriteVetoApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(person)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let pg = storage(&db).await?;
        seed_group_membership(&pg, &group, Relation::Editor, &person).await;
        let authz = space_authz(person, vec![person, group], Role::editor());
        let kept = call_test_model_tool(
            &tools,
            authz.clone(),
            person,
            "core_remember",
            serde_json::json!({"space": group.to_string(), "title": "vetoed note", "body": "kept in a vetoed group", "tags": []}),
        )
        .await?;
        let memory = kept["handle"].as_str().expect("handle").to_owned();
        let absent = absent_local_id(&memory);
        WRITE_VETOED.lock().expect("veto set").push(group);
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), person, tool, args)
        };

        for tool in ["core_forget", "core_restore"] {
            let vetoed = call(tool, serde_json::json!({"memory": memory}))
                .await
                .expect_err("a vetoed home");
            let missing = call(tool, serde_json::json!({"memory": absent}))
                .await
                .expect_err("absent memory");
            assert_eq!(
                vetoed.kind(),
                proxiima::CoreMcpErrorKind::NotFound,
                "{tool}: {vetoed:?}"
            );
            assert_eq!(observed(&vetoed, &memory), observed(&missing, &absent), "{tool}");
            let named = call(
                tool,
                serde_json::json!({"memory": memory, "space": group.to_string()}),
            )
            .await
            .expect_err("a vetoed named space");
            assert_ne!(
                named.kind(),
                proxiima::CoreMcpErrorKind::NotFound,
                "{tool}: {named:?}"
            );
        }

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("write veto test failed");
}

/// A memory above the caller's write ceiling in its home is outside its
/// write reach: an omitted-space restore of a group Perspective by a caller
/// that reads Perspectives and writes Facts there answers as an absent
/// memory, before the restore routes anything, here a refused route.
#[tokio::test]
async fn a_memory_above_the_write_ceiling_reads_as_absent_before_routing() {
    let db = clone_split_core_db("proxiima_forget_by_handle_ceiling")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let author = OwnerId::from(UserId::new(Uuid::now_v7()));
        let person = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let router = Arc::new(proxiima_core::test_fixtures::TestEmbeddingRouter::default());
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(author)
                    .embedding_router(router.clone())
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let pg = storage(&db).await?;
        seed_group_membership(&pg, &group, Relation::Admin, &author).await;
        seed_group_membership(&pg, &group, Relation::Editor, &person).await;
        let admin = space_authz(author, vec![author, group], Role::admin());
        let space = group.to_string();
        let write = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, admin.clone(), author, tool, args)
        };
        let fact = write(
            "core_remember",
            serde_json::json!({"space": space, "title": "subject", "body": "a group fact", "tags": []}),
        )
        .await?;
        let stance = write(
            "core_interpret",
            serde_json::json!({
                "space": space, "claim": "about it", "confidence": 70,
                "subjects": [fact["handle"]], "model_id": "test-model",
            }),
        )
        .await?;
        let stance = stance["handle"].as_str().expect("handle").to_owned();
        write(
            "core_forget",
            serde_json::json!({"memory": stance, "space": space}),
        )
        .await?;
        router.refuse(group, "no route for this group");

        let reads_perspectives = Role::new(
            proxiima_core::AccessCeiling::Perspective,
            proxiima_core::AccessCeiling::Fact,
        )?;
        let authz = verified(AuthzContext::for_subject_with_role(
            person.as_user(),
            [(group, reads_perspectives)],
            AuthPath::HostBearer,
        ));
        let absent = absent_local_id(&stance);
        let restore = |id: &str| {
            call_test_model_tool(
                &tools,
                authz.clone(),
                person,
                "core_restore",
                serde_json::json!({"memory": id}),
            )
        };
        let above = restore(&stance).await.expect_err("above the write ceiling");
        let missing = restore(&absent).await.expect_err("absent memory");
        assert_eq!(
            above.kind(),
            proxiima::CoreMcpErrorKind::NotFound,
            "{above:?}"
        );
        assert_eq!(observed(&above, &stance), observed(&missing, &absent));

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("write ceiling test failed");
}

/// One call forgets and restores a list, each entry in its own space. What is refused is
/// left as it was, with the reason a call of its own gives, and keeps none of the others
/// back.
#[tokio::test]
async fn one_call_forgets_a_list_and_names_what_it_left() -> Result<(), Box<dyn std::error::Error>>
{
    let env = Env::new("proxiima_forget_a_list").await?;
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let authz = env.stored_in(env.owner, group, Role::editor()).await?;
        let call = |tool: &'static str, args: serde_json::Value| {
            let (env, authz) = (&env, &authz);
            async move { env.call_as_member(env.owner, authz, tool, args).await }
        };
        let read = |id: &str| {
            let (env, authz, uri) = (&env, &authz, format!("proxiima://memory/{id}"));
            async move { env.read_as_member(env.owner, authz, &uri).await }
        };
        // What a list says of one that a call of its own is refused.
        let alone = async |tool: &'static str, id: &str| {
            let refused = call(tool, json!({"memory": id})).await;
            let Err(CoreMcpError::Tool { message, .. }) = refused else {
                panic!("{tool} of {id} alone: {refused:?}");
            };
            json!({"memory": id, "why": message})
        };
        let note = async |title: &str, space: &str| {
            let body = json!({"title": title, "body": title, "space": space});
            handle_of(&call("core_remember", body).await?)
        };
        let first = note("one", "current").await?;
        let second = note("two", &group.to_string()).await?;
        let third = note("three", "current").await?;
        let goal = json!({"action": "set", "schema_id": "core/simple-text-v1", "title": "open",
            "text": "still to do"});
        let open = handle_of(&call("core_goal", goal).await?)?;
        let absent = absent_local_id(&first);
        call("core_forget", json!({"memory": third})).await?;

        // A list with one that is no UUID, too many or none changes nothing.
        let too_many: Vec<_> = (0..=100).map(|_| first.clone()).collect();
        for list in [json!([first, "three"]), json!(too_many), json!([])] {
            let refused = call("core_forget", json!({"memory": list})).await;
            assert_eq!(
                refused.expect_err("a list it cannot take").kind(),
                proxiima::CoreMcpErrorKind::InvalidInput
            );
        }
        read(&first).await?;

        let ask = json!({"memory": [first, open, absent, second, third, first]});
        let answer = call("core_forget", ask).await?;
        assert_eq!(answer["forgotten"], json!([first, second]));
        let refused = answer["refused"].as_array().ok_or("refused")?;
        assert_eq!(refused.len(), 3, "{answer}");
        for (left, id) in refused.iter().zip([&open, &absent, &third]) {
            assert_eq!(*left, alone("core_forget", id).await);
        }
        let why = |at: usize| refused[at]["why"].as_str().unwrap_or_default();
        assert!(why(0).contains("abandon it"), "{answer}");
        assert_eq!(why(1), why(2), "forgotten and absent look the same");
        for gone in [&first, &second] {
            assert!(read(gone).await.is_err());
        }
        env.read(&format!("proxiima://goal/{open}")).await?;

        call("core_restore", json!({"memory": second})).await?;
        let ask = json!({"memory": [first, second, absent, third]});
        let answer = call("core_restore", ask).await?;
        assert_eq!(answer["restored"], json!([first, third]));
        assert_eq!(answer["already_live"], json!([second]));
        let missing = alone("core_restore", &absent).await;
        assert_eq!(answer["refused"], json!([missing]));
        for back in [&first, &second, &third] {
            read(back).await?;
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result
}
