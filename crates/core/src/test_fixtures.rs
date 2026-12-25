#![allow(dead_code)]

use async_trait::async_trait;
use proxiima_core::embedding::{EmbeddingClient, EmbeddingDim, LlmError};
use std::sync::Arc;

use proxiima_core::{
    AccessCeiling, AuthPath, AuthzContext, Engine, GroupId, OwnerId, OwnerScope, Role,
    SpiiceRegistryFrozen, SpiiceServices, StoragePorts, ToolCaller, ToolCtx, UserId,
};

/// Fixture embeddings sit on the default 1024-wide lane.
const EMBEDDING_DIM: usize = EmbeddingDim::D1024.width();

/// Synthetic verified administrator scope for named graph-test owners.
/// Authorization/RLS tests supply their own restricted roles instead.
///
/// # Panics
/// Panics if the synthetic verifier fails to seal its owner roles.
#[must_use]
pub fn owner_scope_for_tests(owners: &[OwnerId]) -> OwnerScope {
    authenticated_context(AuthzContext::for_subject_with_role(
        UserId::new(uuid::Uuid::now_v7()),
        owners.iter().copied().map(|owner| (owner, Role::admin())),
        AuthPath::HostBearer,
    ))
    .owner_scope()
    .expect("fixture verifier seals the supplied roles")
    .clone()
}

/// A caller that holds no access to any owner: a member whose role in its
/// one group reads, writes and works nothing, narrowed to that group. Every
/// gate refuses it before schema validation or storage.
///
/// # Panics
/// Panics if a role that holds nothing no longer narrows to its group.
#[must_use]
pub fn no_access_context() -> AuthzContext {
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let nothing = Role::new(AccessCeiling::None, AccessCeiling::None)
        .expect("a write limit of none is not above a read limit of none");
    AuthzContext::for_subject_with_role(
        UserId::new(uuid::Uuid::now_v7()),
        [(group, nothing)],
        AuthPath::HostBearer,
    )
    .narrowed_to_owner(group)
    .expect("a member narrows to its group")
}

/// Model a successful verifier for a synthetic fixture principal.
///
/// # Panics
/// The supplied fixture must already contain server-resolved owner roles.
#[must_use]
pub fn authenticated_context(context: AuthzContext) -> AuthzContext {
    struct FixtureVerifier(proxiima_core::AuthzContext);
    #[async_trait]
    impl proxiima_core::Authenticator for FixtureVerifier {
        async fn authenticate(
            &self,
            _: &proxiima_core::Credentials,
        ) -> Result<proxiima_core::AuthzContext, proxiima_core::AuthError> {
            Ok(self.0.clone())
        }
    }
    // This verifier does no I/O: exercise the public authentication seam
    // without creating or blocking a Tokio runtime in synchronous fixtures.
    let verifier = FixtureVerifier(context);
    let credentials = proxiima_core::Credentials::Bearer("synthetic-fixture".into());
    let mut future = std::pin::pin!(proxiima_core::authenticate(&verifier, &credentials));
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    match std::future::Future::poll(future.as_mut(), &mut task) {
        std::task::Poll::Ready(result) => result.expect("fixture owner roles"),
        std::task::Poll::Pending => panic!("fixture verifier must complete synchronously"),
    }
}

#[derive(Debug, Clone)]
pub struct ConstantEmbedding {
    model_id: String,
    vector: Vec<f32>,
}

impl ConstantEmbedding {
    #[must_use]
    pub fn zero(model_id: impl Into<String>) -> Self {
        Self::filled(model_id, 0.0)
    }

    #[must_use]
    pub fn filled(model_id: impl Into<String>, value: f32) -> Self {
        Self {
            model_id: model_id.into(),
            vector: vec![value; EMBEDDING_DIM],
        }
    }

    #[must_use]
    pub fn prefixed(model_id: impl Into<String>, prefix: &[f32]) -> Self {
        let mut vector = vec![0.0; EMBEDDING_DIM];
        let prefix_len = prefix.len().min(EMBEDDING_DIM);
        vector[..prefix_len].copy_from_slice(&prefix[..prefix_len]);
        Self {
            model_id: model_id.into(),
            vector,
        }
    }
}

