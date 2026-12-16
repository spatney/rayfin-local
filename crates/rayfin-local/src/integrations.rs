//! How `serve` configures each feature service from the project.
//!
//! Each feature returns its router (state applied) for `rl_server::build_router`, or `None` when
//! it is off. Live reload ([`crate::reload`]) builds them again when their settings change.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use axum::Router;
use ring::rand::{SecureRandom as _, SystemRandom};
use rl_auth::{AuthService, AuthSettings};
use rl_connectors::{
    ConnectorDef, ConnectorsConfig, DEFAULT_POWERBI_BASE_URL, SqlConnectorModel,
    SqlConnectorsConfig,
};
use rl_db::Db;
use rl_frontend::{DevServer, DevServerConfig, RayfinEnv, StaticBuildConfig};
use rl_functions::{FunctionsConfig, FunctionsService, FunctionsState, TypegenOutcome};
use rl_graphql::{DataApi, DataApiSettings};
use rl_model::{AppModel, CallerResolver};
use rl_node::NodeRuntime;
use rl_project::config::{ConnectorAuthType, ConnectorEntry};
use rl_project::{FrontendFramework, LocalState, Project, TokenSourceKind, write_atomic};
use rl_server::StaticSite;
use rl_storage::StorageConfig;
use rl_tokens::{
    Audience, RayfinCliConfig, TokenBroker, TokenBrokerConfig, TokenMode, TokenSource,
};
use serde_json::json;
use tokio::sync::oneshot;

use crate::analysis::SourcesStamp;
use crate::commands::serve::ServeOptions;
use crate::events::{
    self, EntityChanges, ErrorCode, Event, Functions, FunctionsStatus, Schema, Vite, ViteState,
    WarningCode,
};
use crate::reload::ReloadHandle;
use crate::shutdown::StopHooks;
use crate::tokens;
use crate::ui;

/// The file in `.rayfin-local/keys` with the key that signs storage URLs (hex), kept so that
/// signed URLs stay valid across restarts.
const STORAGE_KEY_FILE: &str = "storage-signing.key";

/// What the feature services are built from.
pub struct ServeContext<'a> {
    pub project: &'a Project,
    pub state: &'a LocalState,
    pub node: &'a NodeRuntime,
    pub model: &'a Arc<AppModel>,
    /// What `model` was analyzed from, for live reload to catch changes made since.
    pub model_stamp: &'a SourcesStamp,
    pub db: &'a Db,
    pub auth: &'a Arc<AuthService>,
    pub broker: &'a Arc<TokenBroker>,
    /// The GraphQL data API (`None` when `services.data` is off); live reload swaps its model.
    pub data_api: Option<Arc<DataApi>>,
    pub options: &'a ServeOptions,
    /// The interface the backend listens on.
    pub host: &'a str,
    /// Where the backend is reached, such as `http://localhost:7171`.
    pub api_origin: &'a str,
    /// The dev server's port (`None` with `--no-frontend` or `--static`).
    pub frontend_port: Option<u16>,
    /// The run's secret for automatic sign-in, which the dev server sends the backend.
    pub sign_in_secret: &'a str,
    /// `RAYFIN_LOCAL_CONTROL_TOKEN`, which turns on the host's control API (`None` when unset).
    pub control_token: Option<&'a str>,
    /// Applies `rayfin.yml`, the entities, the connectors and the secret values now, on demand
    /// (see [`ReloadHandle::reload`]): what the control API's `POST /reload` calls.
    pub reload: ReloadHandle,
}

impl ServeContext<'_> {
    /// Who a request's bearer token belongs to.
    pub fn callers(&self) -> Arc<dyn CallerResolver> {
        self.base().callers()
    }

    /// The developer's Azure tokens.
    pub fn tokens(&self) -> Arc<dyn TokenSource> {
        self.base().tokens()
    }

    /// What the services that don't need the app model start from.
    pub fn base(&self) -> BaseContext<'_> {
        BaseContext {
            project: self.project,
            state: self.state,
            node: self.node,
            auth: self.auth,
            broker: self.broker,
            options: self.options,
            host: self.host,
            api_origin: self.api_origin,
            frontend_port: self.frontend_port,
            sign_in_secret: self.sign_in_secret,
        }
    }
}

/// What the functions and the app's frontend are started from: [`ServeContext`] without the app
/// model and what depends on it, so that they start while the entities are analyzed.
pub struct BaseContext<'a> {
    pub project: &'a Project,
    pub state: &'a LocalState,
    pub node: &'a NodeRuntime,
    pub auth: &'a Arc<AuthService>,
    pub broker: &'a Arc<TokenBroker>,
    pub options: &'a ServeOptions,
    /// The interface the backend listens on.
    pub host: &'a str,
    /// Where the backend is reached, such as `http://localhost:7171`.
    pub api_origin: &'a str,
    /// The dev server's port (`None` with `--no-frontend` or `--static`).
    pub frontend_port: Option<u16>,
    /// The run's secret for automatic sign-in, which the dev server sends the backend.
    pub sign_in_secret: &'a str,
}

impl BaseContext<'_> {
    /// Who a request's bearer token belongs to.
    pub fn callers(&self) -> Arc<dyn CallerResolver> {
        self.auth.clone()
    }

    /// The developer's Azure tokens.
    pub fn tokens(&self) -> Arc<dyn TokenSource> {
        tokens::reporting(Arc::clone(self.broker))
    }
}

