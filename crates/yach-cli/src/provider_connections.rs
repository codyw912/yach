use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::model_discovery_cache::{DiscoveryCache, unix_timestamp_seconds};
use futures::{StreamExt, stream};
use tokio::task::spawn_blocking;
use yach_backend::{
    ActiveModelTarget, CatalogModelEntry, ConnectionListOutcome, ConnectionMutationFuture,
    ConnectionMutationOutcome, ConnectionReplacementFuture, ConnectionReplacementOutcome,
    ConnectionRuntimeFailure, ForcedRefreshReport, ModelDiscoveryFuture, ModelDiscoveryOutcome,
    ProviderActivationFuture, ProviderActivationOutcome, ProviderConfig, ProviderConnectionRuntime,
    RefreshMode, authorize_managed_chatgpt, login_chatgpt_subscription,
    logout_chatgpt_subscription, managed_chatgpt_adapter,
    model_discovery::{ModelDiscoveryError, discover_provider_models},
    reauth_chatgpt_subscription, relogin_chatgpt_subscription,
    rig_adapter::{AnthropicAuth, MaxTokensParam, RigProviderAdapterConfig, RigProviderConfig},
};
use yach_connections::{
    ConnectionAuth, ConnectionId, ConnectionMetadataStore, ConnectionState,
    CreateConnectionOutcome, CredentialError, CredentialKind, CredentialSource, CredentialStore,
    JsonConnectionMetadataStore, NewConnectionDraft, ProviderConnection, ProviderConnectionStore,
    ProviderKind, ProviderSecret,
};

const MAX_CONNECTIONS: usize = 64;
const MAX_SNAPSHOT_ROWS: usize = 4_096;
const MAX_DISCOVERIES_IN_FLIGHT: usize = 8;
const CACHE_FRESHNESS_SECONDS: u64 = Duration::from_hours(2).as_secs();

type DiscoveryFuture = Pin<
    Box<
        dyn Future<
                Output = Result<
                    Vec<yach_backend::model_discovery::DiscoveredProviderModel>,
                    ModelDiscoveryError,
                >,
            > + Send,
    >,
>;
type ModelDiscoverer =
    Arc<dyn Fn(Arc<RigProviderAdapterConfig>, Option<String>) -> DiscoveryFuture + Send + Sync>;
/// `~/.yach/connections.json`, using the CLI's shared HOME convention.
#[must_use]
pub(crate) fn registry_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".yach/connections.json"))
}

fn model_discovery_cache_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".yach/model-discovery.json"))
}

/// True when the system registry holds at least one stored connection, so a
/// missing legacy env config can be supplied through `/connect` instead.
#[must_use]
pub(crate) fn has_stored_connections() -> bool {
    registry_path().is_some_and(|path| {
        registry_has_stored_connections(&JsonConnectionMetadataStore::new(path))
    })
}

fn credentials_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".yach/credentials.json"))
}

fn registry_has_stored_connections(store: &JsonConnectionMetadataStore) -> bool {
    store
        .load()
        .is_ok_and(|connections| !connections.is_empty())
}

/// Read-only legacy environment configuration, represented as the one transient connection.
#[derive(Clone)]
pub(crate) struct EnvironmentConnection {
    connection: ProviderConnection,
    adapter: Arc<RigProviderAdapterConfig>,
}

impl EnvironmentConnection {
    #[must_use]
    pub(crate) fn new(adapter: Arc<RigProviderAdapterConfig>) -> Self {
        let (provider, authentication) = match &adapter.provider {
            RigProviderConfig::Anthropic { auth, .. } => (
                ProviderKind::Anthropic,
                match auth {
                    AnthropicAuth::ApiKey => ConnectionAuth::ApiKey {
                        source: CredentialSource::Environment,
                    },
                    AnthropicAuth::AuthToken => ConnectionAuth::AuthToken {
                        source: CredentialSource::Environment,
                    },
                },
            ),
            RigProviderConfig::OpenAi { .. } => (
                ProviderKind::OpenAi,
                ConnectionAuth::ApiKey {
                    source: CredentialSource::Environment,
                },
            ),
            RigProviderConfig::OpenAiCompatible { .. } => (
                ProviderKind::OpenAiCompatible,
                ConnectionAuth::ApiKey {
                    source: CredentialSource::Environment,
                },
            ),
            RigProviderConfig::ChatGptSubscription { auth_file } => (
                ProviderKind::ChatGptSubscription,
                ConnectionAuth::ChatGptSubscriptionEnvironment {
                    token_dir: auth_file
                        .parent()
                        .unwrap_or(auth_file.as_path())
                        .to_path_buf(),
                },
            ),
        };
        let base_url = match &adapter.provider {
            RigProviderConfig::Anthropic { base_url, .. }
            | RigProviderConfig::OpenAi { base_url, .. } => base_url.clone(),
            RigProviderConfig::OpenAiCompatible { base_url, .. } => Some(base_url.clone()),
            RigProviderConfig::ChatGptSubscription { .. } => None,
        };
        Self {
            connection: ProviderConnection {
                id: ConnectionId::environment(),
                provider,
                label: Some(String::from("Environment")),
                key: None,
                base_url,
                authentication,
                state: ConnectionState::Ready,
            },
            adapter,
        }
    }

    /// Builds a runtime-owned adapter allocation while retaining the same
    /// opaque credential allocation as the runner's selectable adapter.
    #[must_use]
    pub(crate) fn from_runtime_adapter(adapter: &Arc<RigProviderAdapterConfig>) -> Self {
        Self::new(Arc::new((**adapter).clone()))
    }
}

#[derive(Clone, Copy)]
struct AdapterDefaults {
    timeout: Duration,
    max_tokens: u64,
    context_window: u64,
    max_tokens_param: MaxTokensParam,
    test_delay_ms: Option<u64>,
}

impl Default for AdapterDefaults {
    fn default() -> Self {
        Self {
            timeout: Duration::from_mins(2),
            max_tokens: 32_000,
            context_window: 200_000,
            max_tokens_param: MaxTokensParam::MaxTokens,
            test_delay_ms: None,
        }
    }
}

impl AdapterDefaults {
    fn from_environment(environment: Option<&EnvironmentConnection>) -> Self {
        environment.map_or_else(Self::default, |environment| Self {
            timeout: environment.adapter.timeout,
            max_tokens: environment.adapter.max_tokens,
            context_window: environment.adapter.context_window,
            max_tokens_param: environment.adapter.max_tokens_param,
            test_delay_ms: None,
        })
    }
}

#[derive(Default)]
struct AvailabilityCache {
    generation: u64,
    refresh_generation: u64,
    snapshot: Option<Arc<[CatalogModelEntry]>>,
}

/// Process-lifetime credential reads. System credential stores (macOS
/// Keychain) may prompt on every access, so a resolved secret — including a
/// confirmed-missing read — is cached per connection and cleared by every
/// successful mutation through `invalidate`. Errors are never cached: a
/// transient store failure must be retried, not remembered.
#[derive(Default)]
struct CredentialCache {
    entries: std::collections::HashMap<ConnectionId, Option<ProviderSecret>>,
}

#[derive(Clone)]
struct RuntimeState {
    store: ProviderConnectionStore,
    credentials: Arc<dyn CredentialStore>,
    environment: Option<EnvironmentConnection>,
    layers: super::ModelOverrideLayers,
    defaults: AdapterDefaults,
    cache: Arc<Mutex<AvailabilityCache>>,
    discovery_cache: Arc<Mutex<DiscoveryCache>>,
    discovery_cache_path: Option<PathBuf>,
    credential_cache: Arc<Mutex<CredentialCache>>,
    discoverer: ModelDiscoverer,
    /// Present only when this runtime owns host-user configuration. Fixture
    /// runtimes remain side-effect free unless a test injects a temp store.
    user_config: Option<yach_backend::UserConfigStore>,
    /// True only for the real system runtime: `/model` refreshes then run a
    /// due Codex release check against GitHub. Injected-store runtimes never
    /// touch the network or the host cache for it.
    check_codex_release: bool,
}

struct RuntimeStateOptions {
    defaults: AdapterDefaults,
    user_config: Option<yach_backend::UserConfigStore>,
    check_codex_release: bool,
    cache_path: Option<PathBuf>,
}

/// Construction performs no credential or provider I/O. When a discovery-cache
/// path is supplied it may rehydrate its picker snapshot from stored metadata;
/// otherwise it remains inert until the corresponding runtime operation.
pub(crate) struct CliProviderConnectionRuntime {
    state: RuntimeState,
}

impl CliProviderConnectionRuntime {
    #[must_use]
    pub(crate) fn system(
        layers: super::ModelOverrideLayers,
        environment: Option<EnvironmentConnection>,
        timeout: Duration,
        test_delay_ms: Option<u64>,
    ) -> Option<Self> {
        let path = registry_path()?;
        let credentials_path = credentials_path()?;
        let metadata: Arc<dyn ConnectionMetadataStore> =
            Arc::new(JsonConnectionMetadataStore::new(path));
        let credentials: Arc<dyn CredentialStore> =
            Arc::new(yach_connections::FileCredentialStore::new(credentials_path));
        let mut defaults = AdapterDefaults::from_environment(environment.as_ref());
        defaults.timeout = timeout;
        defaults.test_delay_ms = test_delay_ms;
        Some(Self::with_stores_and_discoverer_and_defaults(
            metadata,
            credentials,
            layers,
            environment,
            Arc::new(|adapter, client_version| {
                Box::pin(async move {
                    discover_provider_models(
                        &adapter.provider,
                        adapter.timeout,
                        client_version.as_deref(),
                    )
                    .await
                })
            }),
            RuntimeStateOptions {
                defaults,
                user_config: yach_backend::UserConfigStore::for_current_user().ok(),
                check_codex_release: true,
                cache_path: model_discovery_cache_path(),
            },
        ))
    }

    /// True when stored metadata holds a ChatGPT subscription connection.
    /// Reads metadata only; no credential I/O.
    #[must_use]
    pub(crate) fn has_chatgpt_subscription(&self) -> bool {
        self.state.store.list().is_ok_and(|connections| {
            connections
                .iter()
                .any(|connection| connection.provider == ProviderKind::ChatGptSubscription)
        })
    }

    /// Startup hook for the real runtime: when a ChatGPT subscription is
    /// connected, refresh the advertised Codex `client_version` in the
    /// background. Never blocks.
    #[must_use]
    pub(crate) fn with_codex_release_check(self) -> Self {
        if self.has_chatgpt_subscription() {
            crate::codex_release::spawn_release_check_if_due();
        }
        self
    }

    #[must_use]
    pub(crate) fn with_stores(
        metadata: Arc<dyn ConnectionMetadataStore>,
        credentials: Arc<dyn CredentialStore>,
        layers: super::ModelOverrideLayers,
        environment: Option<EnvironmentConnection>,
    ) -> Self {
        Self::with_stores_and_discoverer(
            metadata,
            credentials,
            layers,
            environment,
            Arc::new(|adapter, client_version| {
                Box::pin(async move {
                    discover_provider_models(
                        &adapter.provider,
                        adapter.timeout,
                        client_version.as_deref(),
                    )
                    .await
                })
            }),
        )
    }

    fn with_stores_and_discoverer(
        metadata: Arc<dyn ConnectionMetadataStore>,
        credentials: Arc<dyn CredentialStore>,
        layers: super::ModelOverrideLayers,
        environment: Option<EnvironmentConnection>,
        discoverer: ModelDiscoverer,
    ) -> Self {
        let defaults = AdapterDefaults::from_environment(environment.as_ref());
        Self::with_stores_and_discoverer_and_defaults(
            metadata,
            credentials,
            layers,
            environment,
            discoverer,
            RuntimeStateOptions {
                defaults,
                user_config: None,
                check_codex_release: false,
                cache_path: None,
            },
        )
    }

    #[cfg(test)]
    fn with_stores_and_discoverer_and_cache_path(
        metadata: Arc<dyn ConnectionMetadataStore>,
        credentials: Arc<dyn CredentialStore>,
        layers: super::ModelOverrideLayers,
        environment: Option<EnvironmentConnection>,
        discoverer: ModelDiscoverer,
        cache_path: Option<PathBuf>,
    ) -> Self {
        let defaults = AdapterDefaults::from_environment(environment.as_ref());
        Self::with_stores_and_discoverer_and_defaults(
            metadata,
            credentials,
            layers,
            environment,
            discoverer,
            RuntimeStateOptions {
                defaults,
                user_config: None,
                check_codex_release: false,
                cache_path,
            },
        )
    }

    fn with_stores_and_discoverer_and_defaults(
        metadata: Arc<dyn ConnectionMetadataStore>,
        credentials: Arc<dyn CredentialStore>,
        layers: super::ModelOverrideLayers,
        environment: Option<EnvironmentConnection>,
        discoverer: ModelDiscoverer,
        options: RuntimeStateOptions,
    ) -> Self {
        let RuntimeStateOptions {
            defaults,
            user_config,
            check_codex_release,
            cache_path,
        } = options;
        let discovery_cache = cache_path
            .as_deref()
            .map_or_else(DiscoveryCache::default, DiscoveryCache::load);
        let mut bootstrap_connections = cache_path
            .as_ref()
            .map_or_else(Vec::new, |_| metadata.load().unwrap_or_default());
        if let Some(environment) = &environment {
            bootstrap_connections.push(environment.connection.clone());
        }
        let snapshot = rehydrate_cached_snapshot(&discovery_cache, &layers, &bootstrap_connections);
        Self {
            state: RuntimeState {
                store: ProviderConnectionStore::new(metadata, credentials.clone()),
                credentials,
                environment,
                layers,
                defaults,
                cache: Arc::new(Mutex::new(AvailabilityCache {
                    generation: 0,
                    refresh_generation: 0,
                    snapshot,
                })),
                discovery_cache: Arc::new(Mutex::new(discovery_cache)),
                discovery_cache_path: cache_path,
                credential_cache: Arc::new(Mutex::new(CredentialCache::default())),
                discoverer,
                user_config,
                check_codex_release,
            },
        }
    }
    fn invalidate(state: &RuntimeState) {
        {
            let mut cache = lock_cache(&state.cache);
            cache.generation = cache.generation.wrapping_add(1);
            cache.snapshot = None;
        }
        lock_credential_cache(&state.credential_cache)
            .entries
            .clear();
    }

    async fn invalidate_connection(
        state: &RuntimeState,
        id: &ConnectionId,
    ) -> Result<(), ConnectionRuntimeFailure> {
        {
            let mut availability = lock_cache(&state.cache);
            availability.generation = availability.generation.wrapping_add(1);
            availability.snapshot = None;
            lock_discovery_cache(&state.discovery_cache).invalidate(id);
        }
        if state.discovery_cache_path.is_some() {
            let state = state.clone();
            match spawn_blocking(move || persist_discovery_cache(&state)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => return Err(ConnectionRuntimeFailure::Unavailable),
            }
        }
        lock_credential_cache(&state.credential_cache)
            .entries
            .clear();
        Ok(())
    }
}

impl ProviderConnectionRuntime for CliProviderConnectionRuntime {
    fn list(&self) -> yach_backend::ConnectionListFuture {
        let state = self.state.clone();
        Box::pin(async move {
            match spawn_blocking(move || list_connections(&state)).await {
                Ok(Ok(connections)) => ConnectionListOutcome::available(connections),
                Ok(Err(failure)) => ConnectionListOutcome::Failed(failure),
                Err(_) => ConnectionListOutcome::Failed(ConnectionRuntimeFailure::Unavailable),
            }
        })
    }

    fn cached_models(&self) -> Option<Arc<[CatalogModelEntry]>> {
        lock_cache(&self.state.cache).snapshot.clone()
    }