#[async_trait]
impl EmbeddingClient for ConstantEmbedding {
    async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
        Ok(self.vector.clone())
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dim(&self) -> usize {
        self.vector.len()
    }
}

/// A host router a test rewires while the engine runs: a default route for
/// every owner, overridden per Owner by a route or a refusal.
#[derive(Debug, Default)]
pub struct TestEmbeddingRouter {
    default: std::sync::RwLock<Option<proxiima_core::embedding::BoundEmbeddingClient>>,
    owners: std::sync::RwLock<
        std::collections::HashMap<
            OwnerId,
            Result<proxiima_core::embedding::EmbeddingRoute, String>,
        >,
    >,
    refusals: std::sync::atomic::AtomicUsize,
}

impl TestEmbeddingRouter {
    /// Route every Owner without an override to `client`.
    ///
    /// # Panics
    /// On a poisoned lock.
    pub fn set_default(&self, client: proxiima_core::embedding::BoundEmbeddingClient) {
        *self.default.write().expect("router lock") = Some(client);
    }

    /// Route `owner` to `client`, or to no client.
    ///
    /// # Panics
    /// On a poisoned lock.
    pub fn set_owner(
        &self,
        owner: OwnerId,
        client: Option<proxiima_core::embedding::BoundEmbeddingClient>,
    ) {
        self.set_route(
            owner,
            client.map_or_else(
                proxiima_core::embedding::EmbeddingRoute::none,
                proxiima_core::embedding::EmbeddingRoute::current,
            ),
        );
    }

    /// Route `owner` through `route` — a moving route, say.
    ///
    /// # Panics
    /// On a poisoned lock.
    pub fn set_route(&self, owner: OwnerId, route: proxiima_core::embedding::EmbeddingRoute) {
        self.owners
            .write()
            .expect("router lock")
            .insert(owner, Ok(route));
    }

    /// Refuse to route `owner`.
    ///
    /// # Panics
    /// On a poisoned lock.
    pub fn refuse(&self, owner: OwnerId, message: &str) {
        self.owners
            .write()
            .expect("router lock")
            .insert(owner, Err(message.to_string()));
    }

    /// How many lookups it refused.
    #[must_use]
    pub fn refusals(&self) -> usize {
        self.refusals.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[async_trait]
impl proxiima_core::embedding::EmbeddingRouter for TestEmbeddingRouter {
    async fn route(
        &self,
        owner: &OwnerId,
    ) -> Result<
        proxiima_core::embedding::EmbeddingRoute,
        proxiima_core::embedding::EmbeddingRouteError,
    > {
        match self.owners.read().expect("router lock").get(owner) {
            Some(Ok(route)) => Ok(route.clone()),
            Some(Err(message)) => {
                self.refusals
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Err(proxiima_core::embedding::EmbeddingRouteError::new(
                    message.clone(),
                ))
            }
            None => Ok(self
                .default
                .read()
                .expect("router lock")
                .clone()
                .map_or_else(
                    proxiima_core::embedding::EmbeddingRoute::none,
                    proxiima_core::embedding::EmbeddingRoute::current,
                )),
        }
    }
}

/// A tool context for `owner` under `authz`, with an empty service set,
/// called by a `test` client. See [`tool_ctx_with`].
#[must_use]
pub fn tool_ctx(
    owner: OwnerId,
    authz: AuthzContext,
    registry: Arc<SpiiceRegistryFrozen>,
) -> ToolCtx {
    tool_ctx_with(
        owner,
        authz,
        registry,
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    )
}

/// [`tool_ctx_on`] the [`rejecting_engine`] over `registry`.
#[must_use]
pub fn tool_ctx_with(
    owner: OwnerId,
    authz: AuthzContext,
    registry: Arc<SpiiceRegistryFrozen>,
    services: SpiiceServices,
    caller: ToolCaller,
) -> ToolCtx {
    tool_ctx_on(owner, authz, rejecting_engine(registry), services, caller)
}

/// An engine over `registry` whose storage refuses every call
/// ([`StoragePorts::rejecting_for_tests`]), for a test that never reaches
/// storage.
#[must_use]
///
/// # Panics
///
/// Panics if the fixed fixture publication configuration is invalid.
pub fn rejecting_engine(registry: impl AsRef<SpiiceRegistryFrozen>) -> Arc<Engine> {
    Arc::new(Engine::new_or_panic_for_tests(
        registry.as_ref().clone(),
        StoragePorts::rejecting_for_tests(),
    ))
}

/// The one test constructor of [`ToolCtx`], built as `ToolHost::ctx_for`
/// builds one: through [`ToolCtx::new`], serving `engine`'s registry.
#[must_use]
pub fn tool_ctx_on(
    owner: OwnerId,
    authz: AuthzContext,
    engine: Arc<Engine>,
    services: SpiiceServices,
    caller: ToolCaller,
) -> ToolCtx {
    ToolCtx::new(owner, authz, services, caller, engine)
}

#[must_use]
pub fn owner_fixture() -> OwnerId {
    OwnerId::from(UserId::new(uuid::Uuid::nil()))
}

/// A Fact payload that declares itself listenable (issue #305).
///
/// Deliberately sidecar-free: the capture reads the payload's serde JSON
/// through the authorized draft, so a probe that needed a physical sidecar
/// table would be testing the sidecar registry instead of the capture.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListenableProbeV1 {
    pub probe_id: uuid::Uuid,
    pub note: String,
}

impl proxiima_core::FactPayload for ListenableProbeV1 {
    const SCHEMA_ID: &'static str = "probe/listenable-v1";
    const SCHEMA_VERSION: u32 = 1;
    const LISTENABLE: bool = true;