/// Brings the entity tables up to date with the model. Changes that would lose data fail unless
/// `force` (`--force-schema`).
pub async fn apply_schema(db: &Db, model: &AppModel, force: bool) -> anyhow::Result<()> {
    let report = match rl_db::apply(db, model, force).await {
        Ok(report) => report,
        Err(err) => {
            events::emit(Event::Schema(Schema::rejected(&err, false)));
            return Err(anyhow::Error::new(err)
                .context("Could not update the database to the app's entities"));
        }
    };
    for warning in &report.warnings {
        ui::warn(warning);
    }
    for loss in &report.forced {
        ui::warn(format_args!("--force-schema: {loss}"));
    }
    if !report.steps.is_empty() {
        for step in &report.steps {
            tracing::debug!("schema: {step}");
        }
        let count = report.steps.len();
        ui::step(format_args!(
            "Updated the database schema ({count} {})",
            if count == 1 { "change" } else { "changes" }
        ));
    }
    let changes = EntityChanges::of_steps(&report.steps, model).items(report.steps.len());
    events::emit(Event::Schema(Schema::applied(changes, &report, false)));
    Ok(())
}

/// The token broker: `--token-source`/`--tenant`, else `[tokens]` in `rayfin-local.toml`.
/// Without `node`, only the Azure CLI (and env overrides) are used.
pub fn token_broker(
    project: &Project,
    state: &LocalState,
    node: Option<&NodeRuntime>,
    mode: Option<TokenMode>,
    tenant: Option<String>,
) -> anyhow::Result<TokenBroker> {
    let tokens = &project.local_config().tokens;
    let mode = mode.or(tokens.source.map(token_mode)).unwrap_or_default();
    let tenant = tenant
        .or_else(|| tokens.tenant.clone())
        .map(|tenant| tenant.trim().to_owned())
        .filter(|tenant| !tenant.is_empty());
    Ok(TokenBroker::new(TokenBrokerConfig {
        mode,
        tenant,
        scope_overrides: scope_overrides(&tokens.scopes)?,
        rayfin: node.map(|node| RayfinCliConfig {
            node: node.clone(),
            project_root: project.root().to_path_buf(),
            cache_dir: state.cache_dir(),
        }),
        ..Default::default()
    }))
}

fn token_mode(kind: TokenSourceKind) -> TokenMode {
    match kind {
        TokenSourceKind::Auto => TokenMode::Auto,
        TokenSourceKind::Az => TokenMode::Az,
        TokenSourceKind::Rayfin => TokenMode::Rayfin,
    }
}

/// `[tokens.scopes]`: audience name → scope.
fn scope_overrides(scopes: &BTreeMap<String, String>) -> anyhow::Result<HashMap<Audience, String>> {
    scopes
        .iter()
        .map(|(name, scope)| {
            let audience = Audience::from_udf_name(name).ok_or_else(|| {
                anyhow!(
                    "Unknown audience `{name}` in [tokens.scopes] of rayfin-local.toml. Use one \
                     of: {}.",
                    Audience::ALL.map(Audience::udf_name).join(", ")
                )
            })?;
            Ok((audience, scope.trim().to_owned()))
        })
        .collect()
}

/// `services.auth` of `rayfin.yml`. Signing in with the developer's Entra identity is on only
/// when the backend listens on loopback.
pub fn auth_settings(project: &Project, app_id: &str, loopback: bool) -> AuthSettings {
    let auth = &project.config().services.auth;
    let mut settings = AuthSettings::new(app_id);
    settings.enabled = auth.enabled;
    settings.access_token_minutes = auth.access_token_lifetime_minutes();
    settings.refresh_token_days = auth.refresh_token_lifetime_days();
    settings.session_absolute_lifetime_minutes = auth.refresh_token_absolute_lifetime_minutes();
    settings.password_enabled = auth.password_enabled();
    settings.fabric_enabled = auth.fabric_enabled();
    settings.external_entra_exchange = auth.external_entra_exchange_enabled();
    settings.email_enabled = auth
        .email
        .as_ref()
        .and_then(|email| email.enabled)
        .unwrap_or(false);
    settings.magic_link_enabled = auth.magic_link_enabled();
    settings.allowed_redirect_uris = auth.allowed_redirect_uris.clone();
    settings.custom_claims = auth
        .custom_claims
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    settings.scopes = auth.scopes.clone();
    settings.app_name = Some(project.display_name().to_owned());
    settings.entra_signin.enabled = loopback;
    settings.auto_create_users = project
        .local_config()
        .auth
        .auto_create_users
        .unwrap_or(true);
    settings
}

/// Whether `host` only accepts connections from this machine.
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The SQL connectors' entities, analyzed ([`crate::connectors::analyze`]); empty without SQL
/// connectors.
pub async fn connector_models(ctx: &ServeContext<'_>) -> HashMap<String, SqlConnectorModel> {
    crate::connectors::analyze(ctx.project, ctx.state, ctx.node, ctx.options.verbose).await
}

/// `POST /connector-invoke/<name>` and `POST /connectors/<name>/graphql`: the `connectors:` of
/// `rayfin.yml`, queried as the developer through Power BI, Fabric IQ or their Fabric SQL source
/// (Category A connectors, whose entities `models` has from [`connector_models`]).
pub fn connectors_router(
    ctx: &ServeContext<'_>,
    models: HashMap<String, SqlConnectorModel>,
) -> Router {
    let powerbi_base_url = ctx
        .project
        .local_config()
        .connectors
        .powerbi_base_url
        .as_deref()
        .map(|url| url.trim().trim_end_matches('/'))
        .filter(|url| !url.is_empty())
        .unwrap_or(DEFAULT_POWERBI_BASE_URL);
    let config = ConnectorsConfig {
        connectors: connector_defs(&ctx.project.config().connectors),
        powerbi_base_url: powerbi_base_url.to_owned(),
        powerbi_scope: ctx.broker.scope_for(Audience::PowerBi),
        fabric_iq_scope: ctx.broker.scope_for(Audience::Fabric),
        sql: SqlConnectorsConfig {
            models,
            fabric_scope: ctx.broker.scope_for(Audience::Fabric),
            sql_scope: ctx.broker.scope_for(Audience::Sql),
            cache_dir: Some(ctx.state.cache_dir()),
            ..SqlConnectorsConfig::default()
        },
        ..ConnectorsConfig::default()
    };
    rl_connectors::router(config, ctx.callers(), ctx.tokens())
}