    fn refresh_models(
        &self,
        active: Option<ActiveModelTarget>,
        mode: RefreshMode,
    ) -> ModelDiscoveryFuture {
        let state = self.state.clone();
        let (generation, refresh_generation) = {
            let mut cache = lock_cache(&state.cache);
            cache.refresh_generation = cache.refresh_generation.wrapping_add(1);
            (cache.generation, cache.refresh_generation)
        };
        Box::pin(async move {
            let Ok(Ok(resolved)) = spawn_blocking({
                let state = state.clone();
                move || resolve_ready_connections(&state)
            })
            .await
            else {
                return ModelDiscoveryOutcome::Failed {
                    message: String::from("provider connection discovery is unavailable"),
                };
            };

            let has_chatgpt = resolved.connections.iter().any(|connection| {
                matches!(
                    connection.adapter.provider,
                    RigProviderConfig::ChatGptSubscription { .. }
                )
            });
            // The Codex steps (release check, catalog refresh) touch GitHub,
            // chatgpt.com and the host cache, so only the system runtime
            // runs them; injected-store runtimes stay hermetic.
            let codex_steps = state.check_codex_release && has_chatgpt;
            let mut failed_steps = Vec::new();
            let mut succeeded_steps = 0_usize;
            let mut codex_version = None;
            let mut codex_version_change = None;
            if codex_steps {
                // Normal: returns immediately unless the check is due, else
                // bounded by the check's own timeout. Forced: always checks.
                // Either way a failure soft-fails to the last known version.
                let check_mode = match mode {
                    RefreshMode::Normal => crate::codex_release::CheckMode::Due,
                    RefreshMode::Forced => crate::codex_release::CheckMode::Forced,
                };
                match spawn_blocking(move || crate::codex_release::check_latest_release(check_mode))
                    .await
                {
                    Ok(check) => {
                        if check.failed {
                            failed_steps.push(String::from("release check"));
                        } else {
                            succeeded_steps += 1;
                        }
                        if check.before != check.after {
                            codex_version_change = Some((check.before, check.after.clone()));
                        }
                        codex_version = Some(check.after);
                    }
                    Err(_) => failed_steps.push(String::from("release check")),
                }
            }

            let mut layers = state.layers.clone();
            if mode == RefreshMode::Forced && codex_steps {
                let ok = refresh_codex_catalog(&resolved.connections, RefreshMode::Forced).await;
                match ok {
                    Some(false) => failed_steps.push(String::from("Codex catalog")),
                    Some(true) => succeeded_steps += 1,
                    None => {}
                }
            }
            if let Some(cache) = super::catalog_refresh::load_codex_cache() {
                layers.fetched_codex = Some(cache);
            }
            if mode == RefreshMode::Normal && has_chatgpt {
                let connections = resolved.connections.clone();
                tokio::spawn(async move {
                    refresh_codex_catalog(&connections, RefreshMode::Normal).await
                });
            }
            let discovered_count = resolved.connections.len();
            let discoverer = state.discoverer.clone();
            let discovery_cache = state.discovery_cache.clone();
            let active_for_discovery = active.clone();
            let discovered: Vec<ConnectionDiscovery> = stream::iter(resolved.connections)
                .map(move |connection| {
                    discover_connection_models(
                        connection,
                        active_for_discovery.clone(),
                        layers.clone(),
                        discoverer.clone(),
                        discovery_cache.clone(),
                        mode,
                    )
                })
                .buffer_unordered(MAX_DISCOVERIES_IN_FLIGHT)
                .collect()
                .await;
            let mut warnings = resolved.warnings;
            let mut entries = Vec::new();
            let mut cache_updates = Vec::new();
            let mut discovery_failures = 0_usize;
            for discovery in discovered {
                entries.extend(discovery.entries);
                if let Some(update) = discovery.cache_update {
                    cache_updates.push(update);
                }
                if let Some(failure) = discovery.failure {
                    discovery_failures += 1;
                    warnings.push(failure.status_message().to_owned());
                }
            }
            // Discovery is one step. Rows alone prove nothing — a failed
            // listing keeps cached and baked fallback rows — so it succeeded
            // only if some connection listed its models. Any connection
            // failing, or every stored connection being unusable, is
            // reported as one bounded "discovery" failure.
            if discovered_count > discovery_failures {
                succeeded_steps += 1;
            }
            if discovery_failures > 0 || (discovered_count == 0 && !warnings.is_empty()) {
                failed_steps.push(String::from("discovery"));
            }
            entries.sort_by(|left, right| entry_order(left, right, active.as_ref()));
            let truncated = entries.len() > MAX_SNAPSHOT_ROWS;
            entries.truncate(MAX_SNAPSHOT_ROWS);
            if truncated {
                warnings.push(String::from("provider model list truncated"));
            }
            let snapshot: Arc<[CatalogModelEntry]> = entries.into();
            if !publish_snapshot_and_cache_updates(
                &state,
                generation,
                refresh_generation,
                snapshot.clone(),
                cache_updates,
            ) {
                return ModelDiscoveryOutcome::Superseded;
            }
            if state.discovery_cache_path.is_some() {
                let state = state.clone();
                let _ = spawn_blocking(move || persist_discovery_cache(&state)).await;
            }
            let entries = snapshot.as_ref().to_vec();
            if warnings.is_empty() && mode == RefreshMode::Normal {
                return ModelDiscoveryOutcome::Available(entries);
            }
            warnings.truncate(MAX_CONNECTIONS + 2);
            match mode {
                RefreshMode::Normal => {
                    ModelDiscoveryOutcome::AvailableWithWarnings { entries, warnings }
                }
                RefreshMode::Forced => ModelDiscoveryOutcome::Forced(ForcedRefreshReport {
                    entries,
                    warnings,
                    codex_version_change,
                    failed_steps,
                    succeeded_steps,
                    codex_version,
                }),
            }
        })
    }

    fn create(
        &self,
        draft: NewConnectionDraft,
        secret: ProviderSecret,
    ) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            let count = match spawn_blocking({
                let state = state.clone();
                move || state.store.list().map(|connections| connections.len())
            })
            .await
            {
                Ok(Ok(count)) => count,
                Ok(Err(error)) => return ConnectionMutationOutcome::Failed(store_failure(error)),
                Err(_) => {
                    return ConnectionMutationOutcome::Failed(
                        ConnectionRuntimeFailure::Unavailable,
                    );
                }
            };
            if count >= MAX_CONNECTIONS {
                return ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Conflict);
            }
            let adapter = Arc::new(adapter_for_draft(&state, &draft, secret));
            if let Err(error) = validate_adapter(&state, adapter.clone()).await {
                return ConnectionMutationOutcome::Failed(discovery_failure(error));
            }
            let store = state.store.clone();
            match spawn_blocking(move || store.create_validated(draft, secret_ref(&adapter))).await
            {
                Ok(CreateConnectionOutcome::Created(_)) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Succeeded
                }
                Ok(CreateConnectionOutcome::FailedBeforePending(error)) => {
                    ConnectionMutationOutcome::Failed(store_failure(error))
                }
                Ok(CreateConnectionOutcome::FailedAfterPending { id, error }) => {
                    ConnectionMutationOutcome::FailedAfterCreatePending {
                        id,
                        failure: store_failure(error),
                    }
                }
                Err(_) => ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Unavailable),
            }
        })
    }

    fn repair(&self, id: ConnectionId, secret: ProviderSecret) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            let connection = match load_connection(&state, &id).await {
                Ok(connection) => connection,
                Err(failure) => return ConnectionMutationOutcome::Failed(failure),
            };
            let adapter = Arc::new(adapter_for_connection(&state, &connection, secret));
            if let Err(error) = validate_adapter(&state, adapter.clone()).await {
                return ConnectionMutationOutcome::Failed(discovery_failure(error));
            }
            if let Err(failure) = Self::invalidate_connection(&state, &connection.id).await {
                return ConnectionMutationOutcome::Failed(failure);
            }
            let store = state.store.clone();
            let repair = matches!(connection.state, ConnectionState::PendingCredential);
            match spawn_blocking(move || {
                if repair {
                    store.repair_validated(&id, secret_ref(&adapter))
                } else {
                    store.repair_unavailable_ready_validated(&id, secret_ref(&adapter))
                }
            })
            .await
            {
                Ok(Ok(_)) => ConnectionMutationOutcome::Succeeded,
                Ok(Err(error)) => ConnectionMutationOutcome::Failed(store_failure(error)),
                Err(_) => ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Unavailable),
            }
        })
    }

    fn replace(
        &self,
        id: ConnectionId,
        model: Option<String>,
        secret: ProviderSecret,
    ) -> ConnectionReplacementFuture {
        let state = self.state.clone();
        Box::pin(async move {
            let connection = match load_connection(&state, &id).await {
                Ok(connection) => connection,
                Err(failure) => return ConnectionReplacementOutcome::Failed(failure),
            };
            let mut configured = adapter_for_connection(&state, &connection, secret);
            let responses_compact = model
                .as_deref()
                .and_then(|model| apply_profile(&state, &connection, model, &mut configured));
            let adapter = Arc::new(configured);
            if let Err(error) = validate_adapter(&state, adapter.clone()).await {
                return ConnectionReplacementOutcome::Failed(discovery_failure(error));
            }
            if let Err(failure) = Self::invalidate_connection(&state, &connection.id).await {
                return ConnectionReplacementOutcome::Failed(failure);
            }
            let store = state.store.clone();
            let storage_adapter = adapter.clone();
            let result =
                spawn_blocking(move || store.replace_validated(&id, secret_ref(&storage_adapter)))
                    .await;
            match result {
                Ok(Ok(())) => {
                    let candidate = model.map(|model| ProviderConfig {
                        adapter,
                        model,
                        connection_id: Some(connection.id.clone()),
                        connection_key: connection.key.clone(),
                        connection_display: connection.label.clone(),
                        test_delay_ms: state.defaults.test_delay_ms,
                        catalog_models: state.cached_snapshot(),
                        responses_compact,
                    });
                    ConnectionReplacementOutcome::Succeeded { candidate }
                }
                Ok(Err(error)) => ConnectionReplacementOutcome::Failed(store_failure(error)),
                Err(_) => {
                    ConnectionReplacementOutcome::Failed(ConnectionRuntimeFailure::Unavailable)
                }
            }
        })
    }

    fn rename(&self, id: ConnectionId, label: Option<String>) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            let store = state.store.clone();
            let persisted_id = id.clone();
            let persisted_label = label.clone();
            let outcome =
                spawn_blocking(move || store.rename(&persisted_id, persisted_label)).await;
            match outcome {
                Ok(Ok(_)) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Renamed { id, display: label }
                }
                Ok(Err(error)) => ConnectionMutationOutcome::Failed(store_failure(error)),
                Err(_) => ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Unavailable),
            }
        })
    }

    fn assign_key(
        &self,
        id: ConnectionId,
        key: yach_connections::ConnectionKey,
    ) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            let store = state.store.clone();
            let outcome = spawn_blocking(move || store.assign_key(&id, key)).await;
            match outcome {
                Ok(Ok(_)) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Succeeded
                }
                Ok(Err(error)) => ConnectionMutationOutcome::Failed(store_failure(error)),
                Err(_) => ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Unavailable),
            }
        })
    }

    fn remove(&self, id: ConnectionId) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            let connection = match load_connection(&state, &id).await {
                Ok(connection) => connection,
                Err(failure) => return ConnectionMutationOutcome::Failed(failure),
            };
            if let Err(failure) = Self::invalidate_connection(&state, &id).await {
                return ConnectionMutationOutcome::Failed(failure);
            }
            let store = state.store.clone();
            match spawn_blocking(move || {
                if matches!(
                    connection.authentication,
                    ConnectionAuth::ChatGptSubscriptionManaged { .. }
                ) {
                    logout_chatgpt_subscription(&store, &connection)
                } else {
                    store.remove(&connection.id).map_err(store_failure)
                }
            })
            .await
            {
                Ok(Ok(())) => ConnectionMutationOutcome::Succeeded,
                Ok(Err(failure)) => ConnectionMutationOutcome::Failed(failure),
                Err(_) => ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Unavailable),
            }
        })
    }

    fn probe_chatgpt(&self) -> yach_backend::ChatGptProbeFuture {
        Box::pin(async { yach_backend::probe_chatgpt_subscription().await })
    }

    fn adopt_chatgpt(
        &self,
        label: Option<String>,
        entry: yach_backend::ChatGptAuthEntry,
    ) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            match yach_backend::adopt_chatgpt_subscription(&state.store, label, entry).await {
                Ok(()) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Succeeded
                }
                Err(failure) => ConnectionMutationOutcome::Failed(failure),
            }
        })
    }

    fn login_chatgpt(
        &self,
        label: Option<String>,
        on_device_code: Option<yach_backend::DeviceCodeCallback>,
    ) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            match login_chatgpt_subscription(&state.store, label, on_device_code).await {
                Ok(()) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Succeeded
                }
                Err(failure) => ConnectionMutationOutcome::Failed(failure),
            }
        })
    }

    fn relogin_chatgpt(
        &self,
        label: Option<String>,
        entry: yach_backend::ChatGptAuthEntry,
        on_device_code: Option<yach_backend::DeviceCodeCallback>,
    ) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            match relogin_chatgpt_subscription(&state.store, label, entry, on_device_code).await {
                Ok(()) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Succeeded
                }
                Err(failure) => ConnectionMutationOutcome::Failed(failure),
            }
        })
    }

    fn reauth_chatgpt(
        &self,
        connection: yach_connections::ProviderConnection,
        on_device_code: Option<yach_backend::DeviceCodeCallback>,
    ) -> ConnectionMutationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            match reauth_chatgpt_subscription(&state.store, &connection, on_device_code).await {
                Ok(()) => {
                    Self::invalidate(&state);
                    ConnectionMutationOutcome::Succeeded
                }
                Err(failure) => ConnectionMutationOutcome::Failed(failure),
            }
        })
    }

    fn configured_default_selection(&self) -> yach_backend::ModelDefaultResult {
        let Some(store) = self.state.user_config.as_ref() else {
            return Ok(None);
        };
        let snapshot = store
            .load()
            .map_err(|_| yach_backend::ModelTargetResolutionFailure::InvalidConfig)?;
        let mut connections = self
            .state
            .store
            .list()
            .map_err(|_| yach_backend::ModelTargetResolutionFailure::AvailabilityUnknown)?;
        if let Some(environment) = &self.state.environment {
            connections.push(environment.connection.clone());
        }
        if let Some(configured) = snapshot.model_default {
            let resolved = yach_backend::resolve_model_default(&configured, &connections)?;
            let _ = store.remove_legacy_active_model();
            return Ok(Some(resolved));
        }
        let Some(legacy) = store
            .load_legacy_active_model()
            .map_err(|_| yach_backend::ModelTargetResolutionFailure::InvalidConfig)?
        else {
            return Ok(None);
        };
        let Some(connection) = connections
            .iter()
            .find(|connection| connection.id == legacy.connection_id)
        else {
            return Err(yach_backend::ModelTargetResolutionFailure::ConnectionMissing);
        };
        if connection.state != ConnectionState::Ready {
            return Err(yach_backend::ModelTargetResolutionFailure::ConnectionNotReady);
        }
        if connection.key.is_none()
            && connections
                .iter()
                .filter(|candidate| {
                    candidate.provider == connection.provider
                        && candidate.state == ConnectionState::Ready
                })
                .count()
                != 1
        {
            return Err(yach_backend::ModelTargetResolutionFailure::ConnectionKeyRequired);
        }
        let target = ActiveModelTarget {
            provider: connection.provider.as_str().to_owned(),
            connection_id: connection.id.clone(),
            connection_key: connection.key.clone(),
            model: legacy.model,
        };
        self.save_default_selection(&target)
            .map_err(|_| yach_backend::ModelTargetResolutionFailure::InvalidConfig)?;
        Ok(Some(target))
    }

    fn resolve_provider_model(
        &self,
        provider: &str,
        model: &str,
    ) -> yach_backend::ModelDefaultResult {
        let mut connections = self
            .state
            .store
            .list()
            .map_err(|_| yach_backend::ModelTargetResolutionFailure::AvailabilityUnknown)?;
        if let Some(environment) = &self.state.environment {
            connections.push(environment.connection.clone());
        }
        yach_backend::resolve_model_default(
            &yach_backend::UserModelDefault {
                provider: provider.to_owned(),
                model: model.to_owned(),
                connection: None,
            },
            &connections,
        )
        .map(Some)
    }

    fn save_default_selection(
        &self,
        target: &ActiveModelTarget,
    ) -> Result<(), yach_backend::UserConfigError> {
        let store = self
            .state
            .user_config
            .as_ref()
            .ok_or(yach_backend::UserConfigError::HomeUnavailable)?;
        let mut connections = self
            .state
            .store
            .list()
            .map_err(|_| yach_backend::UserConfigError::Io)?;
        if let Some(environment) = &self.state.environment {
            connections.push(environment.connection.clone());
        }
        let same_provider = connections
            .iter()
            .filter(|connection| {
                connection.provider.as_str() == target.provider
                    && connection.state == ConnectionState::Ready
            })
            .count();
        if same_provider > 1 && target.connection_key.is_none() {
            return Err(yach_backend::UserConfigError::Invalid);
        }
        store.persist_model_default(&yach_backend::UserModelDefault {
            provider: target.provider.clone(),
            model: target.model.clone(),
            connection: target.connection_key.clone(),
        })?;
        let _ = store.remove_legacy_active_model();
        Ok(())
    }

    fn activate(&self, id: ConnectionId, model: String) -> ProviderActivationFuture {
        let state = self.state.clone();
        Box::pin(async move {
            if let Some(environment) = state
                .environment
                .as_ref()
                .filter(|environment| environment.connection.id == id)
            {
                let mut adapter = (*environment.adapter).clone();
                let responses_compact =
                    apply_profile(&state, &environment.connection, &model, &mut adapter);
                return ProviderActivationOutcome::Activated(ProviderConfig {
                    adapter: Arc::new(adapter),
                    model,
                    connection_id: Some(environment.connection.id.clone()),
                    connection_key: None,
                    connection_display: environment.connection.label.clone(),
                    test_delay_ms: state.defaults.test_delay_ms,
                    catalog_models: state.cached_snapshot(),
                    responses_compact,
                });
            }
            let connection = match load_connection(&state, &id).await {
                Ok(connection) => connection,
                Err(failure) => return ProviderActivationOutcome::Failed(failure),
            };
            if let ConnectionAuth::ChatGptSubscriptionManaged {
                auth_file,
                account_id,
            } = &connection.authentication
            {
                if let Err(failure) =
                    authorize_managed_chatgpt(auth_file.clone(), account_id.clone()).await
                {
                    return ProviderActivationOutcome::Failed(failure);
                }
                let mut adapter = match managed_chatgpt_adapter(
                    &connection,
                    state.defaults.timeout,
                    state.defaults.max_tokens,
                    state.defaults.context_window,
                    state.defaults.max_tokens_param,
                    super::adapter_error_dialect("openai-codex"),
                ) {
                    Ok(adapter) => adapter,
                    Err(failure) => return ProviderActivationOutcome::Failed(failure),
                };
                let responses_compact = apply_profile(&state, &connection, &model, &mut adapter);
                return ProviderActivationOutcome::Activated(ProviderConfig {
                    adapter: Arc::new(adapter),
                    model,
                    connection_id: Some(connection.id.clone()),
                    connection_key: connection.key.clone(),
                    connection_display: connection.label.clone(),
                    test_delay_ms: state.defaults.test_delay_ms,
                    catalog_models: state.cached_snapshot(),
                    responses_compact,
                });
            }
            let Ok(Ok(Some(secret))) = spawn_blocking({
                let state = state.clone();
                let id = id.clone();
                move || cached_credential(&state, &id)
            })
            .await
            else {
                return ProviderActivationOutcome::Failed(ConnectionRuntimeFailure::Unavailable);
            };
            let mut adapter = adapter_for_connection(&state, &connection, secret);
            let responses_compact = apply_profile(&state, &connection, &model, &mut adapter);
            ProviderActivationOutcome::Activated(ProviderConfig {
                adapter: Arc::new(adapter),
                model,
                connection_id: Some(connection.id.clone()),
                connection_key: connection.key.clone(),
                connection_display: connection.label.clone(),
                test_delay_ms: state.defaults.test_delay_ms,
                catalog_models: state.cached_snapshot(),
                responses_compact,
            })
        })
    }
}