    fn receipt_key(&self) -> Vec<u8> {
        self.probe_id.as_bytes().to_vec()
    }

    fn render(&self) -> String {
        self.note.clone()
    }

    fn json_schema() -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "required": ["probe_id", "note"],
            "properties": {
                "probe_id": { "type": "string", "format": "uuid" },
                "note": { "type": "string" }
            }
        }))
    }
}

impl proxiima_core::PayloadProjection for ListenableProbeV1 {
    const KEY_FIELDS: &'static [proxiima_core::KeyField<Self>] = &[];
    fn display(&self) -> proxiima_core::PayloadDisplay {
        proxiima_core::PayloadDisplay {
            body: Some(self.note.clone()),
            ..Default::default()
        }
    }
    fn durable(&self) -> Result<proxiima_core::DurablePayload, String> {
        let mut builder = proxiima_core::DurablePayloadBuilder::new();
        builder
            .field("probe_id", &self.probe_id)?
            .field("note", &self.note)?;
        Ok(builder.finish())
    }
}

/// The non-listenable twin of [`ListenableProbeV1`]: identical in every
/// respect a write path can see, so a difference in outcome is the
/// declaration and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnlistenableProbeV1 {
    pub probe_id: uuid::Uuid,
    pub note: String,
}

impl proxiima_core::FactPayload for UnlistenableProbeV1 {
    const SCHEMA_ID: &'static str = "probe/unlistenable-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn receipt_key(&self) -> Vec<u8> {
        self.probe_id.as_bytes().to_vec()
    }

    fn render(&self) -> String {
        self.note.clone()
    }

    fn json_schema() -> Option<serde_json::Value> {
        Some(serde_json::json!({ "type": "object" }))
    }
}

impl proxiima_core::PayloadProjection for UnlistenableProbeV1 {
    const KEY_FIELDS: &'static [proxiima_core::KeyField<Self>] = &[];
    fn display(&self) -> proxiima_core::PayloadDisplay {
        proxiima_core::PayloadDisplay {
            body: Some(self.note.clone()),
            ..Default::default()
        }
    }
    fn durable(&self) -> Result<proxiima_core::DurablePayload, String> {
        let mut builder = proxiima_core::DurablePayloadBuilder::new();
        builder
            .field("probe_id", &self.probe_id)?
            .field("note", &self.note)?;
        Ok(builder.finish())
    }
}

/// A listenable schema that forgot its JSON Schema — the shape freeze must
/// refuse with `ListenableWithoutSchema`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SchemalessListenableProbeV1 {
    pub probe_id: uuid::Uuid,
}

impl proxiima_core::FactPayload for SchemalessListenableProbeV1 {
    const SCHEMA_ID: &'static str = "probe/schemaless-v1";
    const SCHEMA_VERSION: u32 = 1;
    const LISTENABLE: bool = true;