/// Tells hosts about each connector whose type runs only on Fabric (`connector-unsupported`).
pub fn warn_unsupported_connectors(entries: &[ConnectorEntry]) {
    for connector in entries {
        let kind = connector.connector_type.as_str();
        if !connector_runs_locally(kind) {
            events::warning(
                WarningCode::ConnectorUnsupported,
                format!(
                    "Connector {} is a {kind} connector, which runs only on Fabric: its calls \
                     answer 501 locally.",
                    connector.name
                ),
                None,
                json!({ "name": connector.name, "type": kind }),
            );
        }
    }
}

/// The banner's connectors: each with how it runs locally (`none` without connectors).
pub fn connectors_summary(entries: &[ConnectorEntry]) -> String {
    if entries.is_empty() {
        return "none".to_owned();
    }
    entries
        .iter()
        .map(|entry| {
            let kind = &entry.connector_type;
            if connector_runs_locally(kind) {
                format!("{} ({kind}, as you)", entry.name)
            } else {
                format!("{} ({kind}: Fabric only, answers 501)", entry.name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `rayfin.yml` `connectors:` as `rl-connectors` takes them. Declaring `all` allows every
/// operation, which `rl-connectors` spells as no operations.
pub fn connector_defs(entries: &[ConnectorEntry]) -> Vec<ConnectorDef> {
    entries
        .iter()
        .map(|entry| {
            let all = entry
                .operations
                .iter()
                .any(|op| op.name.trim().eq_ignore_ascii_case("all"));
            ConnectorDef {
                name: entry.name.clone(),
                kind: entry.connector_type.clone(),
                version: entry.version.clone(),
                config: entry
                    .config
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                auth_type: entry.auth_type().map(|auth| {
                    match auth {
                        ConnectorAuthType::Delegated => "delegated",
                        ConnectorAuthType::Application => "application",
                    }
                    .to_owned()
                }),
                operations: if all {
                    Vec::new()
                } else {
                    entry.operations.iter().map(|op| op.name.clone()).collect()
                },
            }
        })
        .collect()
}

/// Whether rayfin-local runs connectors of type `kind` (`rayfin.yml` `connectors[].type`); the
/// others answer 501, and hosts are told (`connector-unsupported`, `ready`'s `connectors`).
pub fn connector_runs_locally(kind: &str) -> bool {
    rl_connectors::runs_locally(kind)
}

/// The GraphQL data API over the project database (`None` when `services.data` is off).
pub fn data_api(
    project: &Project,
    db: &Db,
    model: &Arc<AppModel>,
    callers: Arc<dyn CallerResolver>,
) -> Option<Arc<DataApi>> {
    let data = &project.config().services.data;
    if !data.enabled {
        return None;
    }
    let settings = DataApiSettings {
        allow_introspection: data.allow_introspection,
        ..DataApiSettings::default()
    };
    Some(Arc::new(DataApi::new(
        db.clone(),
        Arc::clone(model),
        callers,
        settings,
    )))
}

/// `POST /graphql`.
pub fn graphql_router(ctx: &ServeContext<'_>) -> Option<Router> {
    ctx.data_api.clone().map(DataApi::router)
}

/// `/api/storage/*`, when `services.storage` is on and `rayfin/storage` declares folders.
pub async fn storage_router(ctx: &ServeContext<'_>) -> anyhow::Result<Option<Router>> {
    if !storage_runs(ctx.project, ctx.model) {
        return Ok(None);
    }
    let mut config = StorageConfig::new(ctx.state.storage_dir(), ctx.api_origin);
    config.signing_key = signing_key(&ctx.state.keys_dir().join(STORAGE_KEY_FILE))?;
    let router = rl_storage::router(config, ctx.db.clone(), Arc::clone(ctx.model), ctx.callers())
        .await
        .context("Could not start the local storage service")?;
    Ok(Some(router))
}

/// Whether the storage service runs: `services.storage` is on and `rayfin/storage` declares
/// folders.
pub fn storage_runs(project: &Project, model: &AppModel) -> bool {
    project.config().services.storage.enabled && !storage_folders(model).is_empty()
}

/// The names of the storage folders in `model`.
pub fn storage_folders(model: &AppModel) -> Vec<&str> {
    model
        .storage
        .iter()
        .flat_map(|storage| &storage.folders)
        .map(|folder| folder.name.as_str())
        .collect()
}

/// The 32-byte key stored in `path` as hex; a new random one (saved there) when the file is
/// missing or holds no valid key.
fn signing_key(path: &Path) -> anyhow::Result<[u8; 32]> {
    let mut key = [0; 32];
    match std::fs::read_to_string(path) {
        Ok(text) if hex::decode_to_slice(text.trim(), &mut key).is_ok() => return Ok(key),
        Ok(_) => ui::warn(format_args!(
            "{} does not hold a valid key; replacing it (signed storage URLs issued before stop \
             working).",
            path.display()
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("Could not read {}", path.display()));
        }
    }
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("Could not generate a storage signing key: no system randomness"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Could not create {}", dir.display()))?;
    }
    write_atomic(path, hex::encode(key).as_bytes())
        .with_context(|| format!("Could not write {}", path.display()))?;
    Ok(key)
}

/// The functions service that runs (none with `--no-functions` or `services.functions` off),
/// shared by live reload, which replaces it, and the stop hook that stops it. Cheap to clone.
#[derive(Clone, Default)]
pub struct FunctionsSlot(Arc<Mutex<Option<Arc<FunctionsService>>>>);

impl FunctionsSlot {
    pub fn new(service: Option<Arc<FunctionsService>>) -> Self {
        Self(Arc::new(Mutex::new(service)))
    }

    pub fn get(&self) -> Option<Arc<FunctionsService>> {
        lock(&self.0).clone()
    }

    /// Puts `service` in; returns the one it replaces.
    pub fn replace(&self, service: Option<Arc<FunctionsService>>) -> Option<Arc<FunctionsService>> {
        std::mem::replace(&mut *lock(&self.0), service)
    }

    /// Stops the service that runs.
    pub async fn stop(&self) {
        if let Some(service) = self.replace(None) {
            service.stop().await;
        }
    }
}

/// Builds the functions and starts their host with `secrets` (`None` with `--no-functions` or
/// when `services.functions` is off), their `functions` events (and the warnings that go with
/// them) going to `emit`. A failed build still starts: invocations answer 503 until a fixed build
/// is seen. The caller stops the service ([`FunctionsSlot::stop`]).
pub async fn start_functions(
    ctx: &BaseContext<'_>,
    secrets: &SecretValues,
    emit: impl Fn(Event) + Send + 'static,
) -> anyhow::Result<Option<Arc<FunctionsService>>> {
    let functions = &ctx.project.config().services.functions;
    if ctx.options.no_functions || !functions.enabled {
        return Ok(None);
    }
    let data = ctx.state.data();
    let functions_dir = ctx.project.functions_dir();
    let mut config = FunctionsConfig::new(
        ctx.node.clone(),
        functions_dir,
        ctx.state.cache_dir(),
        ctx.api_origin,
        data.publishable_key.clone(),
    );
    config.build_command = functions
        .build_command
        .clone()
        .filter(|command| !command.trim().is_empty());
    config.workspace_id = data.workspace_id.clone();
    config.item_id = data.item_id.clone();
    secrets.warn_missing(ctx);
    config.secrets = secrets.declared.clone();
    config.inspect_port = ctx
        .options
        .inspect
        .or(ctx.project.local_config().functions.inspect_port);
    config.sink = ui::functions_sink();
    let reports = Arc::new(Mutex::new(FunctionsEvents::new(emit)));
    config.on_state = Some(Arc::new({
        let reports = Arc::clone(&reports);
        move |state: &FunctionsState| lock(&reports).state(state)
    }));
    config.on_typegen = Some(Arc::new(move |outcome: &TypegenOutcome| {
        lock(&reports).typegen(outcome);
    }));
    if let Some(missing) = still_missing_packages(functions_dir, PACKAGES_GRACE).await {
        let dir = functions_dir.display().to_string();
        events::emit(Event::Error(events::ErrorEvent {
            code: ErrorCode::PackagesMissing,
            message: format!(
                "The functions' npm packages are not installed ({} missing), so they can't be \
                 built.",
                missing.join(", ")
            ),
            hint: Some(format!("Run `npm install` in {dir}.")),
            fatal: false,
            details: serde_json::json!({ "dir": dir }),
        }));
    }
    let service = FunctionsService::start(config, ctx.callers(), ctx.tokens())
        .await
        .with_context(|| {
            format!(
                "Could not start the functions in {}",
                functions_dir.display()
            )
        })?;
    Ok(Some(service))
}

/// The `functions` events of one functions service, and the warnings that go with them.
struct FunctionsEvents {
    /// Where they go ([`events::emit`]).
    emit: Box<dyn Fn(Event) + Send>,
    /// The last `functions` event.
    last: Option<Functions>,
    /// The build failure last warned about (`functions-build-failed`).
    build_warned: Option<(String, Vec<String>)>,
    /// Why the generated types could not be regenerated the last time (`typesError`), which
    /// `functions-types-failed` warned about.
    types_error: Option<String>,
}

impl FunctionsEvents {
    fn new(emit: impl Fn(Event) + Send + 'static) -> Self {
        Self {
            emit: Box::new(emit),
            last: None,
            build_warned: None,
            types_error: None,
        }
    }

    /// The functions' state as a `functions` event; a failed build is also a
    /// `functions-build-failed` warning, once per failure.
    fn state(&mut self, state: &FunctionsState) {
        let types_error = self.types_error.clone();
        let event = match state {
            FunctionsState::Building => Functions {
                state: FunctionsStatus::Building,
                names: Vec::new(),
                errors: Vec::new(),
                message: None,
                types_error,
            },
            FunctionsState::Ready { names } => {
                self.build_warned = None;
                Functions {
                    state: FunctionsStatus::Ready,
                    names: names.clone(),
                    errors: Vec::new(),
                    message: None,
                    types_error,
                }
            }
            FunctionsState::Failed {
                message,
                errors,
                build,
                names,
            } => {
                let failure = Some((message.clone(), errors.clone()));
                if *build && self.build_warned != failure {
                    self.warn(WarningCode::FunctionsBuildFailed, message, None);
                    self.build_warned = failure;
                }
                Functions {
                    state: FunctionsStatus::Failed,
                    names: names.clone(),
                    errors: errors.clone(),
                    message: Some(message.clone()),
                    types_error,
                }
            }
        };
        self.functions(event);
    }

    /// How a generation of the functions' types went: a failure is a `functions-types-failed`
    /// warning, once per failure. A new outcome comes with the last `functions` event again,
    /// unless that is `building`, whose outcome will carry it.
    fn typegen(&mut self, outcome: &TypegenOutcome) {
        let error = match outcome {
            TypegenOutcome::Current { .. } => None,
            TypegenOutcome::Failed { message } => Some(message.clone()),
        };
        if error == self.types_error {
            return;
        }
        if let Some(message) = &error {
            let hint = "They are generated again after the next change to the functions' \
                        sources; until then, the app's frontend is typed with the previous ones.";
            self.warn(
                WarningCode::FunctionsTypesFailed,
                message,
                Some(hint.to_owned()),
            );
        }
        self.types_error = error;
        if let Some(last) = self
            .last
            .clone()
            .filter(|last| last.state != FunctionsStatus::Building)
        {
            self.functions(Functions {
                types_error: self.types_error.clone(),
                ..last
            });
        }
    }

    fn warn(&self, code: WarningCode, message: &str, hint: Option<String>) {
        (self.emit)(Event::Warning(events::Warning {
            code,
            message: format!("{}.", message.trim_end_matches('.')),
            hint,
            details: events::no_details(),
        }));
    }

    fn functions(&mut self, event: Functions) {
        self.last = Some(event.clone());
        (self.emit)(Event::Functions(event));
    }
}

/// The packages the functions' `package.json` declares that Node.js can't find from their
/// folder; `None` when every one is there (or there is no `package.json` to read).
fn missing_packages(functions_dir: &Path) -> Option<Vec<String>> {
    let package = rl_project::PackageJson::load_dir(functions_dir).ok()??;
    let missing: Vec<String> = package
        .dependencies
        .keys()
        .chain(package.dev_dependencies.keys())
        .filter(|name| rl_project::resolve_node_package(functions_dir, name).is_none())
        .cloned()
        .collect();
    (!missing.is_empty()).then_some(missing)
}

/// How long the functions' missing packages get to appear before they are reported: an
/// `npm install` still running when the functions start writes them moments later.
const PACKAGES_GRACE: Duration = Duration::from_secs(5);
/// How often [`still_missing_packages`] looks again.
const PACKAGES_RECHECK: Duration = Duration::from_millis(250);

/// [`missing_packages`], once they have stayed missing for `grace`; `None` as soon as they are
/// all there.
async fn still_missing_packages(functions_dir: &Path, grace: Duration) -> Option<Vec<String>> {
    let deadline = Instant::now() + grace;
    loop {
        let missing = missing_packages(functions_dir)?;
        if Instant::now() >= deadline {
            return Some(missing);
        }
        tokio::time::sleep(PACKAGES_RECHECK).await;
    }
}

/// What the function host gets for the secrets: the values of the secrets `rayfin.yml` declares
/// (from the environment, else `.rayfin-local/secrets.json`), and the `Values` of the functions'
/// `local.settings.json`, which the host reads itself. Kept to see them change; never logged.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretValues {
    /// The declared secrets that have a value, with it.
    pub declared: Vec<(String, String)>,
    settings: Vec<(String, String)>,
    /// The declared secrets without a value in any of them.
    missing: Vec<String>,
}

impl SecretValues {
    /// Reads them now.
    pub fn read(ctx: &BaseContext<'_>) -> Self {
        let functions_dir = ctx.project.functions_dir();
        let settings =
            rl_functions::host::local_settings_values(functions_dir).unwrap_or_else(|err| {
                tracing::debug!("could not read local.settings.json: {err}");
                Vec::new()
            });
        let declared = &ctx.project.config().secrets;
        if declared.is_empty() {
            return Self {
                settings,
                ..Self::default()
            };
        }
        let stored = ctx.state.load_secrets().unwrap_or_else(|err| {
            ui::warn(format_args!(
                "Could not read the local secret values: {err}"
            ));
            BTreeMap::new()
        });
        let names: BTreeSet<String> = settings.iter().map(|(name, _)| name.clone()).collect();
        let (declared, missing) = resolve_secrets(
            declared.iter().map(|secret| secret.name.as_str()),
            |name| std::env::var(name).ok(),
            &stored,
            &names,
        );
        Self {
            declared,
            settings,
            missing,
        }
    }

    /// Tells about each declared secret without a local value (`secret-missing`).
    pub fn warn_missing(&self, ctx: &BaseContext<'_>) {
        let settings_file = ctx.project.functions_dir().join("local.settings.json");
        let settings_file = settings_file
            .strip_prefix(ctx.project.root())
            .unwrap_or(&settings_file)
            .to_string_lossy()
            .replace('\\', "/");
        for name in &self.missing {
            ui::warning(
                WarningCode::SecretMissing,
                format_args!(
                    "secret {name} has no local value: add it to {settings_file} Values or run \
                     `rayfin-local secret set {name}`"
                ),
                json!({ "name": name }),
            );
        }
    }
}

/// Each named secret's value: `env`, else `stored`. Also returns the secrets with a value in
/// neither nor in `local.settings.json` (`settings`).
fn resolve_secrets<'a>(
    names: impl IntoIterator<Item = &'a str>,
    env: impl Fn(&str) -> Option<String>,
    stored: &BTreeMap<String, String>,
    settings: &BTreeSet<String>,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut values = Vec::new();
    let mut missing = Vec::new();
    let mut seen = BTreeSet::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        let value = env(name)
            .filter(|value| !value.is_empty())
            .or_else(|| stored.get(name).cloned());
        match value {
            Some(value) => values.push((name.to_owned(), value)),
            None if settings.contains(name) => {}
            None => missing.push(name.to_owned()),
        }
    }
    (values, missing)
}

/// What points the app's frontend at this backend.
fn rayfin_env(ctx: &BaseContext<'_>) -> RayfinEnv {
    let data = ctx.state.data();
    let public = ctx.project.env().public_env();
    RayfinEnv {
        api_origin: ctx.api_origin.to_owned(),
        functions_url: format!("{}/.rayfin-local/functions", ctx.api_origin),
        publishable_key: data.publishable_key.clone(),
        workspace_id: data.workspace_id.clone(),
        item_id: data.item_id.clone(),
        tenant_id: data.tenant_id.clone(),
        portal_url: format!("{}{}", ctx.api_origin, rl_auth::PORTAL_PATH),
        extra: rl_project::map_public_env(&public, FrontendFramework::Vite)
            .into_iter()
            .collect(),
    }
}

/// The app's frontend, as [`start_frontend`] started it.
pub enum Frontend {
    /// None runs (`--no-frontend`).
    None,
    /// The app built for `--static`, which the backend serves.
    Static(StaticSite),
    /// The Vite dev server, listening; [`announce_dev_server`] reports it.
    DevServer(Box<StartedDevServer>),
}

/// The app's Vite dev server, listening but not yet reported. Dropping it stops Vite.
pub struct StartedDevServer {
    server: DevServer,
    launch: ViteLaunch,
}

/// Starts the app's frontend: with `--static`, builds the app ([`static_site`]); else the Vite dev
/// server, which listens when this returns.
pub async fn start_frontend(ctx: &BaseContext<'_>) -> anyhow::Result<Frontend> {
    if let Some(site) = static_site(ctx).await? {
        return Ok(Frontend::Static(site));
    }
    let Some(port) = ctx.frontend_port else {
        return Ok(Frontend::None);
    };
    let launch = ViteLaunch {
        node: ctx.node.clone(),
        frontend_dir: ctx.project.frontend_dir().to_path_buf(),
        cache_dir: ctx.state.cache_dir(),
        host: dev_server_host(ctx.host).to_owned(),
        backend_origin: ctx.api_origin.to_owned(),
        env: rl_frontend::frontend_env(&rayfin_env(ctx)),
        sign_in_secret: ctx.sign_in_secret.to_owned(),
    };
    let server = DevServer::start(launch.config(port))
        .await
        .context("Could not start the app's Vite dev server")
        .inspect_err(|err| {
            events::emit(Event::Vite(Vite {
                state: ViteState::Failed,
                url: None,
                version: None,
                message: Some(ui::error_lines(err).join("\n")),
            }));
        })?;
    Ok(Frontend::DevServer(Box::new(StartedDevServer {
        server,
        launch,
    })))
}

/// With `--static`: builds the app (`services.staticHosting.buildCommand`) for the backend to
/// serve, or with `--reuse-build` serves its existing build when there is one.
async fn static_site(ctx: &BaseContext<'_>) -> anyhow::Result<Option<StaticSite>> {
    if !ctx.options.static_build {
        return Ok(None);
    }
    let hosting = &ctx.project.config().services.static_hosting;
    let index_document = hosting.index_document().to_owned();
    let config = StaticBuildConfig {
        frontend_dir: ctx.project.static_build_dir().to_path_buf(),
        build_command: hosting.build_command.clone(),
        output_dir: ctx.project.static_output_dir().to_path_buf(),
        index_document: Some(index_document.clone()),
        env: rl_frontend::frontend_env(&rayfin_env(ctx)),
        sink: ui::child_sink(),
    };
    let root = app_build(config, ctx.options.reuse_build).await?;
    Ok(Some(StaticSite {
        root,
        index_document,
    }))
}

/// Builds the app and returns its output folder; with `reuse`, an output folder that already
/// holds the index document is returned without building.
async fn app_build(config: StaticBuildConfig, reuse: bool) -> anyhow::Result<PathBuf> {
    if reuse && let Some(root) = rl_frontend::existing_static_build(&config) {
        ui::step(format_args!(
            "Serving the existing build in {}",
            root.display()
        ));
        return Ok(root);
    }
    let root = rl_frontend::build_static(config)
        .await
        .context("Could not build the app for --static")?;
    ui::step(format_args!("Built the app into {}", root.display()));
    Ok(root)
}

/// Reports the started Vite dev server (`vite` `ready`) and supervises it until `hooks` run:
/// when Vite exits on its own it is started again on the same port ([`supervise_dev_server`]);
/// the backend keeps running meanwhile. Returns its URL.
pub fn announce_dev_server(
    started: Box<StartedDevServer>,
    api_origin: &str,
    hooks: &mut StopHooks,
) -> String {
    let StartedDevServer { server, launch } = *started;
    ui::step(format_args!(
        "Vite {} dev server on {}",
        server.vite_version(),
        server.url()
    ));
    let url = server.url().to_owned();
    let ready = Vite {
        state: ViteState::Ready,
        url: Some(url.clone()),
        version: Some(server.vite_version().to_owned()).filter(|version| !version.is_empty()),
        message: None,
    };
    events::emit(Event::Vite(ready.clone()));
    let (stop, stopped) = oneshot::channel();
    let supervisor = tokio::spawn(supervise_dev_server(
        server,
        stopped,
        launch,
        api_origin.to_owned(),
        ready,
    ));
    hooks.add("the Vite dev server", move || async move {
        let _ = stop.send(());
        let _ = supervisor.await;
    });
    url
}

/// How the app's Vite dev server starts: the first time, and again after it stopped.
struct ViteLaunch {
    node: NodeRuntime,
    frontend_dir: PathBuf,
    cache_dir: PathBuf,
    host: String,
    backend_origin: String,
    env: Vec<(String, String)>,
    /// The run's secret for automatic sign-in: a restarted Vite signs the app in too.
    sign_in_secret: String,
}

impl ViteLaunch {
    fn config(&self, port: u16) -> DevServerConfig {
        DevServerConfig {
            node: self.node.clone(),
            frontend_dir: self.frontend_dir.clone(),
            cache_dir: self.cache_dir.clone(),
            host: self.host.clone(),
            port,
            backend_origin: self.backend_origin.clone(),
            env: self.env.clone(),
            sign_in_secret: Some(self.sign_in_secret.clone()),
            sink: ui::child_sink(),
        }
    }
}

/// Runs the dev server until `stop` fires. When it exits by itself, it is started again on the
/// same port after a pause ([`RestartBackoff`]), until it stops a fourth time within two minutes:
/// then it is left stopped (`vite` `failed`). `running` is the `vite` event it started with.
async fn supervise_dev_server(
    mut server: DevServer,
    mut stop: oneshot::Receiver<()>,
    launch: ViteLaunch,
    api_origin: String,
    running: Vite,
) {
    let port = server.port();
    let mut backoff = RestartBackoff::default();
    loop {
        let exit = tokio::select! {
            exit = server.wait_exit() => exit,
            _ = &mut stop => {
                if let Err(err) = server.stop().await {
                    tracing::warn!("could not stop the Vite dev server: {err}");
                }
                return;
            }
        };
        let how = match exit {
            Ok(status) => status.to_string(),
            Err(err) => err.to_string(),
        };
        let mut problem = format!("The Vite dev server stopped ({how}).");
        events::emit(Event::Vite(Vite {
            state: ViteState::Exited,
            message: Some(problem.clone()),
            ..running.clone()
        }));
        server = loop {
            let Some(pause) = backoff.next(Instant::now()) else {
                let message = format!(
                    "{problem} It stopped {} times within {} minutes, so rayfin-local no longer \
                     starts it again. The backend keeps running on {api_origin}; fix the problem \
                     in Vite's output, then restart rayfin-local.",
                    RestartBackoff::DELAYS.len() + 1,
                    RestartBackoff::WINDOW.as_secs() / 60
                );
                events::emit(Event::Vite(Vite {
                    state: ViteState::Failed,
                    message: Some(message.clone()),
                    ..running.clone()
                }));
                ui::error(&anyhow!(message));
                let _ = (&mut stop).await;
                return;
            };
            let seconds = pause.as_secs();
            events::emit(Event::Vite(Vite {
                state: ViteState::Restarting,
                message: Some(format!("{problem} Starting it again in {seconds} s.")),
                ..running.clone()
            }));
            ui::warn(format_args!(
                "{problem} Starting it again on port {port} in {seconds} s."
            ));
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                _ = &mut stop => return,
            }
            let started = tokio::select! {
                started = DevServer::start(launch.config(port)) => started,
                _ = &mut stop => return,
            };
            match started {
                Ok(server) => break server,
                Err(err) => {
                    let err = anyhow::Error::new(err);
                    problem = format!(
                        "The Vite dev server could not start again: {}",
                        ui::error_lines(&err).join(" ")
                    );
                }
            }
        };
        ui::step(format_args!(
            "Vite dev server running again on {}",
            server.url()
        ));
        events::emit(Event::Vite(Vite {
            url: Some(server.url().to_owned()),
            ..running.clone()
        }));
    }
}

/// When to start Vite again after it stopped by itself: 1, 2 and then 5 seconds after its first,
/// second and third stop within [`Self::WINDOW`]. A fourth stop within it (three restarts that
/// failed or didn't last) gives up.
#[derive(Debug, Default)]
struct RestartBackoff {
    /// When it stopped, within the window.
    stops: VecDeque<Instant>,
}

impl RestartBackoff {
    const WINDOW: Duration = Duration::from_secs(120);
    const DELAYS: [Duration; 3] = [
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(5),
    ];

    /// Records a stop at `now`; returns the pause before starting it again, or `None` to give up.
    fn next(&mut self, now: Instant) -> Option<Duration> {
        while self
            .stops
            .front()
            .is_some_and(|stop| now.duration_since(*stop) >= Self::WINDOW)
        {
            self.stops.pop_front();
        }
        self.stops.push_back(now);
        Self::DELAYS.get(self.stops.len() - 1).copied()
    }
}

/// The interface Vite listens on: `localhost` when the backend is on loopback (the backend then
/// answers on both loopback addresses, and apps list `http://localhost:<port>` in
/// `allowedRedirectUris`), else the backend's.
fn dev_server_host(host: &str) -> &str {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") || matches!(bare, "127.0.0.1" | "::1") {
        "localhost"
    } else {
        host
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use rl_project::RayfinConfig;
    use serde_json::Value;

    use super::*;

    /// What [`FunctionsEvents`] emitted, as `(type, state or code, typesError)`.
    type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

    fn recorded() -> (FunctionsEvents, Seen) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let reports = FunctionsEvents::new({
            let seen = Arc::clone(&seen);
            move |event: Event| {
                let line = event.to_json("t");
                let what = line.get("state").or(line.get("code")).unwrap().clone();
                lock(&seen).push((
                    line["type"].as_str().unwrap().to_owned(),
                    what.as_str().unwrap().to_owned(),
                    line.get("typesError").cloned().unwrap_or(Value::Null),
                ));
            }
        });
        (reports, seen)
    }

    #[test]
    fn functions_events_say_why_their_types_are_stale_until_they_are_generated() {
        let (mut reports, seen) = recorded();
        let failed = TypegenOutcome::Failed {
            message: "no Rayfin CLI".into(),
        };
        let current = |written: &[&str]| TypegenOutcome::Current {
            written: written.iter().map(|file| (*file).to_owned()).collect(),
        };
        let event = |kind: &str, what: &str, error: Value| (kind.into(), what.into(), error);
        let stale = json!("no Rayfin CLI");

        reports.state(&FunctionsState::Building);
        reports.typegen(&failed);
        reports.state(&FunctionsState::Ready {
            names: vec!["greet".into()],
        });
        assert_eq!(
            std::mem::take(&mut *lock(&seen)),
            [
                event("functions", "building", Value::Null),
                event("warning", "functions-types-failed", Value::Null),
                event("functions", "ready", stale.clone()),
            ],
            "the outcome of a build in progress carries the error"
        );

        reports.typegen(&failed);
        reports.typegen(&current(&["src/types.ts"]));
        reports.typegen(&current(&[]));
        assert_eq!(
            std::mem::take(&mut *lock(&seen)),
            [event("functions", "ready", Value::Null)],
            "the same failure warns once; once they are generated, the last state says so"
        );

        reports.typegen(&failed);
        assert_eq!(
            std::mem::take(&mut *lock(&seen)),
            [
                event("warning", "functions-types-failed", Value::Null),
                event("functions", "ready", stale),
            ]
        );
    }

    #[test]
    fn connectors_map_from_rayfin_yml() {
        let yaml = r#"
connectors:
  - name: sales
    type: fabric-semanticmodel
    version: 1
    config:
      workspaceId: 11111111-1111-1111-1111-111111111111
      itemId: 22222222-2222-2222-2222-222222222222
    auth:
      type: delegated
    operations:
      - name: executeQuery
  - name: everything
    type: kusto
    operations:
      - name: all
"#;
        let config = RayfinConfig::parse(
            yaml,
            &BTreeMap::new(),
            std::path::Path::new("rayfin.yml"),
            std::path::Path::new(".env"),
        )
        .unwrap();
        let defs = connector_defs(&config.connectors);
        assert_eq!(defs.len(), 2);
        let sales = &defs[0];
        assert_eq!(sales.name, "sales");
        assert_eq!(sales.kind, "fabric-semanticmodel");
        assert_eq!(sales.version.as_deref(), Some("1"));
        assert_eq!(
            sales.config["itemId"],
            "22222222-2222-2222-2222-222222222222"
        );
        assert_eq!(sales.auth_type.as_deref(), Some("delegated"));
        assert_eq!(sales.operations, ["executeQuery"]);
        let everything = &defs[1];
        assert_eq!(everything.auth_type, None);
        assert!(everything.operations.is_empty());
    }

    #[test]
    fn unknown_scope_audiences_are_errors() {
        let scopes = BTreeMap::from([("AzureAI".to_owned(), " api://x/.default ".to_owned())]);
        let overrides = scope_overrides(&scopes).unwrap();
        assert_eq!(overrides[&Audience::AzureAi], "api://x/.default");
        let scopes = BTreeMap::from([("Graph".to_owned(), "x".to_owned())]);
        let err = scope_overrides(&scopes).unwrap_err();
        assert!(err.to_string().contains("`Graph`"), "{err}");
    }

    #[test]
    fn loopback_hosts() {
        for host in ["127.0.0.1", "localhost", "::1", "[::1]", "127.0.0.2"] {
            assert!(is_loopback(host), "{host}");
        }
        for host in ["0.0.0.0", "::", "192.168.1.10", "example.com"] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    #[test]
    fn the_storage_signing_key_is_kept_and_a_bad_one_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys").join(STORAGE_KEY_FILE);
        let key = signing_key(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), hex::encode(key));
        assert_eq!(signing_key(&path).unwrap(), key);

        std::fs::write(&path, "not hex").unwrap();
        let replaced = signing_key(&path).unwrap();
        assert_ne!(replaced, key);
        assert_eq!(signing_key(&path).unwrap(), replaced);
    }

    #[test]
    fn secrets_come_from_the_environment_then_the_local_store() {
        let stored = BTreeMap::from([
            ("BOTH".to_owned(), "stored".to_owned()),
            ("STORED".to_owned(), "stored".to_owned()),
        ]);
        let settings = BTreeSet::from(["IN_SETTINGS".to_owned()]);
        let env = |name: &str| match name {
            "BOTH" | "ENV" => Some("env".to_owned()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let names = ["BOTH", "ENV", "STORED", "IN_SETTINGS", "EMPTY", "BOTH", " "];
        let (values, missing) = resolve_secrets(names, env, &stored, &settings);
        let values: Vec<_> = values
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            values,
            [("BOTH", "env"), ("ENV", "env"), ("STORED", "stored")]
        );
        assert_eq!(missing, ["EMPTY"]);
    }

    #[test]
    fn vite_restarts_back_off_then_give_up_after_three_failures_in_two_minutes() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut backoff = RestartBackoff::default();
        let pauses: Vec<_> = [0, 10, 20, 30]
            .into_iter()
            .map(|seconds| backoff.next(at(seconds)).map(|pause| pause.as_secs()))
            .collect();
        assert_eq!(pauses, [Some(1), Some(2), Some(5), None]);

        // Stops further apart than two minutes don't add up.
        let mut backoff = RestartBackoff::default();
        assert_eq!(backoff.next(at(0)), Some(Duration::from_secs(1)));
        assert_eq!(backoff.next(at(100)), Some(Duration::from_secs(2)));
        assert_eq!(backoff.next(at(130)), Some(Duration::from_secs(2)));
        assert_eq!(backoff.next(at(400)), Some(Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn packages_an_install_writes_moments_later_are_not_reported() {
        fn install(functions: &Path, name: &str) {
            let package = functions.join("node_modules").join(name);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("package.json"), "{}").unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let functions = dir.path().to_owned();
        std::fs::write(
            functions.join("package.json"),
            r#"{"dependencies": {"rl-test-a": "1"}, "devDependencies": {"rl-test-b": "1"}}"#,
        )
        .unwrap();
        install(&functions, "rl-test-a");
        let grace = Duration::from_millis(600);
        assert_eq!(
            still_missing_packages(&functions, grace).await,
            Some(vec!["rl-test-b".to_owned()])
        );

        let installing = tokio::spawn({
            let functions = functions.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                install(&functions, "rl-test-b");
            }
        });
        assert_eq!(
            still_missing_packages(&functions, Duration::from_secs(10)).await,
            None
        );
        installing.await.unwrap();
    }

    #[tokio::test]
    async fn reuse_build_serves_an_existing_build_and_builds_when_there_is_none() {
        /// Whether the build ran: it exits with 3.
        fn build_ran(result: anyhow::Result<PathBuf>) -> bool {
            result.is_err_and(|err| {
                matches!(
                    err.downcast_ref::<rl_frontend::FrontendError>(),
                    Some(rl_frontend::FrontendError::BuildFailed { status, .. })
                        if status.code() == Some(3)
                )
            })
        }
        let dir = tempfile::tempdir().unwrap();
        let config = || StaticBuildConfig {
            frontend_dir: dir.path().to_owned(),
            build_command: Some("exit 3".to_owned()),
            output_dir: "dist".into(),
            index_document: Some("/index.html".to_owned()),
            env: vec![],
            sink: Arc::new(|_, _, _| {}),
        };
        let dist = dir.path().join("dist");
        std::fs::create_dir(&dist).unwrap();
        assert!(build_ran(app_build(config(), true).await));

        std::fs::write(dist.join("index.html"), "<!doctype html>").unwrap();
        assert_eq!(app_build(config(), true).await.unwrap(), dist);
        assert!(build_ran(app_build(config(), false).await));
    }
}