impl RuntimeState {
    fn cached_snapshot(&self) -> Arc<[CatalogModelEntry]> {
        lock_cache(&self.cache)
            .snapshot
            .clone()
            .unwrap_or_else(|| Arc::from([]))
    }
}

fn lock_cache(cache: &Mutex<AvailabilityCache>) -> MutexGuard<'_, AvailabilityCache> {
    match cache.lock() {
        Ok(cache) => cache,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn lock_discovery_cache(cache: &Mutex<DiscoveryCache>) -> MutexGuard<'_, DiscoveryCache> {
    match cache.lock() {
        Ok(cache) => cache,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn lock_credential_cache(cache: &Mutex<CredentialCache>) -> MutexGuard<'_, CredentialCache> {
    match cache.lock() {
        Ok(cache) => cache,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Read a credential through the process-lifetime cache: one store access per
/// connection until a mutation invalidates. Only successful reads (present or
/// confirmed-missing) are cached; errors propagate without caching.
fn cached_credential(
    state: &RuntimeState,
    id: &ConnectionId,
) -> Result<Option<ProviderSecret>, yach_connections::CredentialError> {
    if let Some(cached) = lock_credential_cache(&state.credential_cache)
        .entries
        .get(id)
    {
        return Ok(cached.clone());
    }
    let resolved = state.credentials.get(id)?;
    lock_credential_cache(&state.credential_cache)
        .entries
        .insert(id.clone(), resolved.clone());
    Ok(resolved)
}

#[cfg(test)]
fn publish_snapshot(
    state: &RuntimeState,
    generation: u64,
    refresh_generation: u64,
    snapshot: Arc<[CatalogModelEntry]>,
) -> bool {
    publish_snapshot_and_cache_updates(state, generation, refresh_generation, snapshot, Vec::new())
}

fn publish_snapshot_and_cache_updates(
    state: &RuntimeState,
    generation: u64,
    refresh_generation: u64,
    snapshot: Arc<[CatalogModelEntry]>,
    updates: Vec<(
        ProviderConnection,
        Option<String>,
        Vec<yach_backend::model_discovery::DiscoveredProviderModel>,
    )>,
) -> bool {
    let mut availability = lock_cache(&state.cache);
    if availability.generation != generation
        || availability.refresh_generation != refresh_generation
    {
        return false;
    }
    let mut discovery_cache = lock_discovery_cache(&state.discovery_cache);
    for (connection, client_version, models) in updates {
        discovery_cache.update(
            &connection,
            unix_timestamp_seconds(),
            client_version,
            models,
        );
    }
    availability.snapshot = Some(snapshot);
    true
}

fn persist_discovery_cache(state: &RuntimeState) -> std::io::Result<()> {
    let Some(path) = state.discovery_cache_path.as_deref() else {
        return Ok(());
    };
    lock_discovery_cache(&state.discovery_cache).persist(path)
}

fn list_connections(
    state: &RuntimeState,
) -> Result<Vec<ProviderConnection>, ConnectionRuntimeFailure> {
    let mut stored = match state.store.list() {
        Ok(stored) => stored,
        Err(_error) if state.environment.is_some() => Vec::new(),
        Err(error) => return Err(store_failure(error)),
    };
    let all_for_labels = stored.clone();
    for connection in &mut stored {
        if connection.state == ConnectionState::Ready {
            match cached_credential(state, &connection.id) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => connection.state = ConnectionState::PendingCredential,
            }
        }
    }
    stored.sort_by(|left, right| connection_order(left, right, &all_for_labels));
    let mut listed = state
        .environment
        .as_ref()
        .map(|environment| vec![environment.connection.clone()])
        .unwrap_or_default();
    listed.extend(stored);
    Ok(listed)
}

fn resolve_ready_connections(
    state: &RuntimeState,
) -> Result<ResolvedConnectionList, ConnectionRuntimeFailure> {
    let (stored, mut warnings) = match state.store.list() {
        Ok(stored) => (stored, Vec::new()),
        Err(_error) if state.environment.is_some() => (
            Vec::new(),
            vec![String::from("provider connection registry is unavailable")],
        ),
        Err(error) => return Err(store_failure(error)),
    };
    let mut all_connections = stored.clone();
    if let Some(environment) = &state.environment {
        all_connections.push(environment.connection.clone());
    }
    let mut connections = Vec::new();
    if let Some(environment) = &state.environment {
        connections.push(ResolvedConnection {
            connection: environment.connection.clone(),
            display: String::from("Environment"),
            adapter: environment.adapter.clone(),
        });
    }
    for connection in stored {
        if connection.state != ConnectionState::Ready {
            continue;
        }
        if matches!(
            connection.authentication,
            ConnectionAuth::ChatGptSubscriptionManaged { .. }
        ) {
            let Ok(adapter) = managed_chatgpt_adapter(
                &connection,
                state.defaults.timeout,
                state.defaults.max_tokens,
                state.defaults.context_window,
                state.defaults.max_tokens_param,
                super::adapter_error_dialect("openai-codex"),
            ) else {
                warnings.push(String::from("ChatGPT subscription is unavailable"));
                continue;
            };
            let adapter = Arc::new(adapter);
            connections.push(ResolvedConnection {
                display: connection.display_label(&all_connections),
                adapter,
                connection,
            });
            continue;
        }
        let Ok(Some(secret)) = cached_credential(state, &connection.id) else {
            warnings.push(String::from(
                "provider connection credential is unavailable",
            ));
            continue;
        };
        connections.push(ResolvedConnection {
            display: connection.display_label(&all_connections),
            adapter: Arc::new(adapter_for_connection(state, &connection, secret)),
            connection,
        });
    }
    connections.sort_by(|left, right| {
        connection_sort_key(&left.connection, &left.display)
            .cmp(&connection_sort_key(&right.connection, &right.display))
    });
    connections.truncate(MAX_CONNECTIONS + usize::from(state.environment.is_some()));
    Ok(ResolvedConnectionList {
        connections,
        warnings,
    })
}

struct ResolvedConnectionList {
    connections: Vec<ResolvedConnection>,
    warnings: Vec<String>,
}
fn rehydrate_cached_snapshot(
    cache: &DiscoveryCache,
    layers: &super::ModelOverrideLayers,
    connections: &[ProviderConnection],
) -> Option<Arc<[CatalogModelEntry]>> {
    let now = unix_timestamp_seconds();
    let mut entries = Vec::new();
    for connection in connections
        .iter()
        .filter(|connection| connection.state == ConnectionState::Ready)
    {
        let discovered = cache
            .models_for(connection, now, CACHE_FRESHNESS_SECONDS)
            .map(|cached| cached.models);
        let display = connection.display_label(connections);
        entries.extend(catalog_entries_for_connection(
            layers, connection, &display, discovered,
        ));
    }
    entries.sort_by(|left, right| entry_order(left, right, None));
    entries.truncate(MAX_SNAPSHOT_ROWS);
    (!entries.is_empty()).then(|| entries.into())
}

#[derive(Clone)]
struct ResolvedConnection {
    connection: ProviderConnection,
    display: String,
    adapter: Arc<RigProviderAdapterConfig>,
}

struct ConnectionDiscovery {
    entries: Vec<CatalogModelEntry>,
    /// The discovered rows plus the `client_version` their request sent, so
    /// publication stamps the request's version rather than a possibly
    /// advanced effective version.
    cache_update: Option<(
        ProviderConnection,
        Option<String>,
        Vec<yach_backend::model_discovery::DiscoveredProviderModel>,
    )>,
    failure: Option<ConnectionRuntimeFailure>,
}

async fn discover_connection_models(
    connection: ResolvedConnection,
    active: Option<ActiveModelTarget>,
    layers: super::ModelOverrideLayers,
    discoverer: ModelDiscoverer,
    cache: Arc<Mutex<DiscoveryCache>>,
    mode: RefreshMode,
) -> ConnectionDiscovery {
    let active_model = active
        .as_ref()
        .filter(|active| active.connection_id == connection.connection.id);
    let cached = lock_discovery_cache(&cache).models_for(
        &connection.connection,
        unix_timestamp_seconds(),
        CACHE_FRESHNESS_SECONDS,
    );
    let cached = match cached {
        Some(cached) if cached.fresh && mode == RefreshMode::Normal => {
            return ConnectionDiscovery {
                entries: catalog_entries_for_connection(
                    &layers,
                    &connection.connection,
                    &connection.display,
                    Some(cached.models),
                ),
                cache_update: None,
                failure: None,
            };
        }
        cached => cached,
    };
    let request_client_version =
        super::model_discovery_cache::listing_client_version(connection.connection.provider);
    let discovered =
        match discoverer(connection.adapter.clone(), request_client_version.clone()).await {
            Ok(discovered) => discovered,
            Err(error) => {
                let mut entries = catalog_entries_for_connection(
                    &layers,
                    &connection.connection,
                    &connection.display,
                    cached.map(|cached| cached.models),
                );
                if let Some(active) = active_model
                    && !entries.iter().any(|entry| entry.info.id == active.model)
                {
                    entries.push(catalog_entry_for_model(
                        &layers,
                        &connection.connection,
                        &connection.display,
                        &active.model,
                    ));
                }
                return ConnectionDiscovery {
                    entries,
                    cache_update: None,
                    failure: Some(discovery_failure(error)),
                };
            }
        };
    let mut entries = catalog_entries_for_connection(
        &layers,
        &connection.connection,
        &connection.display,
        Some(discovered.clone()),
    );
    if let Some(active) = active_model
        && !entries.iter().any(|entry| entry.info.id == active.model)
    {
        entries.push(catalog_entry_for_model(
            &layers,
            &connection.connection,
            &connection.display,
            &active.model,
        ));
    }
    entries.sort_by(|left, right| left.info.id.cmp(&right.info.id));
    ConnectionDiscovery {
        entries,
        cache_update: Some((connection.connection, request_client_version, discovered)),
        failure: None,
    }
}

fn catalog_entries_for_connection(
    layers: &super::ModelOverrideLayers,
    connection: &ProviderConnection,
    display: &str,
    discovered: Option<Vec<yach_backend::model_discovery::DiscoveredProviderModel>>,
) -> Vec<CatalogModelEntry> {
    let advertised = provider_label(connection.provider);
    let catalog_provider = catalog_provider_label(connection.provider);
    let catalog = yach_catalog::baked_catalog();
    let has_snapshot = match connection.provider {
        ProviderKind::ChatGptSubscription => {
            discovered.as_ref().is_some_and(|models| !models.is_empty())
        }
        _ => discovered.is_some(),
    };
    let mut entries = super::catalog_entries_from_discovery(
        advertised,
        discovered.unwrap_or_default(),
        layers,
        catalog,
    );
    for entry in &mut entries {
        entry.info.connection_id = Some(connection.id.as_str().to_owned());
        entry.info.connection_display = Some(String::from(display));
    }
    if has_snapshot {
        return entries;
    }
    let mut bootstrap_ids: Vec<&str> = catalog.model_ids(catalog_provider);
    if let Some(fetched) = &layers.fetched {
        bootstrap_ids.extend(fetched.catalog.model_ids(catalog_provider));
    }
    if let Some(fetched) = &layers.fetched_codex {
        bootstrap_ids.extend(fetched.catalog.model_ids(catalog_provider));
    }
    bootstrap_ids.sort_unstable();
    bootstrap_ids.dedup();
    for model in bootstrap_ids {
        if super::layers_tool_call(layers, catalog, catalog_provider, model) == Some(true)
            && !entries.iter().any(|entry| entry.info.id == model)
        {
            entries.push(catalog_entry_for_model(layers, connection, display, model));
        }
    }
    entries
}

fn catalog_entry_for_model(
    layers: &super::ModelOverrideLayers,
    connection: &ProviderConnection,
    display: &str,
    model: &str,
) -> CatalogModelEntry {
    let profile = layers.resolve(catalog_provider_label(connection.provider), model);
    let output_budget = yach_catalog::effective_output_budget(&profile, layers.env.max_tokens);
    CatalogModelEntry {
        info: yach_proto::ModelInfo {
            id: model.to_owned(),
            name: profile.display_name.value,
            provider: String::from(provider_label(connection.provider)),
            connection_id: Some(connection.id.as_str().to_owned()),
            connection_display: Some(String::from(display)),
        },
        curated: true,
        context_window: profile.context_window.value,
        context_window_assumed: matches!(
            profile.context_window.source,
            yach_catalog::CatalogSource::Default
        ),
        output_budget: output_budget.value,
        max_tokens_param: super::max_tokens_param_from_catalog(profile.output_tokens_param.value),
        responses_compact: profile.responses_compact.map(|capability| capability.value),
    }
}

fn entry_order(
    left: &CatalogModelEntry,
    right: &CatalogModelEntry,
    active: Option<&ActiveModelTarget>,
) -> std::cmp::Ordering {
    let left_active = active.is_some_and(|active| {
        left.info.connection_id.as_deref() == Some(active.connection_id.as_str())
            && left.info.id == active.model
    });
    let right_active = active.is_some_and(|active| {
        right.info.connection_id.as_deref() == Some(active.connection_id.as_str())
            && right.info.id == active.model
    });
    let left_active_connection = active.is_some_and(|active| {
        left.info.connection_id.as_deref() == Some(active.connection_id.as_str())
    });
    let right_active_connection = active.is_some_and(|active| {
        right.info.connection_id.as_deref() == Some(active.connection_id.as_str())
    });
    right_active
        .cmp(&left_active)
        .then_with(|| right_active_connection.cmp(&left_active_connection))
        .then_with(|| left.info.provider.cmp(&right.info.provider))
        .then_with(|| {
            left.info
                .connection_display
                .cmp(&right.info.connection_display)
        })
        .then_with(|| left.info.connection_id.cmp(&right.info.connection_id))
        .then_with(|| left.info.id.cmp(&right.info.id))
}

fn connection_order(
    left: &ProviderConnection,
    right: &ProviderConnection,
    all: &[ProviderConnection],
) -> std::cmp::Ordering {
    connection_sort_key(left, &left.display_label(all))
        .cmp(&connection_sort_key(right, &right.display_label(all)))
}

fn connection_sort_key(
    connection: &ProviderConnection,
    display: &str,
) -> (&'static str, String, String) {
    (
        provider_label(connection.provider),
        String::from(display),
        connection.id.as_str().to_owned(),
    )
}

fn load_connection(
    state: &RuntimeState,
    id: &ConnectionId,
) -> impl Future<Output = Result<ProviderConnection, ConnectionRuntimeFailure>> + Send + 'static {
    let state = state.clone();
    let id = id.clone();
    async move {
        match spawn_blocking(move || {
            state
                .store
                .list()
                .map_err(store_failure)?
                .into_iter()
                .find(|connection| connection.id == id)
                .ok_or(ConnectionRuntimeFailure::NotFound)
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ConnectionRuntimeFailure::Unavailable),
        }
    }
}

fn adapter_for_draft(
    state: &RuntimeState,
    draft: &NewConnectionDraft,
    secret: ProviderSecret,
) -> RigProviderAdapterConfig {
    adapter_for_parts(
        state,
        draft.provider(),
        draft.base_url(),
        draft.credential_kind(),
        secret,
    )
}

fn adapter_for_connection(
    state: &RuntimeState,
    connection: &ProviderConnection,
    secret: ProviderSecret,
) -> RigProviderAdapterConfig {
    adapter_for_parts(
        state,
        connection.provider,
        connection.base_url.as_deref(),
        connection.authentication.credential_kind(),
        secret,
    )
}

fn adapter_for_parts(
    state: &RuntimeState,
    provider: ProviderKind,
    base_url: Option<&str>,
    credential: CredentialKind,
    secret: ProviderSecret,
) -> RigProviderAdapterConfig {
    let error_dialect = super::adapter_error_dialect(match provider {
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::OpenAi => "openai",
        ProviderKind::OpenAiCompatible => "openai-compatible",
        ProviderKind::ChatGptSubscription => "openai-codex",
    });
    let provider = match provider {
        ProviderKind::Anthropic => RigProviderConfig::Anthropic {
            api_key: secret,
            auth: match credential {
                CredentialKind::ApiKey => AnthropicAuth::ApiKey,
                CredentialKind::AuthToken => AnthropicAuth::AuthToken,
            },
            base_url: base_url.map(String::from),
        },
        ProviderKind::OpenAi => RigProviderConfig::OpenAi {
            api_key: secret,
            base_url: base_url.map(String::from),
        },
        ProviderKind::OpenAiCompatible => RigProviderConfig::OpenAiCompatible {
            base_url: base_url.unwrap_or_default().to_owned(),
            api_key: secret,
        },
        ProviderKind::ChatGptSubscription => unreachable!("subscription cannot use an API secret"),
    };
    RigProviderAdapterConfig {
        provider,
        timeout: state.defaults.timeout,
        max_tokens: state.defaults.max_tokens,
        context_window: state.defaults.context_window,
        context_window_assumed: false,
        max_tokens_param: state.defaults.max_tokens_param,
        error_dialect,
    }
}

/// Refreshes the Codex catalog cache. `None`: no ChatGPT connection, not
/// due, or (Normal only) another refresh already running. `Some(true)`:
/// fetched or 304. `Some(false)`: the fetch or its response failed.
async fn refresh_codex_catalog(
    connections: &[ResolvedConnection],
    mode: RefreshMode,
) -> Option<bool> {
    let (auth_file, timeout) =
        connections
            .iter()
            .find_map(|connection| match &connection.adapter.provider {
                RigProviderConfig::ChatGptSubscription { auth_file } => {
                    Some((auth_file.clone(), connection.adapter.timeout))
                }
                _ => None,
            })?;
    let _guard = acquire_codex_refresh(&CODEX_CATALOG_REFRESH, mode).await?;
    // Re-evaluated under the guard: a refresh that just finished may have
    // made this one redundant (Normal), and a forced waiter must see its
    // result in the cache it reads.
    let client_version = crate::codex_release::effective_client_version();
    let existing = super::catalog_refresh::load_codex_cache();
    if !super::catalog_refresh::codex_refresh_due(
        existing.as_ref(),
        &client_version,
        super::catalog_refresh::catalog_date_now().1,
        mode,
    ) {
        return None;
    }
    // A stale client version or transformed schema cannot be revalidated:
    // 304 would keep the wrong model set or discarded capability fields.
    let existing_etag = existing
        .as_ref()
        .filter(|cache| super::catalog_refresh::codex_cache_can_revalidate(cache, &client_version))
        .and_then(|cache| cache.etag.clone());
    match yach_backend::model_discovery::fetch_chatgpt_catalog_document(
        &auth_file,
        existing_etag.as_deref(),
        timeout,
        Some(client_version.as_str()),
    )
    .await
    {
        Ok(yach_backend::model_discovery::CodexCatalogDocument::NotModified) => {
            if existing_etag.is_none() {
                return Some(false);
            }
            if let Some(existing) = existing {
                let (now_date, checked_at) = super::catalog_refresh::catalog_date_now();
                super::catalog_refresh::persist_codex_cache(
                    &super::catalog_refresh::cache_after_not_modified(
                        &existing, &now_date, checked_at,
                    ),
                );
            }
            Some(true)
        }
        Err(_) => {
            if let Some(existing) = existing {
                let checked_at = super::catalog_refresh::catalog_date_now().1;
                super::catalog_refresh::persist_codex_cache(
                    &super::catalog_refresh::cache_after_failed_response(&existing, checked_at),
                );
            }
            Some(false)
        }
        Ok(yach_backend::model_discovery::CodexCatalogDocument::Modified { body, etag }) => {
            let (now_date, checked_at) = super::catalog_refresh::catalog_date_now();
            if let Ok(cache) = super::catalog_refresh::apply_codex_catalog_response(
                &body,
                &now_date,
                checked_at,
                etag,
                &client_version,
            ) {
                super::catalog_refresh::persist_codex_cache(&cache);
                Some(true)
            } else {
                if let Some(existing) = existing {
                    super::catalog_refresh::persist_codex_cache(
                        &super::catalog_refresh::cache_after_failed_response(&existing, checked_at),
                    );
                }
                Some(false)
            }
        }
    }
}

static CODEX_CATALOG_REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Normal refreshes skip when another is running; forced ones wait their
/// turn. The lock is a parameter so tests can stay off the process-global
/// mutex (sibling tests legitimately hold it during catalog refreshes).
async fn acquire_codex_refresh(
    lock: &tokio::sync::Mutex<()>,
    mode: RefreshMode,
) -> Option<tokio::sync::MutexGuard<'_, ()>> {
    match mode {
        RefreshMode::Normal => lock.try_lock().ok(),
        RefreshMode::Forced => Some(lock.lock().await),
    }
}