    fn receipt_key(&self) -> Vec<u8> {
        self.probe_id.as_bytes().to_vec()
    }

    fn render(&self) -> String {
        self.probe_id.to_string()
    }
}

impl proxiima_core::PayloadProjection for SchemalessListenableProbeV1 {
    const KEY_FIELDS: &'static [proxiima_core::KeyField<Self>] = &[];
    fn display(&self) -> proxiima_core::PayloadDisplay {
        proxiima_core::PayloadDisplay::default()
    }
    fn durable(&self) -> Result<proxiima_core::DurablePayload, String> {
        let mut builder = proxiima_core::DurablePayloadBuilder::new();
        builder.field("probe_id", &self.probe_id)?;
        Ok(builder.finish())
    }
}

/// The fixture spiice the publication probes belong to.
///
/// A spiice of their own rather than three more `core/` schemas: freeze
/// cross-checks registrations against contracts, and a probe wearing the
/// kernel's prefix would have to be declared in spiice #0's contract —
/// which would ship a test fixture in the shipped catalog.
pub const PROBE_SPIICE_ID: &str = "probe";

const fn probe_schema(
    name: &'static str,
    listenable_note: &'static str,
) -> proxiima_core::spiice::contract::SchemaContract {
    use proxiima_core::spiice::contract::{
        EmbeddingRecipe, Provenance, SchemaContract, SchemaRef, SearchProjectionDecl, TransferRule,
    };
    SchemaContract {
        id: SchemaRef::new(PROBE_SPIICE_ID, name, 1),
        kind: proxiima_core::verbs::schema::PayloadKind::Fact,
        sidecar_table: None,
        search: SearchProjectionDecl::None {
            why: "a publication probe is not a retrievable surface",
            tag_column: None,
        },
        embedding: EmbeddingRecipe::Never {
            why: "a publication probe is not retrievable content",
        },
        transfer: TransferRule::RetainAtSource {
            why: listenable_note,
        },
        provenance: Provenance::None,
        surfaces: &[],
        natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
    }
}

const PROBE_SCHEMAS: &[proxiima_core::spiice::contract::SchemaContract] = &[
    probe_schema("listenable", "a probe owns no rows to move"),
    probe_schema("unlistenable", "a probe owns no rows to move"),
];

const SCHEMALESS_PROBE_SCHEMAS: &[proxiima_core::spiice::contract::SchemaContract] =
    &[probe_schema("schemaless", "a probe owns no rows to move")];

/// The probe spiice's contract. Ordinal 90 keeps it clear of spiice #0 and
/// of any shipped spiice.
pub static PROBE_SPIICE: proxiima_core::spiice::contract::SpiiceContract =
    proxiima_core::spiice::contract::SpiiceContract {
        retired_facts: &[],
        spiice_id: PROBE_SPIICE_ID,
        ordinal: 90,
        schemas: PROBE_SCHEMAS,
        state_surfaces: &[],
        scopes: &[],
        kernel_surfaces: &[],
        tools: &[],
        resources: &[],
        bespoke_erase_legs: &[],
        bespoke_transfer_legs: &[],
        evolutions: &[],
        projection: proxiima_core::spiice::contract::ProjectionDecl::None {
            why: "the probe spiice declares no search surface",
        },
    };

/// The contract for the malformed probe: listenable, but with no
/// `json_schema()`. Registering it must fail freeze.
pub static SCHEMALESS_PROBE_SPIICE: proxiima_core::spiice::contract::SpiiceContract =
    proxiima_core::spiice::contract::SpiiceContract {
        retired_facts: &[],
        spiice_id: PROBE_SPIICE_ID,
        ordinal: 91,
        schemas: SCHEMALESS_PROBE_SCHEMAS,
        state_surfaces: &[],
        scopes: &[],
        kernel_surfaces: &[],
        tools: &[],
        resources: &[],
        bespoke_erase_legs: &[],
        bespoke_transfer_legs: &[],
        evolutions: &[],
        projection: proxiima_core::spiice::contract::ProjectionDecl::None {
            why: "the probe spiice declares no search surface",
        },
    };