fn discovery_failure(error: ModelDiscoveryError) -> ConnectionRuntimeFailure {
    match error {
        ModelDiscoveryError::Provider(provider)
            if matches!(
                provider.kind,
                yach_backend::ProviderErrorKind::Authentication
            ) =>
        {
            ConnectionRuntimeFailure::Authentication
        }
        ModelDiscoveryError::Provider(provider)
            if matches!(
                provider.kind,
                yach_backend::ProviderErrorKind::Network | yach_backend::ProviderErrorKind::Timeout
            ) =>
        {
            ConnectionRuntimeFailure::Network
        }
        ModelDiscoveryError::Unsupported { .. } | ModelDiscoveryError::Provider(_) => {
            ConnectionRuntimeFailure::Validation
        }
    }
}

fn apply_profile(
    state: &RuntimeState,
    connection: &ProviderConnection,
    model: &str,
    adapter: &mut RigProviderAdapterConfig,
) -> Option<bool> {
    let profile = state
        .layers
        .resolve(provider_label(connection.provider), model);
    let output_budget =
        yach_catalog::effective_output_budget(&profile, state.layers.env.max_tokens);
    adapter.max_tokens = output_budget.value;
    adapter.context_window = profile.context_window.value;
    adapter.context_window_assumed = matches!(
        profile.context_window.source,
        yach_catalog::CatalogSource::Default
    );
    adapter.max_tokens_param =
        super::max_tokens_param_from_catalog(profile.output_tokens_param.value);
    profile.responses_compact.map(|capability| capability.value)
}
async fn validate_adapter(
    state: &RuntimeState,
    adapter: Arc<RigProviderAdapterConfig>,
) -> Result<(), ModelDiscoveryError> {
    let client_version =
        super::model_discovery_cache::listing_client_version(match &adapter.provider {
            RigProviderConfig::ChatGptSubscription { .. } => ProviderKind::ChatGptSubscription,
            RigProviderConfig::Anthropic { .. } => ProviderKind::Anthropic,
            RigProviderConfig::OpenAi { .. } => ProviderKind::OpenAi,
            RigProviderConfig::OpenAiCompatible { .. } => ProviderKind::OpenAiCompatible,
        });
    (state.discoverer)(adapter, client_version)
        .await
        .map(|_| ())
}

fn secret_ref(adapter: &RigProviderAdapterConfig) -> &ProviderSecret {
    match &adapter.provider {
        RigProviderConfig::Anthropic { api_key, .. }
        | RigProviderConfig::OpenAi { api_key, .. }
        | RigProviderConfig::OpenAiCompatible { api_key, .. } => api_key,
        RigProviderConfig::ChatGptSubscription { .. } => {
            unreachable!("subscription has no API secret")
        }
    }
}

fn provider_label(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::OpenAi => "openai",
        ProviderKind::OpenAiCompatible => "openai-compatible",
        ProviderKind::ChatGptSubscription => "openai-codex",
    }
}

fn catalog_provider_label(provider: ProviderKind) -> &'static str {
    provider_label(provider)
}