/// A registry carrying spiice #0 plus the listenable/non-listenable probe
/// pair, frozen.
///
/// # Panics
///
/// Panics if the fixture registry does not freeze, which would mean the
/// fixture itself is malformed.
#[must_use]
pub fn probe_registry() -> proxiima_core::SpiiceRegistryFrozen {
    let mut registry = proxiima_core::SpiiceRegistry::new();
    register_probe_schemas(&mut registry).expect("probe registrations");
    registry.freeze_or_panic_for_tests()
}

pub(crate) fn register_probe_schemas(
    registry: &mut proxiima_core::SpiiceRegistry,
) -> Result<(), proxiima_core::SpiiceRegistryError> {
    registry.try_add_contract(&PROBE_SPIICE)?;
    registry.try_add_fact_schema::<ListenableProbeV1>()?;
    registry.try_add_fact_schema::<UnlistenableProbeV1>()
}

/// Check every row of `settings` that declares a default against the reader
/// `resolve` stands for.
///
/// Supply the smallest `base` under which every declared default reaches its reader.
///
/// # Panics
/// Panics, naming the row, when either comparison fails or a numeric or
/// boolean default does not parse as its kind.
pub fn assert_declared_defaults<R: PartialEq + std::fmt::Debug>(
    settings: &[proxiima_core::Setting],
    base: &[(&str, &str)],
    resolve: impl Fn(&dyn Fn(&str) -> Option<String>) -> R,
) {
    for setting in settings {
        let Some(default) = setting.default() else {
            continue;
        };
        let with = |value: Option<&str>| {
            let mut pairs: Vec<(&str, &str)> = base
                .iter()
                .copied()
                .filter(|(name, _)| *name != setting.name())
                .collect();
            pairs.extend(value.map(|value| (setting.name(), value)));
            resolve(&proxiima_core::env_from_pairs(&pairs))
        };
        // `Proxiima.Configuration.matchesOmission`
        let unset = with(None);
        assert_eq!(
            with(Some(default)),
            unset,
            "{setting}={default} must behave exactly like leaving {setting} unset"
        );
        let other = other_value(setting, default);
        assert_ne!(
            with(Some(&other)),
            unset,
            "{setting}={other} resolves as if unset: the reader does not read {setting} \
             under this environment, so its default is not checked"
        );
    }
}

/// A value of `setting`'s kind other than `default`: the other boolean
/// word, the next number, or for a kind with no arithmetic a different text.
fn other_value(setting: &proxiima_core::Setting, default: &str) -> String {
    use proxiima_core::SettingKind;
    match setting.kind() {
        SettingKind::Boolean => {
            let value = proxiima_core::parse_bool_word(default)
                .unwrap_or_else(|| panic!("{setting} default {default:?} is not a boolean"));
            (!value).to_string()
        }
        SettingKind::Integer | SettingKind::Seconds | SettingKind::Milliseconds => {
            let value: u64 = default
                .parse()
                .unwrap_or_else(|_| panic!("{setting} default {default:?} is not a number"));
            (value + 1).to_string()
        }
        SettingKind::Text
        | SettingKind::Secret
        | SettingKind::Url
        | SettingKind::List
        | SettingKind::Json
        | SettingKind::Path
        | SettingKind::SocketAddress
        | SettingKind::Choice => format!("{default}-other"),
    }
}

/// Run `body` as on a host without root certificates. The environment chooses
/// the roots, and only a fresh process may change it, so the test named `test`
/// runs itself again as a child whose certificate paths name nothing. `module`
/// is the caller's `module_path!()`. Linux only: elsewhere the platform chooses
/// the roots.
///
/// # Panics
///
/// Panics if the child does not run exactly that test, or if it fails.
#[cfg(target_os = "linux")]
pub fn without_root_certificates(module: &str, test: &str, body: impl FnOnce()) {
    const NO_ROOTS: &str = "/nonexistent/no-root-certificates";
    if std::env::var_os("SSL_CERT_FILE").is_some_and(|file| file == NO_ROOTS) {
        return body();
    }
    let (_, module) = module.split_once("::").expect("a crate path");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env("SSL_CERT_FILE", NO_ROOTS)
        .env("SSL_CERT_DIR", NO_ROOTS)
        .output()
        .expect("child test");
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && out.contains("1 passed"),
        "{out}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