fn store_failure(error: yach_connections::ConnectionStoreError) -> ConnectionRuntimeFailure {
    match error {
        yach_connections::ConnectionStoreError::Validation(_)
        | yach_connections::ConnectionStoreError::Credential(CredentialError::Invalid) => {
            ConnectionRuntimeFailure::Validation
        }
        yach_connections::ConnectionStoreError::Metadata(_)
        | yach_connections::ConnectionStoreError::Credential(
            CredentialError::Missing | CredentialError::AccessDenied | CredentialError::Unavailable,
        ) => ConnectionRuntimeFailure::Unavailable,
        yach_connections::ConnectionStoreError::NotFound => ConnectionRuntimeFailure::NotFound,
        yach_connections::ConnectionStoreError::NotPending
        | yach_connections::ConnectionStoreError::NotReady
        | yach_connections::ConnectionStoreError::AlreadyExists => {
            ConnectionRuntimeFailure::Conflict
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use yach_backend::{
        DialectSelection, ProviderMessage, ProviderModel, ProviderRequest, Role, TurnId,
        rig_adapter::run_provider_request,
    };

    use super::*;

    #[tokio::test]
    async fn refresh_codex_catalog_is_idle_without_chatgpt_connections() {
        for mode in [RefreshMode::Normal, RefreshMode::Forced] {
            assert_eq!(
                refresh_codex_catalog(&[], mode).await,
                None,
                "no Codex connection must not start a catalog fetch ({mode:?})"
            );
        }
    }

    #[test]
    fn forced_refresh_ignores_a_fresh_discovery_cache() {
        let connection = ready_compatible("Forced", "http://forced.invalid/v1");
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(move |_, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("fixture"),
                            display_name: None,
                        },
                    ])
                })
            }),
        );
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();

        test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Normal));
        test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Normal));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "fresh cache reused");

        let outcome = test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Forced));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "forced bypasses the cache");
        let ModelDiscoveryOutcome::Forced(report) = outcome else {
            unreachable!("forced refresh must return a report");
        };
        assert_eq!(report.entries[0].info.id, "fixture");
        assert!(
            report.codex_version_change.is_none(),
            "no ChatGPT connection"
        );
        assert!(report.failed_steps.is_empty());
    }

    #[tokio::test]
    async fn forced_codex_refresh_waits_for_an_in_flight_refresh() {
        // Test-local lock: production takes CODEX_CATALOG_REFRESH, and the
        // policy is identical — a static inside this test keeps sibling
        // catalog refreshes from racing these assertions on the global.
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let held = acquire_codex_refresh(&LOCK, RefreshMode::Normal)
            .await
            .test_unwrap();
        assert!(
            acquire_codex_refresh(&LOCK, RefreshMode::Normal)
                .await
                .is_none(),
            "normal skips when busy"
        );
        let forced =
            tokio::spawn(async move { acquire_codex_refresh(&LOCK, RefreshMode::Forced).await });
        tokio::task::yield_now().await;
        assert!(!forced.is_finished(), "forced waits");
        drop(held);
        assert!(forced.await.test_unwrap().is_some());
    }

    trait TestUnwrap {
        type Output;

        fn test_unwrap(self) -> Self::Output;
    }

    impl<T, E> TestUnwrap for Result<T, E> {
        type Output = T;

        fn test_unwrap(self) -> Self::Output {
            assert!(self.is_ok());
            match self {
                Ok(value) => value,
                Err(_) => unreachable!(),
            }
        }
    }

    impl<T> TestUnwrap for Option<T> {
        type Output = T;

        fn test_unwrap(self) -> Self::Output {
            assert!(self.is_some());
            match self {
                Some(value) => value,
                None => unreachable!(),
            }
        }
    }

    #[test]
    fn constructor_is_inert_and_cached_models_are_io_free() {
        let metadata = Arc::new(CountingMetadata::default());
        let credentials = Arc::new(CountingCredentials::default());
        let runtime = CliProviderConnectionRuntime::with_stores(
            metadata.clone(),
            credentials.clone(),
            super::super::model_layers_fixture(),
            None,
        );

        assert!(runtime.cached_models().is_none());

        assert_eq!(metadata.loads.load(Ordering::SeqCst), 0);
        assert_eq!(credentials.gets.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn baked_generation_rows_bootstrap_a_ready_connection_before_discovery() {
        let connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("OpenAI")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();

        let entries = catalog_entries_for_connection(
            &super::super::model_layers_fixture(),
            &connection,
            "OpenAI",
            None,
        );

        assert!(entries.iter().any(|entry| {
            entry.info.id == "gpt-5"
                && entry.curated
                && entry.info.connection_id.as_deref() == Some(connection.id.as_str())
        }));
        assert!(
            !entries
                .iter()
                .any(|entry| entry.info.id == "text-embedding-3-small"),
            "known non-tool-capable rows are not selectable"
        );
    }

    #[test]
    fn provider_snapshot_does_not_reintroduce_absent_catalog_models() {
        let connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Restricted")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();

        let entries = catalog_entries_for_connection(
            &super::super::model_layers_fixture(),
            &connection,
            "Restricted",
            Some(vec![
                yach_backend::model_discovery::DiscoveredProviderModel {
                    id: String::from("credential-visible-model"),
                    display_name: None,
                },
            ]),
        );

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].info.id, "credential-visible-model");
    }

    #[test]
    fn fetched_tool_call_capability_controls_bootstrap_curation() {
        let connection = ready_compatible("Fetched", "http://fetched.invalid/v1");
        let mut fetched_catalog = yach_catalog::Catalog::empty("test");
        fetched_catalog.insert(
            "openai-compatible",
            "fetched-agent",
            yach_catalog::CatalogEntry {
                context_window: Some(128_000),
                output_ceiling: Some(16_000),
                tool_call: Some(true),
                ..yach_catalog::CatalogEntry::default()
            },
        );
        fetched_catalog.insert(
            "openai-compatible",
            "fetched-embedding",
            yach_catalog::CatalogEntry {
                context_window: Some(128_000),
                output_ceiling: Some(16_000),
                tool_call: Some(false),
                ..yach_catalog::CatalogEntry::default()
            },
        );
        let layers = super::super::ModelOverrideLayers {
            user: None,
            project: None,
            fetched: Some(yach_catalog::CachedCatalog {
                etag: None,
                last_modified: None,
                checked_at_unix_ms: None,
                client_version: None,
                retrieved: String::from("test"),
                catalog: fetched_catalog,
            }),
            fetched_codex: None,
            env: yach_catalog::EnvOverrides::default(),
        };

        let entries = catalog_entries_for_connection(&layers, &connection, "Fetched", None);

        assert!(entries.iter().any(|entry| {
            entry.info.id == "fetched-agent"
                && entry.curated
                && entry.info.connection_id.as_deref() == Some(connection.id.as_str())
        }));
        assert!(
            !entries
                .iter()
                .any(|entry| entry.info.id == "fetched-embedding")
        );
    }

    #[test]
    fn fetched_codex_tool_call_controls_empty_listing_bootstrap() {
        let connection = ProviderConnection {
            id: ConnectionId::new_stored(),
            provider: ProviderKind::ChatGptSubscription,
            label: Some(String::from("Codex")),
            key: None,
            base_url: None,
            authentication: ConnectionAuth::ChatGptSubscriptionManaged {
                auth_file: PathBuf::from("/tmp/chatgpt-subscription.json"),
                account_id: String::from("acct_123"),
            },
            state: ConnectionState::Ready,
        };
        let mut fetched_catalog = yach_catalog::Catalog::empty("test");
        fetched_catalog.insert(
            "openai-codex",
            "gpt-fetched-only",
            yach_catalog::CatalogEntry {
                context_window: Some(272_000),
                tool_call: Some(true),
                ..yach_catalog::CatalogEntry::default()
            },
        );
        let layers = super::super::ModelOverrideLayers {
            user: None,
            project: None,
            fetched: None,
            fetched_codex: Some(yach_catalog::CachedCatalog {
                etag: None,
                last_modified: None,
                checked_at_unix_ms: None,
                client_version: None,
                retrieved: String::from("test"),
                catalog: fetched_catalog,
            }),
            env: yach_catalog::EnvOverrides::default(),
        };

        let entries = catalog_entries_for_connection(&layers, &connection, "Codex", None);

        assert!(
            entries.iter().any(|entry| {
                entry.info.id == "gpt-fetched-only"
                    && entry.curated
                    && entry.info.provider == "openai-codex"
            }),
            "fetched-only Codex slugs must bootstrap when live listing is empty"
        );
    }

    #[test]
    fn ready_connection_bootstraps_baked_rows_before_provider_discovery() {
        let connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("OpenAI")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        let cache_path = registry_fixture_path();
        let discoveries = Arc::new(AtomicUsize::new(0));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            {
                let discoveries = discoveries.clone();
                Arc::new(move |_, _| {
                    discoveries.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { unreachable!("bootstrap must not invoke discovery") })
                })
            },
            Some(cache_path.clone()),
        );

        let cached = runtime.cached_models().test_unwrap();
        assert!(cached.iter().any(|entry| {
            entry.info.id == "gpt-5"
                && entry.curated
                && entry.info.connection_id.as_deref() == Some(connection.id.as_str())
        }));
        assert_eq!(discoveries.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn fresh_matching_cache_bootstraps_without_invoking_discovery() {
        let connection = ready_compatible("Cached", "http://cache.invalid/v1");
        let cache_path = registry_fixture_path();
        let mut cache = DiscoveryCache::default();
        cache.update(
            &connection,
            unix_timestamp_seconds(),
            None,
            vec![yach_backend::model_discovery::DiscoveredProviderModel {
                id: String::from("cached-model"),
                display_name: Some(String::from("Cached model")),
            }],
        );
        cache.persist(&cache_path).test_unwrap();
        let discoveries = Arc::new(AtomicUsize::new(0));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            {
                let discoveries = discoveries.clone();
                Arc::new(move |_, _| {
                    discoveries.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { unreachable!("fresh cache must avoid discovery") })
                })
            },
            Some(cache_path.clone()),
        );

        let cached = runtime.cached_models().test_unwrap();
        assert_eq!(cached[0].info.id, "cached-model");
        assert_eq!(
            cached[0].info.connection_id.as_deref(),
            Some(connection.id.as_str())
        );
        assert_eq!(discoveries.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn stale_cache_is_immediately_selectable_while_refresh_discovers_replacement() {
        let connection = ready_compatible("Cached", "http://cache.invalid/v1");
        let cache_path = registry_fixture_path();
        let mut cache = DiscoveryCache::default();
        cache.update(
            &connection,
            unix_timestamp_seconds() - CACHE_FRESHNESS_SECONDS - 1,
            None,
            vec![yach_backend::model_discovery::DiscoveredProviderModel {
                id: String::from("stale-model"),
                display_name: None,
            }],
        );
        cache.persist(&cache_path).test_unwrap();
        let discoveries = Arc::new(AtomicUsize::new(0));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            {
                let discoveries = discoveries.clone();
                Arc::new(move |_, _| {
                    discoveries.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async {
                        Ok(vec![
                            yach_backend::model_discovery::DiscoveredProviderModel {
                                id: String::from("fresh-model"),
                                display_name: None,
                            },
                        ])
                    })
                })
            },
            Some(cache_path.clone()),
        );

        assert_eq!(
            runtime.cached_models().test_unwrap()[0].info.id,
            "stale-model"
        );
        let ModelDiscoveryOutcome::Available(entries) = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal))
        else {
            unreachable!("stale cache refresh must succeed");
        };
        assert_eq!(discoveries.load(Ordering::SeqCst), 1);
        assert_eq!(entries[0].info.id, "fresh-model");
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn stale_cache_rows_survive_discovery_failure() {
        let connection = ready_compatible("Cached", "http://cache.invalid/v1");
        let cache_path = registry_fixture_path();
        let mut cache = DiscoveryCache::default();
        cache.update(
            &connection,
            unix_timestamp_seconds() - CACHE_FRESHNESS_SECONDS - 1,
            None,
            vec![yach_backend::model_discovery::DiscoveredProviderModel {
                id: String::from("stale-model"),
                display_name: None,
            }],
        );
        cache.persist(&cache_path).test_unwrap();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Err(ModelDiscoveryError::Provider(yach_backend::ProviderError {
                        kind: yach_backend::ProviderErrorKind::Authentication,
                        message: String::from("redacted"),
                        redacted_debug: None,
                        metadata: yach_backend::ProviderErrorMetadata::default(),
                    }))
                })
            }),
            Some(cache_path.clone()),
        );

        let ModelDiscoveryOutcome::AvailableWithWarnings { entries, warnings } =
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.refresh_models(None, RefreshMode::Normal))
        else {
            unreachable!("stale cache rows must remain available after discovery failure");
        };
        assert!(entries.iter().any(|entry| {
            entry.info.id == "stale-model"
                && entry.info.connection_id.as_deref() == Some(connection.id.as_str())
        }));
        assert_eq!(
            warnings,
            vec![String::from("connection authentication failed")]
        );
        let _ = std::fs::remove_file(cache_path);
    }

    fn forced_report_with_discoverer(
        connection: &ProviderConnection,
        cache_path: &std::path::Path,
        discoverer: ModelDiscoverer,
    ) -> ForcedRefreshReport {
        let mut cache = DiscoveryCache::default();
        cache.update(
            connection,
            unix_timestamp_seconds() - CACHE_FRESHNESS_SECONDS - 1,
            None,
            vec![yach_backend::model_discovery::DiscoveredProviderModel {
                id: String::from("stale-model"),
                display_name: None,
            }],
        );
        cache.persist(cache_path).test_unwrap();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            discoverer,
            Some(cache_path.to_path_buf()),
        );
        let ModelDiscoveryOutcome::Forced(report) = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Forced))
        else {
            unreachable!("forced refresh must return a report");
        };
        report
    }

    #[test]
    fn forced_report_records_failed_discovery_even_when_fallback_rows_remain() {
        let connection = ready_compatible("Cached", "http://cache.invalid/v1");
        let cache_path = registry_fixture_path();
        let report = forced_report_with_discoverer(
            &connection,
            &cache_path,
            Arc::new(|_, _| {
                Box::pin(async {
                    Err(ModelDiscoveryError::Provider(yach_backend::ProviderError {
                        kind: yach_backend::ProviderErrorKind::Authentication,
                        message: String::from("redacted"),
                        redacted_debug: None,
                        metadata: yach_backend::ProviderErrorMetadata::default(),
                    }))
                })
            }),
        );
        assert!(
            report
                .entries
                .iter()
                .any(|entry| entry.info.id == "stale-model"),
            "the cached rows stay as the fallback"
        );
        assert_eq!(report.failed_steps, vec![String::from("discovery")]);
        assert_eq!(report.succeeded_steps, 0);
        assert_eq!(
            yach_backend::forced_refresh_status(&report.entries, &report),
            "models refreshed · no changes · discovery failed",
            "the single final status line carries the failure"
        );
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn forced_report_treats_an_empty_successful_listing_as_success() {
        let connection = ready_compatible("Empty", "http://empty.invalid/v1");
        let cache_path = registry_fixture_path();
        let report = forced_report_with_discoverer(
            &connection,
            &cache_path,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
        );
        assert!(report.failed_steps.is_empty());
        assert_eq!(report.succeeded_steps, 1);
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn runtime_environment_uses_a_distinct_adapter_arc_from_the_runner() {
        let runner_adapter = Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-test-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        });

        let environment = EnvironmentConnection::from_runtime_adapter(&runner_adapter);

        assert!(!Arc::ptr_eq(&runner_adapter, &environment.adapter));
        assert_eq!(environment.adapter.timeout, runner_adapter.timeout);
    }

    #[test]
    fn environment_bootstraps_curated_rows_when_registry_is_unavailable() {
        let environment = EnvironmentConnection::new(Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-test-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        }));
        let cache_path = registry_fixture_path();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(MalformedMetadata),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            Some(environment),
            Arc::new(|_, _| Box::pin(async { unreachable!("bootstrap is I/O-free") })),
            Some(cache_path.clone()),
        );

        let cached = runtime.cached_models().test_unwrap();
        assert!(cached.iter().any(|entry| {
            entry.info.id == "gpt-5" && entry.info.connection_id.as_deref() == Some("environment")
        }));
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn environment_bootstraps_curated_rows_without_a_cache_path() {
        let metadata = Arc::new(CountingMetadata::default());
        let environment = EnvironmentConnection::new(Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-test-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        }));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            metadata.clone(),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            Some(environment),
            Arc::new(|_, _| Box::pin(async { unreachable!("bootstrap is I/O-free") })),
        );

        let cached = runtime.cached_models().test_unwrap();
        assert!(cached.iter().any(|entry| {
            entry.info.id == "gpt-5" && entry.info.connection_id.as_deref() == Some("environment")
        }));
        assert_eq!(metadata.loads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn list_places_environment_first_and_marks_missing_credentials_repairable() {
        let alpha = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Alpha")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        let beta = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Beta")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        let metadata = Arc::new(FixedMetadata {
            records: vec![beta.clone(), alpha.clone()],
        });
        let credentials = Arc::new(CountingCredentials::default());
        let environment = EnvironmentConnection::new(Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-test-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        }));

        let runtime = CliProviderConnectionRuntime::with_stores(
            metadata,
            credentials.clone(),
            super::super::model_layers_fixture(),
            Some(environment),
        );

        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.list());
        let ConnectionListOutcome::Available(list) = outcome else {
            unreachable!("fixture registry should list");
        };
        let connections = list.as_slice();
        assert_eq!(connections[0].id, ConnectionId::environment());
        assert_eq!(connections[1].id, alpha.id);
        assert_eq!(connections[2].id, beta.id);
        assert!(
            connections[1..]
                .iter()
                .all(|connection| connection.state == ConnectionState::PendingCredential)
        );
        assert_eq!(credentials.gets.load(Ordering::SeqCst), 2);
    }
    #[test]
    fn malformed_registry_keeps_environment_list_and_discovery_available() {
        let environment = EnvironmentConnection::new(Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-test-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        }));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(MalformedMetadata),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            Some(environment),
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("environment-model"),
                            display_name: None,
                        },
                    ])
                })
            }),
        );
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();

        let ConnectionListOutcome::Available(list) = test_runtime.block_on(runtime.list()) else {
            unreachable!("environment remains listable despite malformed registry");
        };
        assert_eq!(list.as_slice().len(), 1);
        assert_eq!(list.as_slice()[0].id, ConnectionId::environment());
        let ModelDiscoveryOutcome::AvailableWithWarnings { entries, warnings } = test_runtime
            .block_on(runtime.refresh_models(
                Some(ActiveModelTarget {
                    provider: String::new(),
                    connection_id: ConnectionId::environment(),
                    connection_key: None,
                    model: String::from("environment-model"),
                }),
                RefreshMode::Normal,
            ))
        else {
            unreachable!("environment remains discoverable despite malformed registry");
        };
        assert!(entries.iter().any(|entry| {
            entry.info.id == "environment-model"
                && entry.info.connection_id.as_deref() == Some("environment")
        }));
        assert_eq!(
            warnings,
            &[String::from("provider connection registry is unavailable")]
        );
    }

    struct FixedMetadata {
        records: Vec<ProviderConnection>,
    }

    struct MalformedMetadata;

    impl ConnectionMetadataStore for MalformedMetadata {
        fn load(&self) -> Result<Vec<ProviderConnection>, yach_connections::RegistryError> {
            Err(yach_connections::RegistryError::Malformed)
        }

        fn lock_connection(
            &self,
            _: &ConnectionId,
        ) -> Result<
            Box<dyn yach_connections::LockedConnectionMetadata>,
            yach_connections::RegistryError,
        > {
            unreachable!("malformed metadata does not support mutation")
        }
    }

    #[test]
    fn invalidation_clears_cached_snapshot_and_rejects_a_stale_generation_publication() {
        let runtime = CliProviderConnectionRuntime::with_stores(
            Arc::new(CountingMetadata::default()),
            Arc::new(CountingCredentials::default()),
            super::super::model_layers_fixture(),
            None,
        );
        let cached: Arc<[CatalogModelEntry]> = vec![fixture_entry("cached", "first")].into();
        {
            let mut cache = runtime.state.cache.lock().test_unwrap();
            cache.snapshot = Some(cached);
        }
        let stale_generation = runtime.state.cache.lock().test_unwrap().generation;
        CliProviderConnectionRuntime::invalidate(&runtime.state);
        let replacement: Arc<[CatalogModelEntry]> = vec![fixture_entry("fresh", "second")].into();

        assert!(!publish_snapshot(
            &runtime.state,
            stale_generation,
            0,
            replacement.clone(),
        ));
        assert!(
            runtime.cached_models().is_none(),
            "a successful mutation must not leave invalidated rows selectable"
        );
        let current_generation = runtime.state.cache.lock().test_unwrap().generation;
        assert!(publish_snapshot(
            &runtime.state,
            current_generation,
            0,
            replacement.clone(),
        ));
        assert!(Arc::ptr_eq(
            &replacement,
            &runtime.cached_models().test_unwrap()
        ));
    }

    #[test]
    fn invalidated_refresh_cannot_publish_discovery_rows_to_the_raw_cache() {
        let connection = ready_compatible("Cached", "http://cache.invalid/v1");
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            Some(registry_fixture_path()),
        );

        let (generation, refresh_generation) = {
            let cache = runtime.state.cache.lock().test_unwrap();
            (cache.generation, cache.refresh_generation)
        };
        CliProviderConnectionRuntime::invalidate(&runtime.state);

        assert!(!publish_snapshot_and_cache_updates(
            &runtime.state,
            generation,
            refresh_generation,
            vec![fixture_entry("fresh", "Cached")].into(),
            vec![(
                connection.clone(),
                None,
                vec![yach_backend::model_discovery::DiscoveredProviderModel {
                    id: String::from("fresh"),
                    display_name: None,
                }],
            )],
        ));
        assert!(
            lock_discovery_cache(&runtime.state.discovery_cache)
                .models_for(
                    &connection,
                    unix_timestamp_seconds(),
                    CACHE_FRESHNESS_SECONDS
                )
                .is_none()
        );
    }
    #[test]
    fn serialized_persistence_writes_the_latest_live_discovery_cache() {
        let connection = ready_compatible("Cached", "http://cache.invalid/v1");
        let cache_path = registry_fixture_path();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            Some(cache_path.clone()),
        );
        {
            lock_discovery_cache(&runtime.state.discovery_cache).update(
                &connection,
                unix_timestamp_seconds(),
                None,
                vec![yach_backend::model_discovery::DiscoveredProviderModel {
                    id: String::from("first"),
                    display_name: None,
                }],
            );
        }
        persist_discovery_cache(&runtime.state).test_unwrap();
        {
            lock_discovery_cache(&runtime.state.discovery_cache).update(
                &connection,
                unix_timestamp_seconds(),
                None,
                vec![yach_backend::model_discovery::DiscoveredProviderModel {
                    id: String::from("second"),
                    display_name: None,
                }],
            );
        }
        persist_discovery_cache(&runtime.state).test_unwrap();

        assert_eq!(
            DiscoveryCache::load(&cache_path)
                .models_for(
                    &connection,
                    unix_timestamp_seconds(),
                    CACHE_FRESHNESS_SECONDS
                )
                .test_unwrap()
                .models[0]
                .id,
            "second"
        );
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn newer_refresh_keeps_its_snapshot_when_an_older_refresh_finishes_last() {
        let connection = ready_compatible("Refresh", "http://refresh.invalid/v1");
        let (first_sender, first_receiver) = tokio::sync::oneshot::channel();
        let (second_sender, second_receiver) = tokio::sync::oneshot::channel();
        let receivers = Arc::new(Mutex::new(std::collections::VecDeque::from([
            first_receiver,
            second_receiver,
        ])));
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(move |_, _| {
                // Take the reply channel before signaling. Signaling first let
                // the second refresh pop the first channel in the gap, so each
                // refresh waited on the other's reply and the test hung.
                let receiver = receivers.lock().test_unwrap().pop_front().test_unwrap();
                started_sender.send(()).test_unwrap();
                Box::pin(async move { receiver.await.test_unwrap() })
            }),
        );
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();
        let first = test_runtime.spawn(runtime.refresh_models(None, RefreshMode::Normal));
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .test_unwrap();
        let second = test_runtime.spawn(runtime.refresh_models(None, RefreshMode::Normal));
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .test_unwrap();

        second_sender
            .send(Ok(vec![
                yach_backend::model_discovery::DiscoveredProviderModel {
                    id: String::from("newer"),
                    display_name: None,
                },
            ]))
            .test_unwrap();
        assert!(matches!(
            test_runtime.block_on(second).test_unwrap(),
            ModelDiscoveryOutcome::Available(_)
        ));
        first_sender
            .send(Ok(vec![
                yach_backend::model_discovery::DiscoveredProviderModel {
                    id: String::from("older"),
                    display_name: None,
                },
            ]))
            .test_unwrap();
        assert!(matches!(
            test_runtime.block_on(first).test_unwrap(),
            ModelDiscoveryOutcome::Superseded
        ));
        assert_eq!(runtime.cached_models().test_unwrap()[0].info.id, "newer");
    }

    #[test]
    fn refresh_returns_superseded_after_runtime_generation_invalidation() {
        let connection = ready_compatible("Stale", "http://stale.invalid/v1");
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("stale-model"),
                            display_name: None,
                        },
                    ])
                })
            }),
        );
        let refresh = runtime.refresh_models(None, RefreshMode::Normal);
        CliProviderConnectionRuntime::invalidate(&runtime.state);

        assert!(matches!(
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(refresh),
            ModelDiscoveryOutcome::Superseded
        ));
    }

    #[test]
    fn refresh_keeps_same_model_from_two_connections_as_exact_rows() {
        let first = ready_compatible("First", "http://one.invalid/v1");
        let second = ready_compatible("Second", "http://two.invalid/v1");
        let discoverer: ModelDiscoverer = Arc::new(|_, _| {
            Box::pin(async {
                Ok(vec![
                    yach_backend::model_discovery::DiscoveredProviderModel {
                        id: String::from("shared-model"),

                        display_name: Some(String::from("Shared model")),
                    },
                ])
            })
        });
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![first.clone(), second.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            discoverer,
        );

        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal));
        let ModelDiscoveryOutcome::Available(entries) = outcome else {
            unreachable!("fixture discovery should succeed");
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].info.id, "shared-model");
        assert_eq!(entries[1].info.id, "shared-model");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.info.connection_id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some(first.id.as_str()), Some(second.id.as_str())]
        );
    }
    #[test]
    fn refresh_synthesizes_omitted_active_model() {
        let connection = ready_compatible("Active", "http://active.invalid/v1");
        let active = ActiveModelTarget {
            provider: String::new(),
            connection_id: connection.id.clone(),
            connection_key: None,
            model: String::from("active-model"),
        };
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("other-model"),
                            display_name: None,
                        },
                    ])
                })
            }),
        );

        let ModelDiscoveryOutcome::Available(entries) = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(Some(active), RefreshMode::Normal))
        else {
            unreachable!("active fallback remains available");
        };

        assert_eq!(entries[0].info.id, "active-model");
        assert_eq!(
            entries[0].info.connection_id.as_deref(),
            Some(connection.id.as_str())
        );
    }

    #[test]
    fn refresh_isolates_auth_failure_without_exposing_provider_body_or_key() {
        let successful = ready_compatible("Successful", "http://success.invalid/v1");
        let failing = ready_compatible("Failing", "http://failure.invalid/v1");
        let discoverer: ModelDiscoverer = Arc::new(|adapter, _| {
            let fails = matches!(
                &adapter.provider,
                RigProviderConfig::OpenAiCompatible { base_url, .. }
                    if base_url == "http://failure.invalid/v1"
            );
            Box::pin(async move {
                if fails {
                    Err(ModelDiscoveryError::Provider(yach_backend::ProviderError {
                        kind: yach_backend::ProviderErrorKind::Authentication,
                        message: String::from("response-body-sentinel"),
                        redacted_debug: Some(String::from("submitted-key-sentinel")),
                        metadata: yach_backend::ProviderErrorMetadata::default(),
                    }))
                } else {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("available-model"),
                            display_name: None,
                        },
                    ])
                }
            })
        });
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![failing.clone(), successful.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            discoverer,
        );

        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal));
        let ModelDiscoveryOutcome::AvailableWithWarnings { entries, warnings } = &outcome else {
            unreachable!(
                "successful connection must survive its peer failure with a bounded warning"
            );
        };
        assert!(entries.iter().any(|entry| {
            entry.info.id == "available-model"
                && entry.info.connection_id.as_deref() == Some(successful.id.as_str())
        }));
        assert_eq!(
            warnings,
            &[String::from("connection authentication failed")]
        );
        let rendered = format!("{outcome:?}");
        assert!(!rendered.contains("response-body-sentinel"));
        assert!(!rendered.contains("submitted-key-sentinel"));
        assert!(!rendered.contains("fixture-secret"));
    }

    #[test]
    fn refresh_represents_active_environment_chatgpt_without_persisted_subscription_auth() {
        let environment = EnvironmentConnection::new(Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::ChatGptSubscription {
                auth_file: PathBuf::from("/tmp/unused-chatgpt-token-dir/auth.json"),
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        }));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: Vec::new(),
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            Some(environment),
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("gpt-test"),
                            display_name: Some(String::from("GPT Test")),
                        },
                    ])
                })
            }),
        );

        let outcome =
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.refresh_models(
                    Some(ActiveModelTarget {
                        provider: String::new(),
                        connection_id: ConnectionId::environment(),
                        connection_key: None,
                        model: String::from("gpt-5"),
                    }),
                    RefreshMode::Normal,
                ));
        let ModelDiscoveryOutcome::Available(entries) = outcome else {
            unreachable!("active environment subscription must be visible");
        };
        let ids: Vec<&str> = entries.iter().map(|entry| entry.info.id.as_str()).collect();
        assert!(ids.contains(&"gpt-5"));
        assert!(ids.contains(&"gpt-test"));
        assert!(
            entries
                .iter()
                .all(|entry| entry.info.connection_id.as_deref() == Some("environment"))
        );
    }

    #[test]
    fn refresh_lists_discovered_models_for_managed_chatgpt_without_activation() {
        let connection = ProviderConnection {
            id: ConnectionId::new_stored(),
            provider: ProviderKind::ChatGptSubscription,
            label: Some(String::from("Codex")),
            key: None,
            base_url: None,
            authentication: ConnectionAuth::ChatGptSubscriptionManaged {
                auth_file: PathBuf::from("/tmp/chatgpt-subscription.json"),
                account_id: String::from("acct_123"),
            },
            state: ConnectionState::Ready,
        };
        let connection_id = connection.id.as_str().to_owned();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("gpt-5.6-sol"),
                            display_name: Some(String::from("GPT-5.6 Sol")),
                        },
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("gpt-test"),
                            display_name: Some(String::from("GPT Test")),
                        },
                    ])
                })
            }),
        );

        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal));
        let ModelDiscoveryOutcome::Available(entries) = outcome else {
            unreachable!("managed ChatGPT must list discovered models without activation");
        };
        let Some(codex) = entries.iter().find(|entry| entry.info.id == "gpt-5.6-sol") else {
            unreachable!("live Codex slug must stay selectable");
        };
        assert_eq!(codex.context_window, 272_000);
        assert!(entries.iter().any(|entry| entry.info.id == "gpt-test"));
        assert!(
            entries
                .iter()
                .all(
                    |entry| entry.info.connection_id.as_deref() == Some(connection_id.as_str())
                        && entry.info.provider == "openai-codex"
                )
        );
    }
    #[test]
    fn refresh_stamps_codex_rows_with_the_request_time_client_version() {
        let connection = ProviderConnection {
            id: ConnectionId::new_stored(),
            provider: ProviderKind::ChatGptSubscription,
            label: Some(String::from("Codex")),
            key: None,
            base_url: None,
            authentication: ConnectionAuth::ChatGptSubscriptionManaged {
                auth_file: PathBuf::from("/tmp/chatgpt-subscription.json"),
                account_id: String::from("acct_123"),
            },
            state: ConnectionState::Ready,
        };
        // The discoverer records the client_version the request actually
        // carried; the cache row must carry that same version even if the
        // advertised effective version has since advanced.
        let requested = Arc::new(std::sync::Mutex::new(None::<String>));
        let requested_in_discoverer = requested.clone();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection.clone()],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(move |_, client_version| {
                let requested_in_discoverer = requested_in_discoverer.clone();
                Box::pin(async move {
                    *requested_in_discoverer.lock().test_unwrap() = client_version;
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("gpt-test"),
                            display_name: None,
                        },
                    ])
                })
            }),
        );
        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal));
        assert!(matches!(outcome, ModelDiscoveryOutcome::Available(_)));
        let Some(requested) = requested.lock().test_unwrap().clone() else {
            unreachable!("the ChatGPT discoverer ran once");
        };
        let path = registry_fixture_path();
        lock_discovery_cache(&runtime.state.discovery_cache)
            .persist(&path)
            .test_unwrap();
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).test_unwrap()).test_unwrap();
        let _ = std::fs::remove_file(path);
        assert_eq!(
            document["connections"][0]["client_version"].as_str(),
            Some(requested.as_str()),
            "the cache row carries the version the discovery request sent"
        );
    }

    #[test]
    fn empty_chatgpt_discovery_bootstraps_known_openai_tool_models() {
        let connection = ProviderConnection {
            id: ConnectionId::new_stored(),
            provider: ProviderKind::ChatGptSubscription,
            label: Some(String::from("Codex")),
            key: None,
            base_url: None,
            authentication: ConnectionAuth::ChatGptSubscriptionManaged {
                auth_file: PathBuf::from("/tmp/chatgpt-subscription.json"),
                account_id: String::from("acct_123"),
            },
            state: ConnectionState::Ready,
        };
        let connection_id = connection.id.as_str().to_owned();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
        );

        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal));
        let ModelDiscoveryOutcome::Available(entries) = outcome else {
            unreachable!("empty Codex listing must keep baked models selectable");
        };
        let Some(codex) = entries.iter().find(|entry| entry.info.id == "gpt-5.6-sol") else {
            unreachable!("empty Codex discovery must bootstrap bundled Codex models");
        };
        assert_eq!(codex.info.provider, "openai-codex");
        assert_eq!(
            codex.info.connection_id.as_deref(),
            Some(connection_id.as_str())
        );
        assert_eq!(codex.context_window, 272_000);
        assert!(
            entries.iter().any(|entry| entry.info.id == "gpt-5.6-terra")
                && entries.iter().any(|entry| entry.info.id == "gpt-5.6-luna"),
            "empty Codex listing must bootstrap the listed 5.6 family"
        );
        assert!(
            !entries.iter().any(|entry| entry.info.id == "gpt-4o"),
            "empty Codex listing must not bootstrap the OpenAI API catalog"
        );
    }

    #[test]
    fn failed_chatgpt_discovery_bootstraps_known_openai_tool_models() {
        let connection = ProviderConnection {
            id: ConnectionId::new_stored(),
            provider: ProviderKind::ChatGptSubscription,
            label: Some(String::from("Codex")),
            key: None,
            base_url: None,
            authentication: ConnectionAuth::ChatGptSubscriptionManaged {
                auth_file: PathBuf::from("/tmp/chatgpt-subscription.json"),
                account_id: String::from("acct_123"),
            },
            state: ConnectionState::Ready,
        };
        let connection_id = connection.id.as_str().to_owned();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata {
                records: vec![connection],
            }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Err(ModelDiscoveryError::Provider(yach_backend::ProviderError {
                        kind: yach_backend::ProviderErrorKind::Authentication,
                        message: String::from("provider model discovery failed"),
                        redacted_debug: Some(String::from("model_listing_authentication")),
                        metadata: yach_backend::ProviderErrorMetadata::default(),
                    }))
                })
            }),
        );

        let outcome = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal));
        let ModelDiscoveryOutcome::AvailableWithWarnings { entries, warnings } = outcome else {
            unreachable!("failed Codex listing must keep baked models selectable");
        };
        assert!(
            entries.iter().any(|entry| {
                entry.info.id == "gpt-5.6-sol"
                    && entry.info.provider == "openai-codex"
                    && entry.info.connection_id.as_deref() == Some(connection_id.as_str())
            }),
            "failed Codex discovery must bootstrap bundled Codex models"
        );
        assert_eq!(
            warnings,
            &[String::from("connection authentication failed")]
        );
    }

    #[test]
    fn provider_connection_switch_a_b_a_restores_complete_config() {
        let (a_url, a_requests) = local_provider_request_fixture(2);
        let (b_url, b_requests) = local_provider_request_fixture(1);
        let a = ready_compatible("A", &a_url);
        let b = ready_compatible("B", &b_url);
        let credentials = Arc::new(MutableCredentials::default());
        credentials
            .put(&a.id, &ProviderSecret::new(String::from("key-a-sentinel")))
            .test_unwrap();
        credentials
            .put(&b.id, &ProviderSecret::new(String::from("key-b-sentinel")))
            .test_unwrap();
        let layers = super::super::model_layers_fixture();
        let expected = layers.resolve("openai-compatible", "gpt-4.1");
        let expected_budget =
            yach_catalog::effective_output_budget(&expected, layers.env.max_tokens);
        let runtime = CliProviderConnectionRuntime::with_stores(
            Arc::new(FixedMetadata {
                records: vec![a.clone(), b.clone()],
            }),
            credentials,
            layers,
            None,
        );
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();
        let activate =
            |id: ConnectionId| test_runtime.block_on(runtime.activate(id, String::from("gpt-4.1")));

        let ProviderActivationOutcome::Activated(config_a) = activate(a.id.clone()) else {
            unreachable!("A activation succeeds");
        };
        let ProviderActivationOutcome::Activated(config_b) = activate(b.id.clone()) else {
            unreachable!("B activation succeeds");
        };
        let ProviderActivationOutcome::Activated(config_a_again) = activate(a.id.clone()) else {
            unreachable!("A reactivation succeeds");
        };

        for (config, connection, expected_key, expected_url, expected_display) in [
            (&config_a, &a, "key-a-sentinel", &a_url, "A"),
            (&config_b, &b, "key-b-sentinel", &b_url, "B"),
            (&config_a_again, &a, "key-a-sentinel", &a_url, "A"),
        ] {
            assert_eq!(config.connection_id.as_ref(), Some(&connection.id));
            assert_eq!(config.connection_display.as_deref(), Some(expected_display));
            assert_eq!(config.model, "gpt-4.1");
            assert_eq!(config.adapter.context_window, expected.context_window.value);
            assert_eq!(config.adapter.max_tokens, expected_budget.value);
            assert_eq!(
                config.adapter.max_tokens_param,
                super::super::max_tokens_param_from_catalog(expected.output_tokens_param.value)
            );
            let RigProviderConfig::OpenAiCompatible { api_key, base_url } =
                &config.adapter.provider
            else {
                unreachable!("fixture uses compatible adapter");
            };
            assert_eq!(base_url, expected_url);
            api_key.with_exposed(|key| assert_eq!(key, expected_key));
        }

        for config in [&config_a, &config_b, &config_a_again] {
            let _ = test_runtime.block_on(run_provider_request(
                &config.adapter,
                ProviderRequest {
                    turn_id: TurnId(String::from("connection-switch-turn")),
                    model: ProviderModel {
                        provider: String::from("openai-compatible"),
                        model: config.model.clone(),
                    },
                    messages: vec![ProviderMessage::text(
                        Role::User,
                        String::from("connection switch fixture"),
                    )],
                    extensions: Vec::new(),
                    native_request: None,
                    approved_tool_advertising: None,
                },
            ));
        }

        let expected_param = match config_a.adapter.max_tokens_param {
            MaxTokensParam::MaxTokens => "\"max_tokens\"",
            MaxTokensParam::MaxCompletionTokens => "\"max_completion_tokens\"",
        };
        for (request, expected_key) in [
            (a_requests.recv().test_unwrap(), "key-a-sentinel"),
            (b_requests.recv().test_unwrap(), "key-b-sentinel"),
            (a_requests.recv().test_unwrap(), "key-a-sentinel"),
        ] {
            assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1"));
            assert!(request.contains(&format!("authorization: Bearer {expected_key}")));
            assert!(request.contains("\"model\":\"gpt-4.1\""));
            assert!(request.contains(expected_param));
        }
    }

    #[test]
    fn environment_activation_applies_selected_model_profile() {
        let adapter = Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-test-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(7),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        });
        let layers = super::super::model_layers_fixture();
        let expected = layers.resolve("openai", "gpt-5.1-codex-max");
        let expected_budget =
            yach_catalog::effective_output_budget(&expected, layers.env.max_tokens);
        let runtime = CliProviderConnectionRuntime::with_stores(
            Arc::new(CountingMetadata::default()),
            Arc::new(CountingCredentials::default()),
            layers,
            Some(EnvironmentConnection::new(adapter)),
        );

        let ProviderActivationOutcome::Activated(config) = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.activate(
                ConnectionId::environment(),
                String::from("gpt-5.1-codex-max"),
            ))
        else {
            unreachable!("environment activation succeeds");
        };

        assert_eq!(config.adapter.context_window, expected.context_window.value);
        assert_eq!(config.adapter.max_tokens, expected_budget.value);
        assert_eq!(
            config.adapter.max_tokens_param,
            super::super::max_tokens_param_from_catalog(expected.output_tokens_param.value)
        );
        assert_eq!(config.responses_compact, Some(true));
    }
    #[test]
    fn refresh_bounds_64_stored_plus_environment_to_eight_in_flight_and_preserves_active() {
        let stored: Vec<ProviderConnection> = (0..64)
            .map(|index| {
                ready_compatible(
                    &format!("stored-{index:03}"),
                    &format!("http://gateway-{index}.invalid/v1"),
                )
            })
            .collect();
        let active_connection = stored.last().test_unwrap().id.clone();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let discoverer: ModelDiscoverer = {
            let in_flight = in_flight.clone();
            let peak = peak.clone();
            Arc::new(move |_, _| {
                let in_flight = in_flight.clone();
                let peak = peak.clone();
                Box::pin(async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok((0..100)
                        .map(
                            |index| yach_backend::model_discovery::DiscoveredProviderModel {
                                id: format!("fixture-model-{index:03}"),
                                display_name: None,
                            },
                        )
                        .collect())
                })
            })
        };
        let environment = EnvironmentConnection::new(Arc::new(RigProviderAdapterConfig {
            provider: RigProviderConfig::OpenAi {
                api_key: ProviderSecret::new(String::from("environment-fixture-secret")),
                base_url: None,
            },
            timeout: Duration::from_secs(1),
            max_tokens: 1,
            context_window: 1,
            context_window_assumed: false,
            max_tokens_param: MaxTokensParam::MaxTokens,
            error_dialect: DialectSelection::Missing,
        }));
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata { records: stored }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            Some(environment),
            discoverer,
        );

        let outcome =
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.refresh_models(
                    Some(ActiveModelTarget {
                        provider: String::new(),
                        connection_id: active_connection.clone(),
                        connection_key: None,
                        model: String::from("fixture-model-099"),
                    }),
                    RefreshMode::Normal,
                ));
        let ModelDiscoveryOutcome::AvailableWithWarnings { entries, warnings } = outcome else {
            unreachable!("bounded fixture discovery should complete with truncation warning");
        };

        assert_eq!(entries.len(), MAX_SNAPSHOT_ROWS);
        assert_eq!(warnings, &[String::from("provider model list truncated")]);
        assert!(peak.load(Ordering::SeqCst) <= MAX_DISCOVERIES_IN_FLIGHT);
        assert_eq!(
            entries[0].info.connection_id.as_deref(),
            Some(active_connection.as_str())
        );
        assert_eq!(entries[0].info.id, "fixture-model-099");
        assert!(
            entries[..100].iter().all(
                |entry| entry.info.connection_id.as_deref() == Some(active_connection.as_str())
            )
        );
    }

    #[test]
    fn injected_validation_failure_never_reaches_store() {
        let metadata = Arc::new(CountingMetadata::default());
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            metadata.clone(),
            Arc::new(CountingCredentials::default()),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Err(ModelDiscoveryError::Provider(yach_backend::ProviderError {
                        kind: yach_backend::ProviderErrorKind::Authentication,
                        message: String::from("redacted"),
                        redacted_debug: None,
                        metadata: yach_backend::ProviderErrorMetadata::default(),
                    }))
                })
            }),
        );
        let outcome = tokio::runtime::Runtime::new().test_unwrap().block_on(
            runtime.create(
                NewConnectionDraft::new(
                    ProviderKind::OpenAiCompatible,
                    Some(String::from("fixture")),
                    Some(String::from("http://fixture.invalid/v1")),
                )
                .test_unwrap(),
                ProviderSecret::new(String::from("validation-key")),
            ),
        );
        assert!(matches!(
            outcome,
            ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Authentication)
        ));
        assert_eq!(metadata.loads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn persisted_create_failure_retries_by_repairing_the_same_pending_connection() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());

        credentials.fail_next_put();
        let runtime = mutable_runtime(metadata, credentials);
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();
        let draft = NewConnectionDraft::new(
            ProviderKind::OpenAi,
            Some(String::from("Retry fixture")),
            None,
        )
        .test_unwrap();

        let pending_id = match test_runtime
            .block_on(runtime.create(draft, ProviderSecret::new(String::from("first-secret"))))
        {
            ConnectionMutationOutcome::FailedAfterCreatePending { id, .. } => id,
            outcome => unreachable!("create must report its durable pending ID: {outcome:?}"),
        };

        let ConnectionListOutcome::Available(list) = test_runtime.block_on(runtime.list()) else {
            unreachable!("pending connection must remain listable");
        };
        assert_eq!(list.as_slice().len(), 1);
        assert_eq!(list.as_slice()[0].id, pending_id);
        assert_eq!(list.as_slice()[0].state, ConnectionState::PendingCredential);

        assert!(matches!(
            test_runtime.block_on(runtime.repair(
                pending_id.clone(),
                ProviderSecret::new(String::from("second-secret")),
            )),
            ConnectionMutationOutcome::Succeeded
        ));
        let ConnectionListOutcome::Available(list) = test_runtime.block_on(runtime.list()) else {
            unreachable!("repaired connection must remain listable");
        };
        assert_eq!(list.as_slice().len(), 1);
        assert_eq!(list.as_slice()[0].id, pending_id);
        assert_eq!(list.as_slice()[0].state, ConnectionState::Ready);

        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn replacement_invalidates_only_its_persisted_discovery_rows() {
        let registry_path = registry_fixture_path();
        let cache_path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(registry_path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let first = match store.create_validated(
            NewConnectionDraft::new(
                ProviderKind::OpenAiCompatible,
                Some(String::from("First")),
                Some(String::from("http://one.invalid/v1")),
            )
            .test_unwrap()
            .with_key(yach_connections::ConnectionKey::parse("first").test_unwrap()),
            &ProviderSecret::new(String::from("first-secret")),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture first connection must be created: {outcome:?}"),
        };
        let second = match store.create_validated(
            NewConnectionDraft::new(
                ProviderKind::OpenAiCompatible,
                Some(String::from("Second")),
                Some(String::from("http://two.invalid/v1")),
            )
            .test_unwrap()
            .with_key(yach_connections::ConnectionKey::parse("second").test_unwrap()),
            &ProviderSecret::new(String::from("second-secret")),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture second connection must be created: {outcome:?}"),
        };
        let mut cache = DiscoveryCache::default();
        for connection in [&first, &second] {
            cache.update(
                connection,
                unix_timestamp_seconds(),
                None,
                vec![yach_backend::model_discovery::DiscoveredProviderModel {
                    id: format!("{}-model", connection.id.as_str()),
                    display_name: None,
                }],
            );
        }
        cache.persist(&cache_path).test_unwrap();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            metadata,
            credentials,
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            Some(cache_path.clone()),
        );
        assert!(
            lock_discovery_cache(&runtime.state.discovery_cache).invalidate(&first.id),
            "fixture must simulate disk/memory divergence"
        );

        assert!(matches!(
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.replace(
                    first.id.clone(),
                    None,
                    ProviderSecret::new(String::from("replacement-secret")),
                )),
            ConnectionReplacementOutcome::Succeeded { .. }
        ));

        let persisted = DiscoveryCache::load(&cache_path);
        assert!(
            persisted
                .models_for(&first, unix_timestamp_seconds(), CACHE_FRESHNESS_SECONDS)
                .is_none()
        );
        assert!(
            persisted
                .models_for(&second, unix_timestamp_seconds(), CACHE_FRESHNESS_SECONDS)
                .is_some()
        );
        let _ = std::fs::remove_file(registry_path);
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn replacement_stops_before_mutation_when_cache_invalidation_cannot_persist() {
        let registry_path = registry_fixture_path();
        let invalid_parent = registry_fixture_path();
        std::fs::write(&invalid_parent, b"not a directory").test_unwrap();
        let cache_path = invalid_parent.join("model-discovery.json");
        let metadata = Arc::new(JsonConnectionMetadataStore::new(registry_path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let connection = match store.create_validated(
            NewConnectionDraft::new(
                ProviderKind::OpenAiCompatible,
                Some(String::from("Fixture")),
                Some(String::from("http://fixture.invalid/v1")),
            )
            .test_unwrap(),
            &ProviderSecret::new(String::from("old-secret")),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture connection must be created: {outcome:?}"),
        };
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            metadata,
            credentials.clone(),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            Some(cache_path),
        );
        lock_discovery_cache(&runtime.state.discovery_cache).update(
            &connection,
            unix_timestamp_seconds(),
            None,
            vec![yach_backend::model_discovery::DiscoveredProviderModel {
                id: String::from("cached-model"),
                display_name: None,
            }],
        );

        assert!(matches!(
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.replace(
                    connection.id.clone(),
                    None,
                    ProviderSecret::new(String::from("replacement-secret")),
                )),
            ConnectionReplacementOutcome::Failed(_)
        ));
        assert_eq!(
            credentials
                .values
                .lock()
                .test_unwrap()
                .get(connection.id.as_str())
                .map(String::as_str),
            Some("old-secret")
        );
        let _ = std::fs::remove_file(registry_path);
        let _ = std::fs::remove_file(invalid_parent);
    }

    #[test]
    fn removal_invalidates_only_its_persisted_discovery_rows() {
        let registry_path = registry_fixture_path();
        let cache_path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(registry_path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let first = create_cached_mutation_connection(
            &store,
            "First",
            "http://one.invalid/v1",
            "first-secret",
        );
        let second = create_cached_mutation_connection(
            &store,
            "Second",
            "http://two.invalid/v1",
            "second-secret",
        );
        let mut cache = DiscoveryCache::default();
        for connection in [&first, &second] {
            cache.update(
                connection,
                unix_timestamp_seconds(),
                None,
                vec![yach_backend::model_discovery::DiscoveredProviderModel {
                    id: format!("{}-model", connection.id.as_str()),
                    display_name: None,
                }],
            );
        }

        cache.persist(&cache_path).test_unwrap();
        let runtime = CliProviderConnectionRuntime::with_stores_and_discoverer_and_cache_path(
            metadata,
            credentials,
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            Some(cache_path.clone()),
        );

        assert!(matches!(
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.remove(first.id.clone())),
            ConnectionMutationOutcome::Succeeded
        ));

        let persisted = DiscoveryCache::load(&cache_path);
        assert!(
            persisted
                .models_for(&first, unix_timestamp_seconds(), CACHE_FRESHNESS_SECONDS)
                .is_none()
        );
        assert!(
            persisted
                .models_for(&second, unix_timestamp_seconds(), CACHE_FRESHNESS_SECONDS)
                .is_some()
        );
        let _ = std::fs::remove_file(registry_path);
        let _ = std::fs::remove_file(cache_path);
    }

    #[test]
    fn local_compatible_models_validation_sends_bearer_and_redacts_server_body() {
        let (base_url, received_expected_request) =
            local_models_fixture("/models", "authorization: Bearer fixture-bearer-sentinel");
        let metadata = Arc::new(CountingMetadata::default());
        let runtime = CliProviderConnectionRuntime::with_stores(
            metadata.clone(),
            Arc::new(CountingCredentials::default()),
            super::super::model_layers_fixture(),
            None,
        );
        let outcome = tokio::runtime::Runtime::new().test_unwrap().block_on(
            runtime.create(
                NewConnectionDraft::new(
                    ProviderKind::OpenAiCompatible,
                    Some(String::from("fixture")),
                    Some(base_url),
                )
                .test_unwrap(),
                ProviderSecret::new(String::from("fixture-bearer-sentinel")),
            ),
        );
        assert!(
            matches!(
                outcome,
                ConnectionMutationOutcome::Failed(ConnectionRuntimeFailure::Network)
            ),
            "unexpected validation outcome: {outcome:?}"
        );
        assert!(received_expected_request.recv().test_unwrap());
        assert!(!format!("{outcome:?}").contains("fixture-server-body-sentinel"));
        assert_eq!(metadata.loads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn replacement_blocks_old_generation_and_refreshes_fresh_rows() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let connection = match ProviderConnectionStore::new(metadata.clone(), credentials.clone())
            .create_validated(
                NewConnectionDraft::new(
                    ProviderKind::OpenAiCompatible,
                    Some(String::from("Old")),
                    Some(String::from("http://fixture.invalid/v1")),
                )
                .test_unwrap(),
                &ProviderSecret::new(String::from("old-key")),
            ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture connection must be created: {outcome:?}"),
        };
        let runtime = mutable_runtime(metadata, credentials);
        let generation = runtime.state.cache.lock().test_unwrap().generation;
        {
            let mut cache = runtime.state.cache.lock().test_unwrap();
            cache.snapshot = Some(vec![fixture_entry("old-key-row", "old")].into());
        }
        let result = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.replace(
                connection.id.clone(),
                Some(String::from("active-model")),
                ProviderSecret::new(String::from("fresh-key")),
            ));
        let ConnectionReplacementOutcome::Succeeded {
            candidate: Some(candidate),
        } = result
        else {
            unreachable!("fixture replacement should produce an active candidate");
        };
        assert!(
            candidate.catalog_models.is_empty(),
            "a replacement candidate must not retain the invalidated snapshot"
        );
        assert!(!publish_snapshot(
            &runtime.state,
            generation,
            0,
            vec![fixture_entry("old-key-row", "old")].into(),
        ));
        let ModelDiscoveryOutcome::Available(rows) = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal))
        else {
            unreachable!("same runtime refreshes after replacement");
        };
        assert_eq!(
            rows[0].info.connection_id.as_deref(),
            Some(connection.id.as_str())
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rename_blocks_old_label_generation_and_refreshes_new_label() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let connection = match ProviderConnectionStore::new(metadata.clone(), credentials.clone())
            .create_validated(
                NewConnectionDraft::new(
                    ProviderKind::OpenAiCompatible,
                    Some(String::from("Old")),
                    Some(String::from("http://fixture.invalid/v1")),
                )
                .test_unwrap(),
                &ProviderSecret::new(String::from("key")),
            ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture connection must be created: {outcome:?}"),
        };
        let runtime = mutable_runtime(metadata, credentials);
        let generation = runtime.state.cache.lock().test_unwrap().generation;
        assert!(matches!(
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.rename(connection.id.clone(), Some(String::from("New")))),
            ConnectionMutationOutcome::Renamed {
                id,
                display: Some(display),
            } if id == connection.id && display == "New"
        ));
        assert!(!publish_snapshot(
            &runtime.state,
            generation,
            0,
            vec![fixture_entry("old-label-row", "Old")].into(),
        ));
        let ModelDiscoveryOutcome::Available(rows) = tokio::runtime::Runtime::new()
            .test_unwrap()
            .block_on(runtime.refresh_models(None, RefreshMode::Normal))
        else {
            unreachable!("same runtime refreshes after rename");
        };
        assert_eq!(rows[0].info.connection_display.as_deref(), Some("New"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn create_repair_and_remove_invalidate_and_refresh_on_the_same_runtime() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let runtime = mutable_runtime(metadata.clone(), credentials.clone());
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();

        let create_generation = runtime.state.cache.lock().test_unwrap().generation;
        assert!(matches!(
            test_runtime.block_on(
                runtime.create(
                    NewConnectionDraft::new(
                        ProviderKind::OpenAiCompatible,
                        Some(String::from("Fixture")),
                        Some(String::from("http://fixture.invalid/v1")),
                    )
                    .test_unwrap(),
                    ProviderSecret::new(String::from("create-key")),
                )
            ),
            ConnectionMutationOutcome::Succeeded
        ));
        assert!(!publish_snapshot(
            &runtime.state,
            create_generation,
            0,
            vec![fixture_entry("stale-create", "Fixture")].into(),
        ));
        assert!(matches!(
            test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Normal)),
            ModelDiscoveryOutcome::Available(rows) if rows.len() == 1
        ));
        let repair_connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Repair")),
            None,
            ConnectionState::PendingCredential,
        )
        .test_unwrap();
        metadata
            .lock_connection(&repair_connection.id)
            .test_unwrap()
            .create_pending(repair_connection.clone())
            .test_unwrap();

        let repair_generation = runtime.state.cache.lock().test_unwrap().generation;
        let repair = test_runtime.block_on(runtime.repair(
            repair_connection.id.clone(),
            ProviderSecret::new(String::from("repair-key")),
        ));
        assert!(
            matches!(repair, ConnectionMutationOutcome::Succeeded),
            "repair result: {repair:?}"
        );
        assert!(!publish_snapshot(
            &runtime.state,
            repair_generation,
            0,
            vec![fixture_entry("stale-repair", "Fixture")].into(),
        ));
        assert!(matches!(
            test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Normal)),
            ModelDiscoveryOutcome::Available(rows) if rows.len() == 2
        ));

        let remove_generation = runtime.state.cache.lock().test_unwrap().generation;
        assert!(matches!(
            test_runtime.block_on(runtime.remove(repair_connection.id)),
            ConnectionMutationOutcome::Succeeded
        ));
        assert!(!publish_snapshot(
            &runtime.state,
            remove_generation,
            0,
            vec![fixture_entry("stale-remove", "Fixture")].into(),
        ));
        assert!(matches!(
            test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Normal)),
            ModelDiscoveryOutcome::Available(rows) if rows.len() == 1
        ));
        let _ = std::fs::remove_file(path);
    }

    fn migration_runtime(
        records: Vec<ProviderConnection>,
        config: yach_backend::UserConfigStore,
    ) -> CliProviderConnectionRuntime {
        let mut runtime = CliProviderConnectionRuntime::with_stores_and_discoverer(
            Arc::new(FixedMetadata { records }),
            Arc::new(ReadyCredentials),
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| Box::pin(async { unreachable!("migration does not discover models") })),
        );
        runtime.state.user_config = Some(config);
        runtime
    }

    fn migration_home(label: &str) -> (PathBuf, yach_backend::UserConfigStore) {
        let home = registry_fixture_path().with_extension(format!("{label}-home"));
        let yach = home.join(".yach");
        std::fs::create_dir_all(&yach).test_unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).test_unwrap();
            std::fs::set_permissions(&yach, std::fs::Permissions::from_mode(0o700)).test_unwrap();
        }
        let config = yach_backend::UserConfigStore::in_home(&home);
        (home, config)
    }

    fn write_legacy_selection(
        config: &yach_backend::UserConfigStore,
        connection_id: &ConnectionId,
        model: &str,
    ) {
        let path = config.legacy_active_model_path();
        let document = format!(
            r#"{{"schema":"yach.active-model.v1","connection_id":"{}","model_id":"{model}"}}"#,
            connection_id.as_str()
        );
        std::fs::write(&path, document).test_unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).test_unwrap();
        }
    }

    #[test]
    fn legacy_active_model_migrates_once_to_typed_default() {
        let (home, config) = migration_home("valid-migration");
        let mut connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Work")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        connection.key = Some(yach_connections::ConnectionKey::parse("work").test_unwrap());
        write_legacy_selection(&config, &connection.id, "gpt-5");
        let runtime = migration_runtime(vec![connection.clone()], config.clone());

        let migrated = runtime.configured_default_selection().test_unwrap();
        assert!(migrated.as_ref().is_some_and(|target| {
            target.connection_id == connection.id
                && target
                    .connection_key
                    .as_ref()
                    .map(yach_connections::ConnectionKey::as_str)
                    == Some("work")
                && target.model == "gpt-5"
        }));
        assert!(!config.legacy_active_model_path().exists());
        assert_eq!(
            config.load().test_unwrap().model_default,
            Some(yach_backend::UserModelDefault {
                provider: String::from("openai"),
                model: String::from("gpt-5"),
                connection: Some(yach_connections::ConnectionKey::parse("work").test_unwrap()),
            })
        );
        assert_eq!(
            runtime.configured_default_selection().test_unwrap(),
            migrated
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn existing_toml_default_is_authoritative_and_removes_legacy_file() {
        let (home, config) = migration_home("authoritative-config");
        let key = yach_connections::ConnectionKey::parse("work").test_unwrap();
        let mut connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Work")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        connection.key = Some(key.clone());
        config
            .persist_model_default(&yach_backend::UserModelDefault {
                provider: String::from("openai"),
                model: String::from("configured-model"),
                connection: Some(key),
            })
            .test_unwrap();
        write_legacy_selection(&config, &connection.id, "legacy-model");
        let runtime = migration_runtime(vec![connection], config.clone());

        let selected = runtime.configured_default_selection().test_unwrap();
        assert!(selected.is_some_and(|target| target.model == "configured-model"));
        assert!(!config.legacy_active_model_path().exists());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn malformed_toml_blocks_migration_and_preserves_legacy_file() {
        let (home, config) = migration_home("malformed-config");
        let connection = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Work")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        std::fs::write(config.path(), "[model.default]\nprovider = 7\n").test_unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(config.path(), std::fs::Permissions::from_mode(0o600))
                .test_unwrap();
        }
        write_legacy_selection(&config, &connection.id, "legacy-model");
        let runtime = migration_runtime(vec![connection], config.clone());

        assert_eq!(
            runtime.configured_default_selection(),
            Err(yach_backend::ModelTargetResolutionFailure::InvalidConfig)
        );
        assert!(config.legacy_active_model_path().exists());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn ambiguous_legacy_target_stays_intact_without_a_default() {
        let (home, config) = migration_home("ambiguous-migration");
        let first = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("First")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        let second = ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAi,
            Some(String::from("Second")),
            None,
            ConnectionState::Ready,
        )
        .test_unwrap();
        write_legacy_selection(&config, &first.id, "gpt-5");
        let runtime = migration_runtime(vec![first, second], config.clone());

        assert_eq!(
            runtime.configured_default_selection(),
            Err(yach_backend::ModelTargetResolutionFailure::ConnectionKeyRequired)
        );
        assert!(config.legacy_active_model_path().exists());
        assert!(config.load().test_unwrap().model_default.is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn stale_legacy_target_stays_intact_without_a_default() {
        let (home, config) = migration_home("stale-migration");
        write_legacy_selection(&config, &ConnectionId::new_stored(), "gpt-5");
        let runtime = migration_runtime(Vec::new(), config.clone());

        assert_eq!(
            runtime.configured_default_selection(),
            Err(yach_backend::ModelTargetResolutionFailure::ConnectionMissing)
        );
        assert!(config.legacy_active_model_path().exists());
        assert!(config.load().test_unwrap().model_default.is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn registry_has_stored_connections_only_when_a_record_persists() {
        let path = registry_fixture_path();
        let metadata = JsonConnectionMetadataStore::new(path.clone());
        assert!(!registry_has_stored_connections(&metadata));

        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(
            Arc::new(JsonConnectionMetadataStore::new(path.clone())),
            credentials,
        );
        let outcome = store.create_validated(
            NewConnectionDraft::new(ProviderKind::OpenAi, Some(String::from("Stored")), None)
                .test_unwrap(),
            &ProviderSecret::new(String::from("stored-secret")),
        );
        assert!(matches!(outcome, CreateConnectionOutcome::Created(_)));

        assert!(registry_has_stored_connections(&metadata));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn credentials_are_read_once_per_connection_across_lists_refreshes_and_activation() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let connection = match store.create_validated(
            NewConnectionDraft::new(ProviderKind::OpenAi, Some(String::from("Cached")), None)
                .test_unwrap(),
            &ProviderSecret::new(String::from("cached-secret")),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture connection must be created: {outcome:?}"),
        };
        let runtime = mutable_runtime(metadata, credentials.clone());
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();

        for _ in 0..2 {
            assert!(matches!(
                test_runtime.block_on(runtime.list()),
                ConnectionListOutcome::Available(_)
            ));
        }
        assert!(matches!(
            test_runtime.block_on(runtime.refresh_models(None, RefreshMode::Normal)),
            ModelDiscoveryOutcome::Available(_)
        ));
        assert!(matches!(
            test_runtime
                .block_on(runtime.activate(connection.id.clone(), String::from("fresh-model"))),
            ProviderActivationOutcome::Activated(_)
        ));

        assert_eq!(credentials.gets.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_successful_mutation_invalidates_cached_credentials() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let outcome = store.create_validated(
            NewConnectionDraft::new(ProviderKind::OpenAi, Some(String::from("First")), None)
                .test_unwrap()
                .with_key(yach_connections::ConnectionKey::parse("first").test_unwrap()),
            &ProviderSecret::new(String::from("first-secret")),
        );
        assert!(matches!(outcome, CreateConnectionOutcome::Created(_)));
        let runtime = mutable_runtime(metadata, credentials.clone());
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();

        assert!(matches!(
            test_runtime.block_on(runtime.list()),
            ConnectionListOutcome::Available(_)
        ));
        assert_eq!(credentials.gets.load(Ordering::SeqCst), 1);

        let draft =
            NewConnectionDraft::new(ProviderKind::OpenAi, Some(String::from("Second")), None)
                .test_unwrap()
                .with_key(yach_connections::ConnectionKey::parse("second").test_unwrap());
        assert!(matches!(
            test_runtime.block_on(
                runtime.create(draft, ProviderSecret::new(String::from("second-secret")))
            ),
            ConnectionMutationOutcome::Succeeded
        ));

        assert!(matches!(
            test_runtime.block_on(runtime.list()),
            ConnectionListOutcome::Available(_)
        ));
        assert_eq!(credentials.gets.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_missing_credential_downgrade_is_cached_across_lists() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let connection = match store.create_validated(
            NewConnectionDraft::new(ProviderKind::OpenAi, Some(String::from("Missing")), None)
                .test_unwrap(),
            &ProviderSecret::new(String::from("removed-secret")),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture connection must be created: {outcome:?}"),
        };
        credentials.remove(&connection.id).test_unwrap();
        let runtime = mutable_runtime(metadata, credentials.clone());
        let test_runtime = tokio::runtime::Runtime::new().test_unwrap();

        for _ in 0..2 {
            let ConnectionListOutcome::Available(list) = test_runtime.block_on(runtime.list())
            else {
                unreachable!("fixture registry should list");
            };
            assert!(matches!(
                list.as_slice()[0].state,
                ConnectionState::PendingCredential
            ));
        }

        assert_eq!(credentials.gets.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn repair_replaces_missing_credential_for_ready_connection() {
        let path = registry_fixture_path();
        let metadata = Arc::new(JsonConnectionMetadataStore::new(path.clone()));
        let credentials = Arc::new(MutableCredentials::default());
        let store = ProviderConnectionStore::new(metadata.clone(), credentials.clone());
        let connection = match store.create_validated(
            NewConnectionDraft::new(ProviderKind::OpenAi, Some(String::from("Ready")), None)
                .test_unwrap(),
            &ProviderSecret::new(String::from("old-secret")),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture ready connection must be created: {outcome:?}"),
        };
        credentials.remove(&connection.id).test_unwrap();
        let runtime = mutable_runtime(metadata, credentials.clone());

        assert!(matches!(
            tokio::runtime::Runtime::new()
                .test_unwrap()
                .block_on(runtime.repair(
                    connection.id.clone(),
                    ProviderSecret::new(String::from("replacement-secret")),
                )),
            ConnectionMutationOutcome::Succeeded
        ));
        assert!(credentials.get(&connection.id).test_unwrap().is_some());
        let _ = std::fs::remove_file(path);
    }
    fn fixture_entry(id: &str, connection: &str) -> CatalogModelEntry {
        CatalogModelEntry {
            info: yach_proto::ModelInfo {
                id: String::from(id),
                name: String::from(id),
                provider: String::from("openai"),
                connection_id: Some(String::from(connection)),
                connection_display: Some(String::from(connection)),
            },
            curated: true,
            context_window: 1,
            context_window_assumed: false,
            responses_compact: None,
            output_budget: 1,
            max_tokens_param: MaxTokensParam::MaxTokens,
        }
    }
    #[derive(Default)]
    struct MutableCredentials {
        values: Mutex<std::collections::BTreeMap<String, String>>,
        failing_puts: AtomicUsize,
        gets: AtomicUsize,
    }

    impl MutableCredentials {
        fn fail_next_put(&self) {
            self.failing_puts.store(1, Ordering::SeqCst);
        }
    }

    impl CredentialStore for MutableCredentials {
        fn put(&self, id: &ConnectionId, secret: &ProviderSecret) -> Result<(), CredentialError> {
            if self
                .failing_puts
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(CredentialError::Unavailable);
            }
            self.values
                .lock()
                .test_unwrap()
                .insert(id.as_str().to_owned(), secret.with_exposed(str::to_owned));
            Ok(())
        }
        fn get(&self, id: &ConnectionId) -> Result<Option<ProviderSecret>, CredentialError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .values
                .lock()
                .test_unwrap()
                .get(id.as_str())
                .cloned()
                .map(ProviderSecret::new))
        }

        fn remove(&self, id: &ConnectionId) -> Result<(), CredentialError> {
            self.values.lock().test_unwrap().remove(id.as_str());
            Ok(())
        }
    }

    fn mutable_runtime(
        metadata: Arc<JsonConnectionMetadataStore>,
        credentials: Arc<MutableCredentials>,
    ) -> CliProviderConnectionRuntime {
        CliProviderConnectionRuntime::with_stores_and_discoverer(
            metadata,
            credentials,
            super::super::model_layers_fixture(),
            None,
            Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![
                        yach_backend::model_discovery::DiscoveredProviderModel {
                            id: String::from("fresh-model"),
                            display_name: None,
                        },
                    ])
                })
            }),
        )
    }

    fn local_provider_request_fixture(
        expected_requests: usize,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").test_unwrap();
        let address = listener.local_addr().test_unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().test_unwrap();
                let mut bytes = [0; 16_384];
                let count = stream.read(&mut bytes).test_unwrap();
                sender
                    .send(String::from_utf8_lossy(&bytes[..count]).into_owned())
                    .test_unwrap();
                stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").test_unwrap();
            }
        });
        (format!("http://{address}/v1"), receiver)
    }

    fn registry_fixture_path() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "yach-runtime-fixture-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst),
        ))
    }

    fn create_cached_mutation_connection(
        store: &ProviderConnectionStore,
        label: &str,
        endpoint: &str,
        secret: &str,
    ) -> ProviderConnection {
        let key = label.to_ascii_lowercase();
        match store.create_validated(
            NewConnectionDraft::new(
                ProviderKind::OpenAiCompatible,
                Some(String::from(label)),
                Some(String::from(endpoint)),
            )
            .test_unwrap()
            .with_key(yach_connections::ConnectionKey::parse(&key).test_unwrap()),
            &ProviderSecret::new(String::from(secret)),
        ) {
            CreateConnectionOutcome::Created(connection) => connection,
            outcome => unreachable!("fixture connection must be created: {outcome:?}"),
        }
    }

    fn ready_compatible(label: &str, base_url: &str) -> ProviderConnection {
        ProviderConnection::stored(
            ConnectionId::new_stored(),
            ProviderKind::OpenAiCompatible,
            Some(String::from(label)),
            Some(String::from(base_url)),
            ConnectionState::Ready,
        )
        .test_unwrap()
    }

    struct ReadyCredentials;

    fn local_models_fixture(
        expected_path: &'static str,
        expected_authorization: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<bool>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").test_unwrap();
        let address = listener.local_addr().test_unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().test_unwrap();
            let mut bytes = [0; 4096];
            let count = stream.read(&mut bytes).test_unwrap();
            let request = String::from_utf8_lossy(&bytes[..count]);
            let matches = request
                .lines()
                .next()
                .is_some_and(|line| line == format!("GET {expected_path} HTTP/1.1"))
                && request.lines().any(|line| line == expected_authorization);
            sender.send(matches).test_unwrap();
            stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 28\r\nConnection: close\r\n\r\nfixture-server-body-sentinel").test_unwrap();
        });
        (format!("http://{address}"), receiver)
    }
    impl CredentialStore for ReadyCredentials {
        fn put(&self, _: &ConnectionId, _: &ProviderSecret) -> Result<(), CredentialError> {
            Ok(())
        }

        fn get(&self, _: &ConnectionId) -> Result<Option<ProviderSecret>, CredentialError> {
            Ok(Some(ProviderSecret::new(String::from("fixture-secret"))))
        }

        fn remove(&self, _: &ConnectionId) -> Result<(), CredentialError> {
            Ok(())
        }
    }

    impl ConnectionMetadataStore for FixedMetadata {
        fn load(&self) -> Result<Vec<ProviderConnection>, yach_connections::RegistryError> {
            Ok(self.records.clone())
        }

        fn lock_connection(
            &self,
            _: &ConnectionId,
        ) -> Result<
            Box<dyn yach_connections::LockedConnectionMetadata>,
            yach_connections::RegistryError,
        > {
            unreachable!("list does not mutate metadata")
        }
    }

    #[derive(Default)]
    struct CountingMetadata {
        loads: AtomicUsize,
    }

    impl ConnectionMetadataStore for CountingMetadata {
        fn load(&self) -> Result<Vec<ProviderConnection>, yach_connections::RegistryError> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }

        fn lock_connection(
            &self,
            _: &ConnectionId,
        ) -> Result<
            Box<dyn yach_connections::LockedConnectionMetadata>,
            yach_connections::RegistryError,
        > {
            unreachable!("inert constructor must not lock metadata")
        }
    }

    #[derive(Default)]
    struct CountingCredentials {
        gets: AtomicUsize,
    }

    impl CredentialStore for CountingCredentials {
        fn put(&self, _: &ConnectionId, _: &ProviderSecret) -> Result<(), CredentialError> {
            unreachable!("inert constructor must not store credentials")
        }

        fn get(&self, _: &ConnectionId) -> Result<Option<ProviderSecret>, CredentialError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        fn remove(&self, _: &ConnectionId) -> Result<(), CredentialError> {
            unreachable!("inert constructor must not remove credentials")
        }
    }
}
