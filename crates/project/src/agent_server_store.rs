use std::{
    any::Any,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use fs::{Fs, RemoveOptions};
use github_releases::{AssetKind, ServerAsset};
use gpui::{
    AppContext as _, AsyncApp, Context, Entity, EventEmitter, SharedString, Subscription, Task,
    TaskExt,
};
use http_client::HttpClient;
use itertools::Itertools as _;
use managed_resources::ManagedResourceStore;
use percent_encoding::percent_decode_str;
use remote::RemoteClient;
use rpc::{AnyProtoClient, TypedEnvelope, proto};
use schemars::JsonSchema;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use settings::{
    AgentConfigOptionValue, RegisterSetting, Settings as _, SettingsStore, update_settings_file,
};
use url::Url;
use util::{ResultExt as _, debug_panic};

use crate::ProjectEnvironment;
use crate::agent_registry_store::{
    AgentRegistryStore, RegistryAgent, RegistryBinaryAgent, RegistryNpxAgent,
    RegistryNpxPackageUpdated, RegistryTargetConfig,
};
pub use crate::registry_archive::InstallationLease as AgentInstallationLease;
use crate::registry_archive::{self, ArchiveSpec, InstalledArchive, sanitize_path_component};
pub use crate::registry_npm::split_npm_package_spec;
use crate::registry_npm::{self, NpmPackageSpec};
use crate::worktree_store::WorktreeStore;

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema)]
pub struct AgentServerCommand {
    #[serde(rename = "command")]
    pub path: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    pub env: Option<HashMap<String, String>>,
}

impl std::fmt::Debug for AgentServerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let filtered_env = self.env.as_ref().map(|env| {
            env.iter()
                .map(|(k, v)| {
                    (
                        k,
                        if util::redact::should_redact(k) {
                            "[REDACTED]"
                        } else {
                            v
                        },
                    )
                })
                .collect::<Vec<_>>()
        });

        f.debug_struct("AgentServerCommand")
            .field("path", &self.path)
            .field("args", &self.args)
            .field("env", &filtered_env)
            .finish()
    }
}

#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct AgentId(pub SharedString);

impl AgentId {
    pub fn new(id: impl Into<SharedString>) -> Self {
        AgentId(id.into())
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&'static str> for AgentId {
    fn from(value: &'static str) -> Self {
        AgentId(value.into())
    }
}

impl From<AgentId> for SharedString {
    fn from(value: AgentId) -> Self {
        value.0
    }
}

impl AsRef<str> for AgentId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for AgentId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExternalAgentSource {
    #[default]
    Custom,
    Registry,
}

/// An [`AgentServerCommand`] together with the lease on the installation it runs from.
#[derive(Clone, Debug)]
pub struct ResolvedAgentServerCommand {
    pub command: AgentServerCommand,
    /// Must be held for as long as the agent launched with `command` is running.
    pub installation_lease: Option<AgentInstallationLease>,
}

impl ResolvedAgentServerCommand {
    /// For a command that doesn't run from an installation that Zed removes.
    pub fn without_installation_lease(command: AgentServerCommand) -> Self {
        Self {
            command,
            installation_lease: None,
        }
    }
}

pub trait ExternalAgentServer {
    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>>;

    fn version(&self) -> Option<&SharedString> {
        None
    }

    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        None
    }

    fn set_new_version_available_tx(&mut self, _tx: watch::Sender<Option<String>>) {}

    fn take_loading_status_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        None
    }

    fn set_loading_status_tx(&mut self, _tx: watch::Sender<Option<String>>) {}

    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

enum AgentServerStoreState {
    Local {
        managed_resources: Entity<ManagedResourceStore>,
        fs: Arc<dyn Fs>,
        project_environment: Entity<ProjectEnvironment>,
        downstream_client: Option<(u64, AnyProtoClient)>,
        settings: Option<AllAgentServersSettings>,
        http_client: Arc<dyn HttpClient>,
        _subscriptions: Vec<Subscription>,
    },
    Remote {
        project_id: u64,
        upstream_client: Entity<RemoteClient>,
        worktree_store: Entity<WorktreeStore>,
    },
    Collab,
}

pub struct ExternalAgentEntry {
    server: Box<dyn ExternalAgentServer>,
    icon: Option<SharedString>,
    display_name: Option<SharedString>,
    pub source: ExternalAgentSource,
}

impl ExternalAgentEntry {
    pub fn new(
        server: Box<dyn ExternalAgentServer>,
        source: ExternalAgentSource,
        icon: Option<SharedString>,
        display_name: Option<SharedString>,
    ) -> Self {
        Self {
            server,
            icon,
            display_name,
            source,
        }
    }
}

pub struct AgentServerStore {
    state: AgentServerStoreState,
    pub external_agents: HashMap<AgentId, ExternalAgentEntry>,
    // A remote client launches agents itself, so this store never learns when they exit
    // and keeps the lease of every version it resolved for one.
    remote_client_installation_leases: HashMap<Arc<Path>, AgentInstallationLease>,
}

pub struct AgentServersUpdated;

impl EventEmitter<AgentServersUpdated> for AgentServerStore {}

static EXTENSION_TO_REGISTRY_IDS: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| {
        HashMap::from_iter([
            ("opencode", "opencode"),
            ("mistral-vibe", "mistral-vibe"),
            ("auggie", "auggie"),
            ("stakpak", "stakpak"),
            ("codebuddy", "codebuddy-code"),
            ("autohand-acp", "autohand"),
            ("corust-agent", "corust-agent"),
            ("factory-droid", "factory-droid"),
            // Unmaintained
            // ("qqcode", ""),
        ])
    });

impl AgentServerStore {
    pub fn migrate_agent_server_from_extensions(
        &mut self,
        id: Arc<str>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) {
        let Some(registry_id) = EXTENSION_TO_REGISTRY_IDS.get(id.as_ref()) else {
            return;
        };

        update_settings_file(fs, cx, move |settings, _| {
            let agent_servers = settings.agent_servers.get_or_insert_default();
            // Take the old settings
            let settings = agent_servers.remove(id.as_ref());
            // If they had both installed, just remove the extension settings, leave theirregistry settings alone
            if agent_servers.contains_key(*registry_id) {
                return;
            }
            // Insert the old settings, or write new ones so it is "installed" via the registry
            agent_servers.insert(
                registry_id.to_string(),
                settings.unwrap_or_else(|| settings::CustomAgentServerSettings::Registry {
                    package_version: None,
                    auto_update: None,
                    default_mode: None,
                    env: Default::default(),
                    default_config_options: HashMap::default(),
                    favorite_config_option_values: HashMap::default(),
                }),
            );
        });
    }

    pub fn agent_icon(&self, id: &AgentId) -> Option<SharedString> {
        self.external_agents
            .get(id)
            .and_then(|entry| entry.icon.clone())
    }

    pub fn agent_source(&self, name: &AgentId) -> Option<ExternalAgentSource> {
        self.external_agents.get(name).map(|entry| entry.source)
    }
}

impl AgentServerStore {
    pub fn agent_display_name(&self, name: &AgentId) -> Option<SharedString> {
        self.external_agents
            .get(name)
            .and_then(|entry| entry.display_name.clone())
    }

    pub fn init_remote(session: &AnyProtoClient) {
        session.add_entity_message_handler(Self::handle_external_agents_updated);
        session.add_entity_message_handler(Self::handle_loading_status_updated);
        session.add_entity_message_handler(Self::handle_new_version_available);
    }

    pub fn init_headless(session: &AnyProtoClient) {
        session.add_entity_request_handler(Self::handle_get_agent_server_command);
    }

    fn agent_servers_settings_changed(&mut self, cx: &mut Context<Self>) {
        let AgentServerStoreState::Local {
            settings: old_settings,
            ..
        } = &mut self.state
        else {
            debug_panic!(
                "should not be subscribed to agent server settings changes in non-local project"
            );
            return;
        };

        let new_settings = cx
            .global::<SettingsStore>()
            .get::<AllAgentServersSettings>(None)
            .clone();
        if Some(&new_settings) == old_settings.as_ref() {
            return;
        }

        self.reregister_agents(cx);
    }

    fn reregister_agents(&mut self, cx: &mut Context<Self>) {
        let AgentServerStoreState::Local {
            managed_resources,
            fs,
            project_environment,
            downstream_client,
            settings: old_settings,
            http_client,
            ..
        } = &mut self.state
        else {
            debug_panic!("Non-local projects should never attempt to reregister. This is a bug!");

            return;
        };

        let new_settings = cx
            .global::<SettingsStore>()
            .get::<AllAgentServersSettings>(None)
            .clone();

        // If we don't have agents from the registry loaded yet, trigger a
        // refresh, which will cause this function to be called again
        let registry_store = AgentRegistryStore::try_global(cx);
        if new_settings.has_registry_agents()
            && let Some(registry) = registry_store.as_ref()
        {
            registry.update(cx, |registry, cx| registry.refresh_if_stale(cx));
        }

        let registry_agents_by_id = registry_store
            .as_ref()
            .map(|store| {
                store
                    .read(cx)
                    .agents()
                    .iter()
                    .cloned()
                    .map(|agent| (agent.id().to_string(), agent))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();

        // Drain the existing versioned agents, extracting reconnect state
        // from any active connection so we can preserve it or trigger a
        // reconnect when the version changes.
        let mut old_versioned_agents: HashMap<
            AgentId,
            (
                SharedString,
                Option<watch::Sender<Option<String>>>,
                Option<watch::Sender<Option<String>>>,
            ),
        > = HashMap::default();
        for (name, mut entry) in self.external_agents.drain() {
            if let Some(version) = entry.server.version().cloned() {
                let new_version_available_tx = entry.server.take_new_version_available_tx();
                let loading_status_tx = entry.server.take_loading_status_tx();
                if new_version_available_tx.is_some() || loading_status_tx.is_some() {
                    old_versioned_agents
                        .insert(name, (version, new_version_available_tx, loading_status_tx));
                }
            }
        }

        for (name, settings) in new_settings.iter() {
            match settings {
                CustomAgentServerSettings::Custom { command, .. } => {
                    let agent_name = AgentId(name.clone().into());
                    self.external_agents.insert(
                        agent_name,
                        ExternalAgentEntry::new(
                            Box::new(LocalCustomAgent {
                                command: command.clone(),
                                project_environment: project_environment.clone(),
                            }) as Box<dyn ExternalAgentServer>,
                            ExternalAgentSource::Custom,
                            None,
                            None,
                        ),
                    );
                }
                CustomAgentServerSettings::Registry { env, .. } => {
                    let Some(agent) = registry_agents_by_id.get(name) else {
                        if registry_store.is_some() {
                            log::debug!("Registry agent '{}' not found in ACP registry", name);
                        }
                        continue;
                    };

                    let agent_name = AgentId(name.clone().into());
                    match agent {
                        RegistryAgent::Binary(agent) => {
                            if !agent.supports_current_platform {
                                log::warn!(
                                    "Registry agent '{}' has no compatible binary for this platform",
                                    name
                                );
                                continue;
                            }

                            self.external_agents.insert(
                                agent_name,
                                ExternalAgentEntry::new(
                                    Box::new(LocalRegistryArchiveAgent {
                                        fs: fs.clone(),
                                        http_client: http_client.clone(),
                                        managed_resources: managed_resources.clone(),
                                        registry_id: Arc::from(name.as_str()),
                                        project_environment: project_environment.clone(),
                                        installation_dir: registry_archive_dir(name),
                                        version: agent.metadata.version.clone(),
                                        auto_update: settings.should_auto_update(),
                                        targets: agent.targets.clone(),
                                        env: env.clone(),
                                        new_version_available_tx: None,
                                        loading_status_tx: None,
                                    })
                                        as Box<dyn ExternalAgentServer>,
                                    ExternalAgentSource::Registry,
                                    agent.metadata.icon_path.clone(),
                                    Some(agent.metadata.name.clone()),
                                ),
                            );
                        }
                        RegistryAgent::Npx(agent) => {
                            self.external_agents.insert(
                                agent_name,
                                ExternalAgentEntry::new(
                                    Box::new(LocalRegistryNpxAgent {
                                        fs: fs.clone(),
                                        managed_resources: managed_resources.clone(),
                                        project_environment: project_environment.clone(),
                                        registry_id: Arc::from(name.as_str()),
                                        version: agent.metadata.version.clone(),
                                        package: agent.package.clone(),
                                        args: agent.args.clone(),
                                        distribution_env: agent.env.clone(),
                                        settings_env: env.clone(),
                                        new_version_available_tx: None,
                                    })
                                        as Box<dyn ExternalAgentServer>,
                                    ExternalAgentSource::Registry,
                                    agent.metadata.icon_path.clone(),
                                    Some(agent.metadata.name.clone()),
                                ),
                            );
                        }
                    }
                }
            }
        }

        // For each rebuilt versioned agent, compare the version. If it
        // changed, notify the active connection to reconnect. Otherwise,
        // transfer the channel to the new entry so future updates can use it.
        for (name, entry) in &mut self.external_agents {
            let Some((old_version, new_version_available_tx, loading_status_tx)) =
                old_versioned_agents.remove(name)
            else {
                continue;
            };
            let Some(new_version) = entry.server.version() else {
                continue;
            };

            if new_version != &old_version
                && new_settings
                    .get(name.as_ref())
                    .is_some_and(CustomAgentServerSettings::should_auto_update)
            {
                if let Some(mut tx) = new_version_available_tx {
                    tx.send(Some(new_version.to_string())).ok();
                }
            } else {
                if let Some(tx) = new_version_available_tx {
                    entry.server.set_new_version_available_tx(tx);
                }
                if let Some(tx) = loading_status_tx {
                    entry.server.set_loading_status_tx(tx);
                }
            }
        }

        *old_settings = Some(new_settings);

        if let Some((project_id, downstream_client)) = downstream_client {
            downstream_client
                .send(proto::ExternalAgentsUpdated {
                    project_id: *project_id,
                    names: self
                        .external_agents
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                })
                .log_err();
        }
        cx.emit(AgentServersUpdated);
    }

    pub fn prepare_login_command(
        &self,
        mut login: task::SpawnInTerminal,
        cx: &mut Context<Self>,
    ) -> Task<Result<task::SpawnInTerminal>> {
        if login.command.as_deref() != Some("node") {
            return Task::ready(Ok(login));
        }
        let AgentServerStoreState::Local {
            managed_resources: resources,
            ..
        } = &self.state
        else {
            return Task::ready(Ok(login));
        };
        let resources = resources.clone();
        cx.spawn(async move |this, cx| {
            let path = ManagedResourceStore::execute::<node_runtime::Npm, _>(
                &resources,
                "node".into(),
                node_runtime::NodeBinaryPath,
                managed_resources::ResourceExecutionBill {
                    root: managed_resources::ExecutionBillRoot::AgentServer {
                        name: "Agent login".into(),
                    },
                    reasoning: vec!["Run the agent's terminal login command".into()],
                    source: Some(this.entity_id()),
                },
                cx,
            )
            .await??;
            login.command = Some(path.to_string_lossy().into_owned());
            Ok(login)
        })
    }

    pub fn registry_package_info(
        &self,
        agent_id: String,
        package: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<node_runtime::PackageInfo>> {
        let AgentServerStoreState::Local {
            managed_resources, ..
        } = &self.state
        else {
            return Task::ready(Err(anyhow!(
                "Package manager is unavailable in this workspace"
            )));
        };
        let managed_resources = managed_resources.clone();
        let source = cx.entity_id();
        cx.spawn(async move |_, cx| {
            ManagedResourceStore::execute::<node_runtime::Npm, _>(
                &managed_resources,
                "node".into(),
                node_runtime::NpmPackageInfo(package),
                managed_resources::ResourceExecutionBill {
                    root: managed_resources::ExecutionBillRoot::AgentServer {
                        name: agent_id.into(),
                    },
                    reasoning: vec!["List available versions for the registry agent".into()],
                    source: Some(source),
                },
                cx,
            )
            .await?
        })
    }

    pub fn install_registry_npx_version(
        &self,
        id: String,
        version: Version,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let AgentServerStoreState::Local {
            fs,
            managed_resources,
            project_environment,
            ..
        } = &self.state
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "package manager is unavailable in this workspace"
            )));
        };
        let Some(RegistryAgent::Npx(agent)) = AgentRegistryStore::try_global(cx)
            .and_then(|store| store.read(cx).agent(&AgentId::new(id.clone())))
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "Registry agent {id} has no npm package"
            )));
        };
        let package = agent.package.clone();
        let source = project_environment.entity_id();
        let directory = project_environment
            .read(cx)
            .default_directory(cx)
            .map(|path| path.to_path_buf());
        let environment =
            project_environment.update(cx, |environment, cx| environment.default_environment(cx));
        let managed_resources = managed_resources.clone();
        let fs = fs.clone();
        cx.spawn(async move |_, cx| {
            let install_dir = npx_install_dir(&id);
            let install_lock = registry_npm::install_lock(&install_dir);
            let install_guard = install_lock.lock().await;
            let result = async {
                anyhow::ensure!(
                    !cx.update(|cx| matches!(
                        AllAgentServersSettings::get_global(cx).get(&id),
                        Some(CustomAgentServerSettings::Custom { .. })
                    )),
                    "Agent {id} is configured as a custom agent"
                );
                let version = version.to_string();
                prepare_npx_agent(
                    &fs,
                    &managed_resources,
                    &id,
                    &node_runtime::NpmProjectEnvironment {
                        directory,
                        variables: environment.await.unwrap_or_default().into_iter().collect(),
                    },
                    &install_dir,
                    &package,
                    Some(&version),
                    Some(source),
                    cx,
                )
                .await?;
                let completion = cx.update(|cx| {
                    settings::update_settings_file_with_completion(fs, cx, move |settings, _| {
                        let agent_servers = settings.agent_servers.get_or_insert_default();
                        let agent = agent_servers.entry(id).or_insert_with(|| {
                            settings::CustomAgentServerSettings::Registry {
                                package_version: None,
                                auto_update: None,
                                default_mode: None,
                                env: Default::default(),
                                default_config_options: Default::default(),
                                favorite_config_option_values: Default::default(),
                            }
                        });
                        if let settings::CustomAgentServerSettings::Registry {
                            package_version,
                            auto_update,
                            ..
                        } = agent
                        {
                            *package_version = Some(version);
                            *auto_update = Some(false);
                        }
                    })
                });
                completion.await??;
                Ok(())
            }
            .await;
            drop(install_guard);
            notify_registry_npx_package_updated(cx);
            result
        })
    }

    pub fn local(
        managed_resources: Entity<ManagedResourceStore>,
        fs: Arc<dyn Fs>,
        project_environment: Entity<ProjectEnvironment>,
        http_client: Arc<dyn HttpClient>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![cx.observe_global::<SettingsStore>(|this, cx| {
            this.agent_servers_settings_changed(cx);
        })];
        if let Some(registry_store) = AgentRegistryStore::try_global(cx) {
            subscriptions.push(cx.observe(&registry_store, |this, _, cx| {
                this.reregister_agents(cx);
            }));
        }
        let mut this = Self {
            state: AgentServerStoreState::Local {
                managed_resources,
                fs,
                project_environment,
                http_client,
                downstream_client: None,
                settings: None,
                _subscriptions: subscriptions,
            },
            external_agents: HashMap::default(),
            remote_client_installation_leases: HashMap::default(),
        };
        this.agent_servers_settings_changed(cx);
        this
    }

    pub(crate) fn remote(
        project_id: u64,
        upstream_client: Entity<RemoteClient>,
        worktree_store: Entity<WorktreeStore>,
    ) -> Self {
        Self {
            state: AgentServerStoreState::Remote {
                project_id,
                upstream_client,
                worktree_store,
            },
            external_agents: HashMap::default(),
            remote_client_installation_leases: HashMap::default(),
        }
    }

    pub fn collab() -> Self {
        Self {
            state: AgentServerStoreState::Collab,
            external_agents: HashMap::default(),
            remote_client_installation_leases: HashMap::default(),
        }
    }

    pub fn shared(&mut self, project_id: u64, client: AnyProtoClient, cx: &mut Context<Self>) {
        match &mut self.state {
            AgentServerStoreState::Local {
                downstream_client, ..
            } => {
                *downstream_client = Some((project_id, client.clone()));
                // Send the current list of external agents downstream, but only after a delay,
                // to avoid having the message arrive before the downstream project's agent server store
                // sets up its handlers.
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let names = this.update(cx, |this, _| {
                        this.external_agents()
                            .map(|name| name.to_string())
                            .collect()
                    })?;
                    client
                        .send(proto::ExternalAgentsUpdated { project_id, names })
                        .log_err();
                    anyhow::Ok(())
                })
                .detach();
            }
            AgentServerStoreState::Remote { .. } => {
                debug_panic!(
                    "external agents over collab not implemented, remote project should not be shared"
                );
            }
            AgentServerStoreState::Collab => {
                debug_panic!("external agents over collab not implemented, should not be shared");
            }
        }
    }

    pub fn get_external_agent(
        &mut self,
        name: &AgentId,
    ) -> Option<&mut (dyn ExternalAgentServer + 'static)> {
        self.external_agents
            .get_mut(name)
            .map(|entry| entry.server.as_mut())
    }

    pub fn no_browser(&self) -> bool {
        match &self.state {
            AgentServerStoreState::Local {
                downstream_client, ..
            } => downstream_client
                .as_ref()
                .is_some_and(|(_, client)| !client.has_wsl_interop()),
            _ => false,
        }
    }

    pub fn has_external_agents(&self) -> bool {
        !self.external_agents.is_empty()
    }

    pub fn external_agents(&self) -> impl Iterator<Item = &AgentId> {
        self.external_agents.keys()
    }

    async fn handle_get_agent_server_command(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetAgentServerCommand>,
        mut cx: AsyncApp,
    ) -> Result<proto::AgentServerCommand> {
        let ResolvedAgentServerCommand {
            command,
            installation_lease,
        } = this
            .update(&mut cx, |this, cx| {
                let AgentServerStoreState::Local {
                    downstream_client, ..
                } = &this.state
                else {
                    debug_panic!("should not receive GetAgentServerCommand in a non-local project");
                    bail!("unexpected GetAgentServerCommand request in a non-local project");
                };
                let no_browser = this.no_browser();
                let agent = this
                    .external_agents
                    .get_mut(&*envelope.payload.name)
                    .map(|entry| entry.server.as_mut())
                    .with_context(|| format!("agent `{}` not found", envelope.payload.name))?;
                let new_version_available_tx =
                    downstream_client
                        .clone()
                        .map(|(project_id, downstream_client)| {
                            let (new_version_available_tx, mut new_version_available_rx) =
                                watch::channel(None);
                            cx.spawn({
                                let name = envelope.payload.name.clone();
                                async move |_, _| {
                                    if let Some(version) =
                                        new_version_available_rx.recv().await.ok().flatten()
                                    {
                                        downstream_client.send(
                                            proto::NewExternalAgentVersionAvailable {
                                                project_id,
                                                name: name.clone(),
                                                version,
                                            },
                                        )?;
                                    }
                                    anyhow::Ok(())
                                }
                            })
                            .detach_and_log_err(cx);
                            new_version_available_tx
                        });
                let loading_status_tx =
                    downstream_client
                        .clone()
                        .map(|(project_id, downstream_client)| {
                            let (loading_status_tx, mut loading_status_rx) = watch::channel(None);
                            cx.spawn({
                                let name = envelope.payload.name.clone();
                                async move |_, _| {
                                    while let Ok(status) = loading_status_rx.recv().await {
                                        downstream_client.send(
                                            proto::ExternalAgentLoadingStatusUpdated {
                                                project_id,
                                                name: name.clone(),
                                                status,
                                            },
                                        )?;
                                    }
                                    anyhow::Ok(())
                                }
                            })
                            .detach_and_log_err(cx);
                            loading_status_tx
                        });
                let mut extra_env = HashMap::default();
                if no_browser {
                    extra_env.insert("NO_BROWSER".to_owned(), "1".to_owned());
                }
                if let Some(new_version_available_tx) = new_version_available_tx {
                    agent.set_new_version_available_tx(new_version_available_tx);
                }
                if let Some(loading_status_tx) = loading_status_tx {
                    agent.set_loading_status_tx(loading_status_tx);
                }
                anyhow::Ok(agent.get_command(vec![], extra_env, &mut cx.to_async()))
            })?
            .await?;
        if let Some(installation_lease) = installation_lease {
            this.update(&mut cx, |this, _| {
                this.remote_client_installation_leases
                    .insert(installation_lease.path.clone(), installation_lease);
            });
        }
        Ok(proto::AgentServerCommand {
            path: command.path.to_string_lossy().into_owned(),
            args: command.args,
            env: command
                .env
                .map(|env| env.into_iter().collect())
                .unwrap_or_default(),
            root_dir: envelope
                .payload
                .root_dir
                .unwrap_or_else(|| paths::home_dir().to_string_lossy().to_string()),
            login: None,
        })
    }

    async fn handle_external_agents_updated(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ExternalAgentsUpdated>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, cx| {
            let AgentServerStoreState::Remote {
                project_id,
                upstream_client,
                worktree_store,
            } = &this.state
            else {
                debug_panic!(
                    "handle_external_agents_updated should not be called for a non-remote project"
                );
                bail!("unexpected ExternalAgentsUpdated message")
            };

            let mut previous_entries = std::mem::take(&mut this.external_agents);
            let mut new_version_available_txs = HashMap::default();
            let mut loading_status_txs = HashMap::default();
            let mut metadata = HashMap::default();

            for (name, mut entry) in previous_entries.drain() {
                if let Some(tx) = entry.server.take_new_version_available_tx() {
                    new_version_available_txs.insert(name.clone(), tx);
                }
                if let Some(tx) = entry.server.take_loading_status_tx() {
                    loading_status_txs.insert(name.clone(), tx);
                }

                metadata.insert(name, (entry.icon, entry.display_name, entry.source));
            }

            this.external_agents = envelope
                .payload
                .names
                .into_iter()
                .map(|name| {
                    let agent_id = AgentId(name.into());
                    let (icon, display_name, source) = metadata
                        .remove(&agent_id)
                        .or_else(|| {
                            AgentRegistryStore::try_global(cx)
                                .and_then(|store| store.read(cx).agent(&agent_id))
                                .map(|s| {
                                    (
                                        s.icon_path().cloned(),
                                        Some(s.name().clone()),
                                        ExternalAgentSource::Registry,
                                    )
                                })
                        })
                        .unwrap_or((None, None, ExternalAgentSource::default()));
                    let agent = RemoteExternalAgentServer {
                        project_id: *project_id,
                        upstream_client: upstream_client.clone(),
                        worktree_store: worktree_store.clone(),
                        name: agent_id.clone(),
                        new_version_available_tx: new_version_available_txs.remove(&agent_id),
                        loading_status_tx: loading_status_txs.remove(&agent_id),
                    };
                    (
                        agent_id,
                        ExternalAgentEntry::new(
                            Box::new(agent) as Box<dyn ExternalAgentServer>,
                            source,
                            icon,
                            display_name,
                        ),
                    )
                })
                .collect();
            cx.emit(AgentServersUpdated);
            Ok(())
        })
    }

    async fn handle_loading_status_updated(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ExternalAgentLoadingStatusUpdated>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, _| {
            if let Some(entry) = this.external_agents.get_mut(&*envelope.payload.name)
                && let Some(mut tx) = entry.server.take_loading_status_tx()
            {
                tx.send(envelope.payload.status).ok();
                entry.server.set_loading_status_tx(tx);
            }
        });
        Ok(())
    }

    async fn handle_new_version_available(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::NewExternalAgentVersionAvailable>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, _| {
            if let Some(entry) = this.external_agents.get_mut(&*envelope.payload.name)
                && let Some(mut tx) = entry.server.take_new_version_available_tx()
            {
                tx.send(Some(envelope.payload.version)).ok();
                entry.server.set_new_version_available_tx(tx);
            }
        });
        Ok(())
    }
}

struct RemoteExternalAgentServer {
    project_id: u64,
    upstream_client: Entity<RemoteClient>,
    worktree_store: Entity<WorktreeStore>,
    name: AgentId,
    new_version_available_tx: Option<watch::Sender<Option<String>>>,
    loading_status_tx: Option<watch::Sender<Option<String>>>,
}

impl ExternalAgentServer for RemoteExternalAgentServer {
    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.new_version_available_tx.take()
    }

    fn set_new_version_available_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.new_version_available_tx = Some(tx);
    }

    fn take_loading_status_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.loading_status_tx.take()
    }

    fn set_loading_status_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.loading_status_tx = Some(tx);
    }

    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let project_id = self.project_id;
        let name = self.name.to_string();
        let upstream_client = self.upstream_client.downgrade();
        let worktree_store = self.worktree_store.clone();
        cx.spawn(async move |cx| {
            let root_dir = worktree_store.read_with(cx, |worktree_store, cx| {
                crate::Project::default_visible_worktree_paths(worktree_store, cx)
                    .into_iter()
                    .next()
                    .map(|path| path.display().to_string())
            });

            let mut response = upstream_client
                .update(cx, |upstream_client, _| {
                    upstream_client
                        .proto_client()
                        .request(proto::GetAgentServerCommand {
                            project_id,
                            name,
                            root_dir,
                        })
                })?
                .await?;
            response.args.extend(extra_args);
            response.env.extend(extra_env);

            Ok(ResolvedAgentServerCommand::without_installation_lease(
                AgentServerCommand {
                    path: response.path.into(),
                    args: response.args,
                    env: Some(response.env.into_iter().collect()),
                },
            ))
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

// ACP uses the same URL field for archives and standalone executables.
fn registry_asset_for_url(archive_url: &str) -> Result<ServerAsset> {
    const UNSUPPORTED_SUFFIXES: &[&str] = &[
        // Installer formats explicitly rejected by the registry schema.
        ".dmg",
        ".pkg",
        ".deb",
        ".rpm",
        ".msi",
        ".appimage",
        // Archive formats we cannot extract; treating them as raw binaries
        // would produce a broken install.
        ".tar.xz",
        ".txz",
        ".tar",
        ".gz",
        ".bz2",
        ".xz",
        ".7z",
    ];

    let url = Url::parse(archive_url).ok();
    let archive_path = url.as_ref().map_or(archive_url, Url::path);
    let lowercase_path = archive_path.to_ascii_lowercase();

    if lowercase_path.ends_with(".zip") {
        Ok(ServerAsset::Archive(AssetKind::Zip))
    } else if lowercase_path.ends_with(".tar.gz") || lowercase_path.ends_with(".tgz") {
        Ok(ServerAsset::Archive(AssetKind::TarGz))
    } else if lowercase_path.ends_with(".tar.bz2") || lowercase_path.ends_with(".tbz2") {
        Ok(ServerAsset::Archive(AssetKind::TarBz2))
    } else if let Some(suffix) = UNSUPPORTED_SUFFIXES
        .iter()
        .find(|suffix| lowercase_path.ends_with(*suffix))
    {
        bail!("unsupported archive type {suffix} in URL: {archive_url}");
    } else {
        let segment = archive_path
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .with_context(|| format!("no binary file name in URL: {archive_url}"))?;
        let file_name = percent_decode_str(segment)
            .decode_utf8()
            .context("file name is not valid UTF-8")?;
        anyhow::ensure!(
            !matches!(file_name.as_ref(), "." | "..") && !file_name.contains(['/', '\\', '\0']),
            "invalid binary file name: {file_name}"
        );
        Ok(ServerAsset::RawBinary(file_name.into_owned()))
    }
}

fn registry_archive_dir(id: &str) -> PathBuf {
    paths::external_agents_dir()
        .join("registry")
        .join(sanitize_path_component(id))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RegistryArchiveInstallation {
    version: String,
    target: RegistryTargetConfig,
}

impl RegistryArchiveInstallation {
    async fn for_platform(
        version: &str,
        targets: &HashMap<String, RegistryTargetConfig>,
    ) -> Result<Self> {
        let platform_keys = crate::agent_registry_store::current_platform_keys().await;
        anyhow::ensure!(!platform_keys.is_empty(), "unsupported platform");
        let target = platform_keys
            .iter()
            .find_map(|platform| targets.get(*platform))
            .with_context(|| {
                format!(
                    "no target specified for platform '{}'. Available platforms: {}",
                    platform_keys.join("' or '"),
                    targets.keys().join(", ")
                )
            })?;
        Ok(Self {
            version: version.to_owned(),
            target: target.clone(),
        })
    }

    pub(crate) async fn remember(
        fs: &dyn Fs,
        id: &str,
        version: &str,
        target: &RegistryTargetConfig,
    ) -> Result<()> {
        let directory = registry_archive_dir(id);
        let installation = Self {
            version: version.to_owned(),
            target: target.clone(),
        };
        if fs.is_dir(&installation.version_directory(&directory)).await
            && !fs.is_file(&directory.join("installed.json")).await
        {
            let _installation_lock = registry_archive::lock_installation(fs, &directory).await?;
            if !fs.is_file(&directory.join("installed.json")).await {
                installation.save(fs, &directory).await?;
            }
        }
        Ok(())
    }

    async fn load(fs: &dyn Fs, directory: &Path) -> Result<Option<Self>> {
        let manifest = directory.join("installed.json");
        if !fs.is_file(&manifest).await {
            return Ok(None);
        }
        let installation: Self = serde_json::from_str(&fs.load(&manifest).await?)?;
        Ok(fs
            .is_dir(&installation.version_directory(directory))
            .await
            .then_some(installation))
    }

    async fn save(&self, fs: &dyn Fs, directory: &Path) -> Result<()> {
        fs.atomic_write(
            directory.join("installed.json"),
            serde_json::to_string(self)?,
        )
        .await
    }

    fn version_directory(&self, directory: &Path) -> PathBuf {
        registry_archive::version_dir(
            directory,
            &self.version,
            &self.target.archive,
            self.target.sha256.as_deref(),
        )
    }

    fn relative_command(&self) -> Result<Option<&str>> {
        let command = self.target.cmd.as_str();
        if command == "node" {
            return Ok(None);
        }
        anyhow::ensure!(
            !command.contains(".."),
            "command path cannot contain '..': {command}"
        );
        Ok(Some(
            command
                .strip_prefix("./")
                .or_else(|| command.strip_prefix(".\\"))
                .context("command must be relative (start with './')")?,
        ))
    }

    async fn install(
        &self,
        fs: &dyn Fs,
        http_client: Arc<dyn HttpClient>,
        directory: &Path,
        mut loading_status: Option<watch::Sender<Option<String>>>,
        cx: &AsyncApp,
    ) -> Result<InstalledArchive> {
        let command = self.relative_command()?;
        let url = &self.target.archive;
        let archive = ArchiveSpec {
            version: &self.version,
            url,
            sha256: self.target.sha256.as_deref(),
            asset: registry_asset_for_url(url)?,
        };
        let installed = archive
            .ensure_installed(directory, fs, http_client, cx.background_executor(), || {
                if let Some(loading_status) = loading_status.as_mut()
                    && let Err(error) =
                        loading_status.send(Some(format!("Installing {}…", self.version)))
                {
                    log::debug!("Agent installation status no longer has a receiver: {error}");
                }
            })
            .await?;

        if let Some(command) = command {
            let path = installed.directory.join(command);
            anyhow::ensure!(
                fs.is_file(&path).await,
                "Missing command {} after extraction",
                path.display()
            );
        }
        let _installation_lock = registry_archive::lock_installation(fs, directory)
            .await
            .log_err();
        let recorded = Self::load(fs, directory).await?;
        if !recorded
            .is_some_and(|recorded| archive_version_is_newer(&recorded.version, &self.version))
        {
            self.save(fs, directory).await?;
        }
        Ok(installed)
    }
}

fn archive_version_is_newer(installed: &str, available: &str) -> bool {
    Version::parse(installed)
        .ok()
        .zip(Version::parse(available).ok())
        .is_some_and(|(installed, available)| installed.cmp_precedence(&available).is_gt())
}

impl RegistryBinaryAgent {
    pub(crate) async fn auto_update(
        &self,
        fs: &dyn Fs,
        http_client: Arc<dyn HttpClient>,
        cx: &AsyncApp,
    ) -> Result<()> {
        let directory = registry_archive_dir(self.metadata.id.as_ref());
        let Some(installed) = RegistryArchiveInstallation::load(fs, &directory).await? else {
            return Ok(());
        };
        let Ok(available) = Version::parse(&self.metadata.version) else {
            return Ok(());
        };
        if let Ok(installed_version) = Version::parse(&installed.version)
            && installed_version.cmp_precedence(&available).is_lt()
        {
            let installation =
                RegistryArchiveInstallation::for_platform(&self.metadata.version, &self.targets)
                    .await?;
            if registry_agent_auto_updates(self.metadata.id.as_ref(), cx) {
                installation
                    .install(fs, http_client, &directory, None, cx)
                    .await?;
            }
        }
        Ok(())
    }
}

struct LocalRegistryArchiveAgent {
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    managed_resources: Entity<ManagedResourceStore>,
    registry_id: Arc<str>,
    project_environment: Entity<ProjectEnvironment>,
    installation_dir: PathBuf,
    version: SharedString,
    auto_update: bool,
    targets: HashMap<String, RegistryTargetConfig>,
    env: HashMap<String, String>,
    new_version_available_tx: Option<watch::Sender<Option<String>>>,
    loading_status_tx: Option<watch::Sender<Option<String>>>,
}

impl ExternalAgentServer for LocalRegistryArchiveAgent {
    fn version(&self) -> Option<&SharedString> {
        Some(&self.version)
    }

    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.new_version_available_tx.take()
    }

    fn set_new_version_available_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.new_version_available_tx = Some(tx);
    }

    fn take_loading_status_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.loading_status_tx.take()
    }

    fn set_loading_status_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.loading_status_tx = Some(tx);
    }

    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let fs = self.fs.clone();
        let http_client = self.http_client.clone();
        let managed_resources = self.managed_resources.clone();
        let registry_id = self.registry_id.clone();
        let project_environment = self.project_environment.downgrade();
        let installation_dir = self.installation_dir.clone();
        let targets = self.targets.clone();
        let settings_env = self.env.clone();
        let version = self.version.clone();
        let auto_update = self.auto_update;
        let loading_status_tx = self.loading_status_tx.take();

        cx.spawn(async move |cx| {
            let mut env = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.default_environment(cx)
                })?
                .await
                .unwrap_or_default();

            let desired = RegistryArchiveInstallation::for_platform(&version, &targets).await?;
            let installed =
                RegistryArchiveInstallation::load(fs.as_ref(), &installation_dir).await?;
            let installation = installed
                .filter(|installed| {
                    !auto_update || archive_version_is_newer(&installed.version, &desired.version)
                })
                .unwrap_or(desired);
            let installed = installation
                .install(
                    fs.as_ref(),
                    http_client,
                    &installation_dir,
                    loading_status_tx,
                    cx,
                )
                .await?;
            let cmd_path = match installation.relative_command()? {
                Some(command) => installed.directory.join(command),
                None => {
                    ManagedResourceStore::execute::<node_runtime::Npm, _>(
                        &managed_resources,
                        "node".into(),
                        node_runtime::NodeBinaryPath,
                        managed_resources::ResourceExecutionBill {
                            root: managed_resources::ExecutionBillRoot::AgentServer {
                                name: registry_id.into(),
                            },
                            reasoning: vec!["Start the registry agent".into()],
                            source: Some(project_environment.entity_id()),
                        },
                        cx,
                    )
                    .await??
                }
            };
            env.extend(installation.target.env);
            env.extend(extra_env);
            env.extend(settings_env);

            let current_dir = installed.directory.clone();
            cx.background_spawn(async move {
                registry_archive::remove_stale_versions(
                    fs.as_ref(),
                    &installation_dir,
                    &current_dir,
                )
                .await
                .log_err();
            })
            .detach();

            let mut args = installation.target.args;
            args.extend(extra_args);

            let command = AgentServerCommand {
                path: cmd_path,
                args,
                env: Some(env),
            };

            Ok(ResolvedAgentServerCommand {
                command,
                installation_lease: installed.lease,
            })
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct LocalRegistryNpxAgent {
    fs: Arc<dyn Fs>,
    managed_resources: Entity<ManagedResourceStore>,
    project_environment: Entity<ProjectEnvironment>,
    registry_id: Arc<str>,
    version: SharedString,
    package: SharedString,
    args: Vec<String>,
    distribution_env: HashMap<String, String>,
    settings_env: HashMap<String, String>,
    new_version_available_tx: Option<watch::Sender<Option<String>>>,
}

impl ExternalAgentServer for LocalRegistryNpxAgent {
    fn version(&self) -> Option<&SharedString> {
        Some(&self.version)
    }

    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.new_version_available_tx.take()
    }

    fn set_new_version_available_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.new_version_available_tx = Some(tx);
    }

    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let fs = self.fs.clone();
        let managed_resources = self.managed_resources.clone();
        let project_environment = self.project_environment.downgrade();
        let registry_id = self.registry_id.clone();
        let version = self.version.clone();
        let package = self.package.clone();
        let args = self.args.clone();
        let distribution_env = self.distribution_env.clone();
        let settings_env = self.settings_env.clone();

        cx.spawn(async move |cx| {
            let directory = project_environment.read_with(cx, |environment, cx| {
                environment
                    .default_directory(cx)
                    .map(|path| path.to_path_buf())
            })?;
            let mut env = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.default_environment(cx)
                })?
                .await
                .unwrap_or_default();

            let project = node_runtime::NpmProjectEnvironment {
                directory,
                variables: env.clone().into_iter().collect(),
            };
            let install_dir = npx_install_dir(&registry_id);

            // Every project and connection calls this, and concurrent `npm install`s in the same
            // directory can leave packages half-extracted (e.g. without a package.json).
            let install_lock = registry_npm::install_lock(&install_dir);
            let install_guard = install_lock.lock().await;
            // A version picker may have saved a new pin while this launch waited for the lock.
            let settings = cx.update(|cx| {
                AllAgentServersSettings::get_global(cx)
                    .get(registry_id.as_ref())
                    .cloned()
            });
            let registry_configured =
                matches!(settings, Some(CustomAgentServerSettings::Registry { .. }));
            let (auto_update, package_version) = match settings {
                Some(CustomAgentServerSettings::Registry {
                    package_version,
                    auto_update,
                    ..
                }) => (
                    auto_update.unwrap_or(package_version.is_none()),
                    package_version,
                ),
                _ => (false, None),
            };
            let modules = install_dir.join("node_modules");
            let (package_name, _) = split_npm_package_spec(&package);
            let use_installed = if registry_configured && !auto_update {
                package_version.is_none()
                    && fs
                        .is_file(&modules.join(package_name).join("package.json"))
                        .await
            } else if auto_update
                && let Some(available) = registry_npm_package_version(&package, &version)
            {
                !fs.is_file(&install_dir.join(NPX_UPDATE_PENDING_FILE)).await
                    && node_runtime::read_package_installed_version(modules.clone(), package_name)
                        .await
                        .log_err()
                        .flatten()
                        .is_some_and(|installed| installed.cmp_precedence(&available).is_gt())
            } else {
                false
            };
            let executable = if use_installed {
                node_runtime::read_package_executable(modules, package_name).await
            } else {
                let package_version = if auto_update {
                    None
                } else {
                    package_version.as_deref()
                };
                prepare_npx_agent(
                    &fs,
                    &managed_resources,
                    &registry_id,
                    &project,
                    &install_dir,
                    &package,
                    package_version,
                    Some(project_environment.entity_id()),
                    cx,
                )
                .await
            };
            drop(install_guard);
            notify_registry_npx_package_updated(cx);
            let executable = executable?;

            env.extend(node_runtime::node_command_env());
            env.extend(distribution_env);
            env.extend(extra_env);
            env.extend(settings_env);
            let node_binary = ManagedResourceStore::execute::<node_runtime::Npm, _>(
                &managed_resources,
                "node".into(),
                node_runtime::NodeBinaryPath,
                managed_resources::ResourceExecutionBill {
                    root: managed_resources::ExecutionBillRoot::AgentServer {
                        name: registry_id.into(),
                    },
                    reasoning: vec!["Start the registry agent".into()],
                    source: Some(project_environment.entity_id()),
                },
                cx,
            )
            .await??;

            let mut command_args = vec![executable.to_string_lossy().into_owned()];
            command_args.extend(args);
            command_args.extend(extra_args);

            let command = AgentServerCommand {
                path: node_binary,
                args: command_args,
                env: Some(env),
            };

            Ok(ResolvedAgentServerCommand::without_installation_lease(
                command,
            ))
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl RegistryNpxAgent {
    pub async fn installed_version(&self) -> Result<Option<Version>> {
        let install_dir = npx_install_dir(self.metadata.id.as_ref());
        let (package_name, _) = split_npm_package_spec(&self.package);
        let install_lock = registry_npm::install_lock(&install_dir);
        let _install_guard = install_lock.lock().await;
        node_runtime::read_package_installed_version(install_dir.join("node_modules"), package_name)
            .await
            .with_context(|| format!("reading installed version for {package_name}"))
    }

    pub(crate) async fn auto_update(
        &self,
        fs: &Arc<dyn Fs>,
        managed_resources: &Entity<ManagedResourceStore>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let (package_name, _) = split_npm_package_spec(&self.package);
        let Some(target) = registry_npm_package_version(&self.package, &self.metadata.version)
        else {
            return Ok(());
        };
        let install_dir = npx_install_dir(self.metadata.id.as_ref());
        let install_lock = registry_npm::install_lock(&install_dir);
        let install_guard = install_lock.lock().await;
        let pending = install_dir.join(NPX_UPDATE_PENDING_FILE);
        // An installer can fail after writing the new package.json or removing it.
        // Keep the last known version until the entire install succeeds.
        let installed = if fs.is_file(&pending).await {
            Some(Version::parse(&fs.load(&pending).await?)?)
        } else {
            node_runtime::read_package_installed_version(
                install_dir.join("node_modules"),
                package_name,
            )
            .await?
        };
        let Some(installed) = installed else {
            return Ok(());
        };
        if !installed.cmp_precedence(&target).is_lt()
            || !registry_agent_auto_updates(self.metadata.id.as_ref(), cx)
        {
            return Ok(());
        }
        fs.atomic_write(pending, installed.to_string()).await?;
        let result = prepare_npx_agent(
            fs,
            managed_resources,
            self.metadata.id.as_ref(),
            &node_runtime::NpmProjectEnvironment::default(),
            &install_dir,
            &self.package,
            Some(&target.to_string()),
            None,
            cx,
        )
        .await;
        drop(install_guard);
        notify_registry_npx_package_updated(cx);
        result.map(|_| ())
    }
}

fn registry_npm_package_version(package: &str, registry_version: &str) -> Option<Version> {
    let (_, version) = split_npm_package_spec(package);
    version
        .and_then(|version| Version::parse(version).ok())
        .or_else(|| Version::parse(registry_version).ok())
}

fn registry_agent_auto_updates(id: &str, cx: &AsyncApp) -> bool {
    cx.update(|cx| {
        !crate::DisableAiSettings::get_global(cx).disable_ai
            && AllAgentServersSettings::get_global(cx)
                .get(id)
                .is_some_and(CustomAgentServerSettings::should_auto_update)
    })
}

fn npx_install_dir(registry_id: &str) -> PathBuf {
    paths::external_agents_dir()
        .join("registry")
        .join("npx")
        .join(sanitize_path_component(registry_id))
}

const NPX_UPDATE_PENDING_FILE: &str = "update-pending";

fn notify_registry_npx_package_updated(cx: &AsyncApp) {
    cx.update(|cx| {
        if let Some(registry) = AgentRegistryStore::try_global(cx) {
            registry.update(cx, |_, cx| cx.emit(RegistryNpxPackageUpdated));
        }
    });
}

async fn prepare_npx_agent(
    fs: &Arc<dyn Fs>,
    managed_resources: &Entity<ManagedResourceStore>,
    registry_id: &str,
    project: &node_runtime::NpmProjectEnvironment,
    install_dir: &Path,
    registry_package: &str,
    version_override: Option<&str>,
    source: Option<gpui::EntityId>,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let pending_update = install_dir.join(NPX_UPDATE_PENDING_FILE);
    let reinstall = fs.is_file(&pending_update).await;
    let bill = managed_resources::ResourceExecutionBill {
        root: managed_resources::ExecutionBillRoot::AgentServer {
            name: registry_id.into(),
        },
        reasoning: vec!["Set up the registry agent".into()],
        source,
    };
    let executable = bounded_npm_package_spec(registry_package)?
        .ensure_installed(
            install_dir,
            fs,
            managed_resources,
            bill,
            project,
            version_override,
            reinstall,
            cx,
        )
        .await?;
    if reinstall {
        fs.remove_file(
            &pending_update,
            RemoveOptions {
                recursive: false,
                ignore_if_not_exists: true,
            },
        )
        .await?;
    }
    Ok(executable)
}

/// Treat registry pins as ceilings so npm can honor `min-release-age` and we can
/// reuse an older healthy installation without contacting the registry.
fn bounded_npm_package_spec(package_spec: &str) -> Result<NpmPackageSpec<'_>> {
    let (name, version) = split_npm_package_spec(package_spec);
    let Some(version) = version.and_then(|version| Version::parse(version).ok()) else {
        return Ok(NpmPackageSpec {
            name,
            install_argument: package_spec.to_owned(),
            cache_requirement: None,
        });
    };
    Ok(NpmPackageSpec {
        name,
        // On Windows, cmd.exe can interpret `<` in `<=` as input redirection (#55921).
        install_argument: format!("{name}@0.0.0 - {version}"),
        cache_requirement: Some(VersionReq::parse(&format!("<={version}"))?),
    })
}

struct LocalCustomAgent {
    project_environment: Entity<ProjectEnvironment>,
    command: AgentServerCommand,
}

impl ExternalAgentServer for LocalCustomAgent {
    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let mut command = self.command.clone();
        let project_environment = self.project_environment.downgrade();
        cx.spawn(async move |cx| {
            let mut env = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.default_environment(cx)
                })?
                .await
                .unwrap_or_default();
            env.extend(command.env.unwrap_or_default());
            env.extend(extra_env);
            command.env = Some(env);
            command.args.extend(extra_args);
            Ok(ResolvedAgentServerCommand::without_installation_lease(
                command,
            ))
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Default, Clone, JsonSchema, Debug, PartialEq, RegisterSetting)]
pub struct AllAgentServersSettings(pub HashMap<String, CustomAgentServerSettings>);

impl std::ops::Deref for AllAgentServersSettings {
    type Target = HashMap<String, CustomAgentServerSettings>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for AllAgentServersSettings {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AllAgentServersSettings {
    pub fn has_registry_agents(&self) -> bool {
        self.values()
            .any(|s| matches!(s, CustomAgentServerSettings::Registry { .. }))
    }

    pub fn registry_settings_key<'a>(
        settings: &'a settings::AllAgentServersSettings,
        id: &str,
    ) -> Option<&'a str> {
        settings
            .0
            .get_key_value(id)
            .or_else(|| {
                settings.0.iter().find(|(key, _)| {
                    EXTENSION_TO_REGISTRY_IDS.get(key.as_str()).copied() == Some(id)
                })
            })
            .and_then(|(key, settings)| {
                matches!(
                    settings,
                    settings::CustomAgentServerSettings::Registry { .. }
                )
                .then_some(key.as_str())
            })
    }
}

#[derive(Clone, JsonSchema, Debug, PartialEq)]
pub enum CustomAgentServerSettings {
    Custom {
        command: AgentServerCommand,
        /// The default mode to use for this agent.
        ///
        /// Note: Not only all agents support modes.
        ///
        /// Default: None
        default_mode: Option<String>,
        /// Default values for session config options.
        ///
        /// This is a map from config option ID to the default value for that option.
        ///
        /// Default: {}
        default_config_options: HashMap<String, AgentConfigOptionValue>,
        /// Favorited values for session config options.
        ///
        /// This is a map from config option ID to a list of favorited value IDs.
        ///
        /// Default: {}
        favorite_config_option_values: HashMap<String, Vec<String>>,
    },
    Registry {
        /// An optional package version override for npm-based registry agents.
        ///
        /// Default: None
        package_version: Option<String>,
        auto_update: Option<bool>,
        /// Additional environment variables to pass to the agent.
        ///
        /// Default: {}
        env: HashMap<String, String>,
        /// The default mode to use for this agent.
        ///
        /// Note: Not only all agents support modes.
        ///
        /// Default: None
        default_mode: Option<String>,
        /// Default values for session config options.
        ///
        /// This is a map from config option ID to the default value for that option.
        ///
        /// Default: {}
        default_config_options: HashMap<String, AgentConfigOptionValue>,
        /// Favorited values for session config options.
        ///
        /// This is a map from config option ID to a list of favorited value IDs.
        ///
        /// Default: {}
        favorite_config_option_values: HashMap<String, Vec<String>>,
    },
}

impl CustomAgentServerSettings {
    pub fn should_auto_update(&self) -> bool {
        match self {
            Self::Registry {
                package_version,
                auto_update,
                ..
            } => auto_update.unwrap_or(package_version.is_none()),
            Self::Custom { .. } => false,
        }
    }

    pub fn command(&self) -> Option<&AgentServerCommand> {
        match self {
            CustomAgentServerSettings::Custom { command, .. } => Some(command),
            CustomAgentServerSettings::Registry { .. } => None,
        }
    }

    pub fn default_mode(&self) -> Option<&str> {
        match self {
            CustomAgentServerSettings::Custom { default_mode, .. }
            | CustomAgentServerSettings::Registry { default_mode, .. } => default_mode.as_deref(),
        }
    }

    pub fn default_config_option(&self, config_id: &str) -> Option<&AgentConfigOptionValue> {
        self.default_config_options().get(config_id)
    }

    pub fn default_config_options(&self) -> &HashMap<String, AgentConfigOptionValue> {
        match self {
            CustomAgentServerSettings::Custom {
                default_config_options,
                ..
            }
            | CustomAgentServerSettings::Registry {
                default_config_options,
                ..
            } => default_config_options,
        }
    }

    pub fn favorite_config_option_values(&self, config_id: &str) -> Option<&[String]> {
        match self {
            CustomAgentServerSettings::Custom {
                favorite_config_option_values,
                ..
            }
            | CustomAgentServerSettings::Registry {
                favorite_config_option_values,
                ..
            } => favorite_config_option_values
                .get(config_id)
                .map(|v| v.as_slice()),
        }
    }
}

impl From<settings::CustomAgentServerSettings> for CustomAgentServerSettings {
    fn from(value: settings::CustomAgentServerSettings) -> Self {
        match value {
            settings::CustomAgentServerSettings::Custom {
                path,
                args,
                env,
                default_mode,
                default_config_options,
                favorite_config_option_values,
            } => CustomAgentServerSettings::Custom {
                command: AgentServerCommand {
                    path: PathBuf::from(shellexpand::tilde(&path.to_string_lossy()).as_ref()),
                    args,
                    env: Some(env),
                },
                default_mode,
                default_config_options,
                favorite_config_option_values,
            },
            settings::CustomAgentServerSettings::Registry {
                env,
                package_version,
                auto_update,
                default_mode,
                default_config_options,
                favorite_config_option_values,
            } => CustomAgentServerSettings::Registry {
                env,
                package_version,
                auto_update,
                default_mode,
                default_config_options,
                favorite_config_option_values,
            },
        }
    }
}

impl settings::Settings for AllAgentServersSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let agent_settings = content.agent_servers.clone().unwrap();
        Self(
            agent_settings
                .0
                .into_iter()
                .map(|(k, v)| {
                    (
                        EXTENSION_TO_REGISTRY_IDS
                            .get(&k.as_str())
                            .map(|v| v.to_string())
                            .unwrap_or(k),
                        v.into(),
                    )
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_registry_store::{
        AgentRegistryStore, RegistryAgent, RegistryAgentMetadata, RegistryNpxAgent,
    };
    use crate::worktree_store::{WorktreeIdCounter, WorktreeStore};
    use gpui::TestAppContext;
    #[cfg(feature = "test-support")]
    use http_client::{AsyncBody, FakeHttpClient, Response};
    #[cfg(unix)]
    use settings::Settings as _;

    #[cfg(feature = "test-support")]
    const TEST_ARCHIVE_URL: &str = "https://example.test/agent";

    #[cfg(feature = "test-support")]
    fn static_http_client(body: Vec<u8>) -> Arc<dyn HttpClient> {
        FakeHttpClient::create(move |_| {
            let body = body.clone();
            async move {
                Ok(Response::builder()
                    .status(200)
                    .body(AsyncBody::from(body))?)
            }
        })
    }

    #[cfg(feature = "test-support")]
    fn make_registry_archive_agent(
        cx: &mut TestAppContext,
        installation_dir: PathBuf,
        http_client: Arc<dyn HttpClient>,
        sha256: Option<String>,
    ) -> LocalRegistryArchiveAgent {
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let target = RegistryTargetConfig {
            archive: TEST_ARCHIVE_URL.to_string(),
            cmd: "./agent".to_string(),
            args: Vec::new(),
            sha256,
            env: HashMap::default(),
        };
        let targets = [
            "darwin-aarch64",
            "darwin-x86_64",
            "linux-aarch64",
            "linux-x86_64",
            "windows-aarch64",
            "windows-x86_64",
        ]
        .into_iter()
        .map(|platform| (platform.to_string(), target.clone()))
        .collect();

        cx.update(|cx| {
            let worktree_store =
                cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
            let project_environment = cx.new(|cx| {
                crate::ProjectEnvironment::new(None, worktree_store.downgrade(), None, false, cx)
            });

            LocalRegistryArchiveAgent {
                fs,
                http_client,
                managed_resources: cx.new(|_| ManagedResourceStore::default()),
                registry_id: "test-agent".into(),
                project_environment,
                auto_update: true,
                installation_dir,
                version: "1.0.0".into(),
                targets,
                env: HashMap::default(),
                new_version_available_tx: None,
                loading_status_tx: None,
            }
        })
    }

    fn make_npx_agent(id: &str, version: &str) -> RegistryAgent {
        let id = SharedString::from(id.to_string());
        RegistryAgent::Npx(RegistryNpxAgent {
            metadata: RegistryAgentMetadata {
                id: AgentId::new(id.clone()),
                name: id.clone(),
                description: SharedString::from(""),
                version: SharedString::from(version.to_string()),
                repository: None,
                website: None,
                license_url: None,
                icon_path: None,
            },
            package: id,
            args: Vec::new(),
            env: HashMap::default(),
        })
    }

    fn init_test_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn init_registry(
        cx: &mut TestAppContext,
        agents: Vec<RegistryAgent>,
    ) -> gpui::Entity<AgentRegistryStore> {
        cx.update(|cx| AgentRegistryStore::init_test_global(cx, agents))
    }

    fn set_registry_settings(cx: &mut TestAppContext, agent_names: &[&str]) {
        cx.update(|cx| {
            AllAgentServersSettings::override_global(
                AllAgentServersSettings(
                    agent_names
                        .iter()
                        .map(|name| {
                            (
                                name.to_string(),
                                settings::CustomAgentServerSettings::Registry {
                                    package_version: None,
                                    auto_update: None,
                                    env: HashMap::default(),
                                    default_mode: None,
                                    default_config_options: HashMap::default(),
                                    favorite_config_option_values: HashMap::default(),
                                }
                                .into(),
                            )
                        })
                        .collect(),
                ),
                cx,
            );
        });
    }

    fn create_agent_server_store(cx: &mut TestAppContext) -> gpui::Entity<AgentServerStore> {
        cx.update(|cx| {
            let fs: Arc<dyn Fs> = fs::FakeFs::new(cx.background_executor().clone());
            let worktree_store =
                cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
            let project_environment = cx.new(|cx| {
                crate::ProjectEnvironment::new(None, worktree_store.downgrade(), None, false, cx)
            });
            let http_client = http_client::FakeHttpClient::with_404_response();

            cx.new(|cx| {
                AgentServerStore::local(
                    cx.new(|_| ManagedResourceStore::default()),
                    fs,
                    project_environment,
                    http_client,
                    cx,
                )
            })
        })
    }

    #[test]
    fn builds_bounded_npm_package_specs() -> Result<()> {
        for (spec, name, argument) in [
            ("agent@1.2.3", "agent", "agent@0.0.0 - 1.2.3"),
            (
                "@org/pkg@1.2.3-beta.1",
                "@org/pkg",
                "@org/pkg@0.0.0 - 1.2.3-beta.1",
            ),
            ("@org/pkg", "@org/pkg", "@org/pkg"),
            ("agent@latest", "agent", "agent@latest"),
            ("agent@^1.2.0", "agent", "agent@^1.2.0"),
        ] {
            let package = bounded_npm_package_spec(spec)?;
            assert_eq!(package.name, name);
            assert_eq!(package.install_argument, argument);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn registry_npx_reuses_healthy_installations(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;
        use managed_resources::{
            ResourceAccessError, ResourcePermission, ResourcePermissionRequest,
        };
        use node_runtime::NpmCommandKind;
        use std::{
            cell::{Cell, RefCell},
            os::unix::fs::PermissionsExt,
            rc::Rc,
        };

        // Node's scratch directory uses a process-global data path.
        cx.executor().allow_parking();
        if std::env::var_os("ZED_REGISTRY_NPX_TEST_CHILD").is_none() {
            let output = smol::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "agent_server_store::tests::registry_npx_reuses_healthy_installations",
                    "--nocapture",
                ])
                .env("ZED_REGISTRY_NPX_TEST_CHILD", "1")
                .env("ITERATIONS", "1")
                .output()
                .await
                .expect("isolated test");
            assert!(output.status.success(), "{output:?}");
            return;
        }

        let directory = tempfile::tempdir().expect("test directory");
        paths::set_custom_data_dir(&directory.path().join("data").to_string_lossy());
        let node = directory.path().join("node");
        let npm = directory.path().join("npm");
        std::fs::write(&node, "#!/bin/sh\necho v22.0.0\n").expect("node fixture");
        std::fs::write(&npm, r#"#!/bin/sh
set -eu
if test "$1" = --version; then echo 11.0.0; exit; fi
if test -f preserve-tree; then
    test -f node_modules/sentinel
else
    test ! -e node_modules
fi
printf '%s\n' "$@" >> "$0.args"
mkdir -p node_modules/@scope/agent/bin
printf '%s' '{"version":"1.2.3","bin":{"agent":"bin/agent.js"}}' > node_modules/@scope/agent/package.json
printf '%s' 'repaired agent' > node_modules/@scope/agent/bin/agent.js
"#).expect("npm fixture");
        for binary in [&node, &npm] {
            std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755))
                .expect("executable fixture");
        }
        init_test_settings(cx);
        cx.update(|cx| {
            cx.set_http_client(Arc::new(http_client::BlockedHttpClient));
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.node = Some(settings::NodeBinarySettings {
                        path: Some(node.to_string_lossy().into_owned()),
                        npm_path: Some(npm.to_string_lossy().into_owned()),
                        ..Default::default()
                    });
                });
            });
        });
        let install_allowed = Rc::new(Cell::new(false));
        let binary_allowed = Rc::new(Cell::new(true));
        let requested = Rc::new(RefCell::new(Vec::new()));
        let store = cx.new(|_| {
            let install_allowed = install_allowed.clone();
            let binary_allowed = binary_allowed.clone();
            let requested = requested.clone();
            ManagedResourceStore::new(Default::default(), move |request, _| {
                let ResourcePermissionRequest::ExecuteCommand { command, bill, .. } = request
                else {
                    panic!("configured Node must not need management");
                };
                assert_eq!(
                    bill.root,
                    managed_resources::ExecutionBillRoot::AgentServer {
                        name: "test-agent".into(),
                    }
                );
                assert!(bill.source.is_some());
                let kind = command.kind();
                requested.borrow_mut().push(kind);
                let allowed = match kind {
                    NpmCommandKind::BinaryPath => binary_allowed.get(),
                    NpmCommandKind::Install => install_allowed.get(),
                    _ => panic!("unexpected npm operation: {kind:?}"),
                };
                Task::ready(if allowed {
                    ResourcePermission::Allowed
                } else {
                    ResourcePermission::Denied
                })
            })
        });
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let mut agent = cx.update(|cx| {
            let worktree_store =
                cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
            let project_environment = cx.new(|cx| {
                ProjectEnvironment::new(
                    Some(HashMap::default()),
                    worktree_store.downgrade(),
                    None,
                    false,
                    cx,
                )
            });
            LocalRegistryNpxAgent {
                fs,
                managed_resources: store,
                project_environment,
                registry_id: "test-agent".into(),
                version: "1.2.3".into(),
                package: "@scope/agent@1.2.3".into(),
                args: vec!["--stdio".into()],
                distribution_env: HashMap::from_iter([(
                    "PRECEDENCE".into(),
                    "distribution".into(),
                )]),
                settings_env: HashMap::from_iter([("PRECEDENCE".into(), "settings".into())]),
                new_version_available_tx: None,
            }
        });
        let node_modules =
            paths::external_agents_dir().join("registry/npx/test-agent/node_modules");
        let package_dir = node_modules.join("@scope/agent");
        let executable = package_dir.join("bin/agent.js");
        std::fs::create_dir_all(executable.parent().expect("bin directory"))
            .expect("package directory");
        std::fs::write(&executable, "cached agent").expect("cached executable");
        for (version, ceiling) in [
            ("1.2.3", "1.2.3"),
            ("1.0.0", "1.2.3"),
            ("1.2.3-beta.1", "1.2.3-beta.2"),
        ] {
            agent.package = format!("@scope/agent@{ceiling}").into();
            std::fs::write(
                package_dir.join("package.json"),
                format!(r#"{{"version":"{version}","bin":{{"agent":"bin/agent.js"}}}}"#),
            )
            .expect("cached manifest");
            let command = agent
                .get_command(
                    vec!["--extra".into()],
                    HashMap::from_iter([("PRECEDENCE".into(), "extra".into())]),
                    &mut cx.to_async(),
                )
                .await
                .expect("healthy cached launch")
                .command;
            assert_eq!(command.path, node);
            assert_eq!(
                command.args,
                [
                    executable.to_string_lossy().into_owned(),
                    "--stdio".into(),
                    "--extra".into()
                ]
            );
            assert_eq!(
                command
                    .env
                    .as_ref()
                    .and_then(|env| env.get("PRECEDENCE"))
                    .map(String::as_str),
                Some("settings")
            );
            assert_eq!(
                std::fs::read_to_string(&executable).expect("cached executable"),
                "cached agent"
            );
        }
        assert_eq!(*requested.borrow(), [NpmCommandKind::BinaryPath; 3]);
        binary_allowed.set(false);
        let error = agent
            .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
            .await
            .expect_err("BinaryPath denied");
        assert!(matches!(
            error.downcast_ref::<ResourceAccessError>(),
            Some(ResourceAccessError::CommandDenied(_))
        ));
        binary_allowed.set(true);
        agent.package = "@scope/agent@1.2.3".into();

        std::fs::remove_file(&executable).expect("break the cached installation");
        requested.borrow_mut().clear();
        install_allowed.set(true);
        let first = agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async());
        let second = agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async());
        let (first, second) = futures::try_join!(first, second).expect("concurrent launch");
        assert_eq!(first.command, second.command);
        assert_eq!(
            *requested.borrow(),
            [
                NpmCommandKind::Install,
                NpmCommandKind::BinaryPath,
                NpmCommandKind::BinaryPath
            ]
        );

        for problem in [
            "missing",
            "newer-version",
            "prerelease",
            "manifest",
            "bin",
            "executable",
            "dependency",
            "tag",
            "range",
            "unversioned",
        ] {
            requested.borrow_mut().clear();
            install_allowed.set(false);
            let preserve_tree = matches!(
                problem,
                "newer-version" | "prerelease" | "tag" | "range" | "unversioned"
            );
            std::fs::write(
                package_dir.join("package.json"),
                r#"{"version":"1.2.3","bin":{"agent":"bin/agent.js"}}"#,
            )
            .expect("cached manifest");
            match problem {
                "missing" => std::fs::remove_dir_all(&package_dir).expect("remove package"),
                "newer-version" | "prerelease" => {
                    let version = if problem == "newer-version" {
                        "1.3.0"
                    } else {
                        "1.2.3-beta.1"
                    };
                    std::fs::write(
                        package_dir.join("package.json"),
                        format!(r#"{{"version":"{version}","bin":"bin/agent.js"}}"#),
                    )
                    .expect("mismatched manifest");
                }
                "manifest" => std::fs::write(package_dir.join("package.json"), "invalid json")
                    .expect("broken manifest"),
                "bin" => std::fs::write(package_dir.join("package.json"), r#"{"version":"1.2.3"}"#)
                    .expect("missing bin"),
                "executable" => std::fs::remove_file(&executable).expect("remove executable"),
                "dependency" => std::fs::create_dir_all(node_modules.join("@dependency/broken"))
                    .expect("incomplete dependency"),
                "tag" => agent.package = "@scope/agent@latest".into(),
                "range" => agent.package = "@scope/agent@^1.2.0".into(),
                "unversioned" => agent.package = "@scope/agent".into(),
                _ => unreachable!(),
            }
            let sentinel = node_modules.join("sentinel");
            std::fs::write(&sentinel, "preserve until approved").expect("sentinel");
            let error = agent
                .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
                .await
                .expect_err(problem);
            assert!(
                matches!(
                    error.downcast_ref::<ResourceAccessError>(),
                    Some(ResourceAccessError::CommandDenied(_))
                ),
                "{problem}: {error:#}"
            );
            assert_eq!(*requested.borrow(), [NpmCommandKind::Install], "{problem}");
            assert_eq!(
                std::fs::read_to_string(&sentinel).expect("denial must preserve cache"),
                "preserve until approved"
            );

            install_allowed.set(true);
            let command = agent
                .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
                .await
                .expect(problem)
                .command;
            assert_eq!(command.path, node);
            assert_eq!(
                command.args.first(),
                Some(&executable.to_string_lossy().into_owned())
            );
            assert_eq!(
                std::fs::read_to_string(&executable).expect("installed executable"),
                "repaired agent"
            );
            assert_eq!(sentinel.exists(), preserve_tree, "{problem}");
            assert_eq!(
                *requested.borrow(),
                [
                    NpmCommandKind::Install,
                    NpmCommandKind::Install,
                    NpmCommandKind::BinaryPath
                ]
            );

            agent.package = "@scope/agent@1.2.3".into();
        }
    }

    #[test]
    fn applies_registry_package_version_overrides() -> Result<()> {
        for spec in ["agent-package@2.9.0", "@scope/agent-package@2.9.0"] {
            let package = bounded_npm_package_spec(spec)?;
            assert_eq!(package.install_version(Some("2.7.0")), "2.7.0");
            assert_eq!(package.install_version(None), "0.0.0 - 2.9.0");
        }
        Ok(())
    }

    #[test]
    fn registry_auto_update_defaults_to_enabled_unless_pinned() -> Result<()> {
        for (content, enabled) in [
            (r#"{"type":"registry"}"#, true),
            (r#"{"type":"registry","auto_update":false}"#, false),
            (r#"{"type":"registry","package_version":"1.1.0"}"#, false),
            (
                r#"{"type":"registry","package_version":"1.1.0","auto_update":true}"#,
                true,
            ),
            (r#"{"type":"custom","command":"agent"}"#, false),
        ] {
            let settings: settings::CustomAgentServerSettings = serde_json::from_str(content)?;
            assert_eq!(
                CustomAgentServerSettings::from(settings).should_auto_update(),
                enabled,
                "{content}"
            );
        }
        Ok(())
    }

    #[test]
    fn detects_supported_archive_suffixes() -> Result<()> {
        for (suffix, kind) in [
            ("ZIP?download=1", AssetKind::Zip),
            ("tar.gz", AssetKind::TarGz),
            ("tgz#download", AssetKind::TarGz),
            ("tar.bz2?download=1#latest", AssetKind::TarBz2),
            ("tbz2", AssetKind::TarBz2),
        ] {
            let url = format!("https://example.com/agent.{suffix}");
            assert_eq!(registry_asset_for_url(&url)?, ServerAsset::Archive(kind));
        }
        Ok(())
    }

    #[test]
    fn detects_raw_binary_archive_urls() -> Result<()> {
        for (path, name) in [
            ("cli/agent", "agent"),
            ("agent.exe", "agent.exe"),
            ("agent%20binary?download=1#latest", "agent binary"),
        ] {
            let url = format!("https://example.com/{path}");
            assert_eq!(
                registry_asset_for_url(&url)?,
                ServerAsset::RawBinary(name.into())
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_binary_names_and_unsupported_archives() {
        for path in [
            "",
            "a%2F..%2Fevil",
            "a%5Cevil",
            "%2E%2E",
            "agent.tar.xz",
            "agent.dmg",
            "agent.pkg",
            "agent.deb",
            "agent.rpm",
            "agent.msi",
            "agent.AppImage",
        ] {
            let url = format!("https://example.com/{path}");
            assert!(registry_asset_for_url(&url).is_err(), "{url}");
        }
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_raw_binary_checksum_invalidates_unverified_cache_and_blocks_mismatch(
        cx: &mut TestAppContext,
    ) {
        use sha2::{Digest, Sha256};

        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().expect("installation directory");
        let installation_dir = temp_dir.path().join("agent");
        let mut unverified = make_registry_archive_agent(
            cx,
            installation_dir.clone(),
            static_http_client(b"unverified agent".to_vec()),
            None,
        );
        let old_command = unverified
            .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
            .await
            .expect("install without a checksum")
            .command;
        cx.run_until_parked();

        let contents = b"verified agent";
        let mut agent = make_registry_archive_agent(
            cx,
            installation_dir,
            static_http_client(b"unexpected agent".to_vec()),
            Some(format!("{:X}", Sha256::digest(contents))),
        );
        let error = agent
            .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
            .await
            .expect_err("the unverified installation must not satisfy the checksum");
        assert!(
            error.to_string().contains("SHA-256 mismatch"),
            "unexpected error: {error:#}"
        );
        assert_eq!(
            std::fs::read(&old_command.path).expect("previous installation preserved"),
            b"unverified agent"
        );

        agent.http_client = static_http_client(contents.to_vec());
        let command = agent
            .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
            .await
            .expect("retry with matching checksum")
            .command;
        cx.run_until_parked();
        assert_ne!(command.path, old_command.path);
        assert_eq!(
            std::fs::read(command.path).expect("verified agent"),
            contents
        );
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_archive_version_is_installed_once_by_concurrent_launches(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let download_count = Arc::new(AtomicUsize::new(0));
        let http_client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let download_count = download_count.clone();
            move |_| {
                download_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(Response::builder()
                        .status(200)
                        .body(AsyncBody::from(b"agent".to_vec()))?)
                }
            }
        });
        let mut first_agent =
            make_registry_archive_agent(cx, installation_dir.clone(), http_client.clone(), None);
        let mut second_agent = make_registry_archive_agent(cx, installation_dir, http_client, None);

        let first = cx.update(|cx| {
            first_agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
        });
        let second = cx.update(|cx| {
            second_agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
        });
        let (first, second) = futures::join!(first, second);
        cx.run_until_parked();

        let first = first.expect("first launch");
        let second = second.expect("second launch");
        assert_eq!(first.command.path, second.command.path);
        assert!(first.installation_lease.is_some());
        assert!(second.installation_lease.is_some());
        assert_eq!(download_count.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn test_version_change_sends_notification(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(cx, vec![make_npx_agent("test-agent", "1.0.0")]);
        set_registry_settings(cx, &["test-agent"]);
        let store = create_agent_server_store(cx);

        // Verify the agent was registered with version 1.0.0.
        store.read_with(cx, |store, _| {
            let entry = store
                .external_agents
                .get(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            assert_eq!(
                entry.server.version().map(|v| v.to_string()),
                Some("1.0.0".to_string())
            );
        });

        // Set up a watch channel and store the tx on the agent.
        let (tx, mut rx) = watch::channel::<Option<String>>(None);
        store.update(cx, |store, _| {
            let entry = store
                .external_agents
                .get_mut(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            entry.server.set_new_version_available_tx(tx);
        });

        // Update the registry to version 2.0.0.
        registry.update(cx, |store, cx| {
            store.set_agents(vec![make_npx_agent("test-agent", "2.0.0")], cx);
        });
        cx.run_until_parked();

        // The watch channel should have received the new version.
        assert_eq!(rx.borrow().as_deref(), Some("2.0.0"));
    }

    #[gpui::test]
    fn test_same_version_preserves_tx(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(cx, vec![make_npx_agent("test-agent", "1.0.0")]);
        set_registry_settings(cx, &["test-agent"]);
        let store = create_agent_server_store(cx);

        let (tx, mut rx) = watch::channel::<Option<String>>(None);
        store.update(cx, |store, _| {
            let entry = store
                .external_agents
                .get_mut(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            entry.server.set_new_version_available_tx(tx);
        });

        // "Refresh" the registry with the same version.
        registry.update(cx, |store, cx| {
            store.set_agents(vec![make_npx_agent("test-agent", "1.0.0")], cx);
        });
        cx.run_until_parked();

        // No notification should have been sent.
        assert_eq!(rx.borrow().as_deref(), None);

        // The tx should have been transferred to the rebuilt agent entry.
        store.update(cx, |store, _| {
            let entry = store
                .external_agents
                .get_mut(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            assert!(
                entry.server.take_new_version_available_tx().is_some(),
                "tx should have been transferred to the rebuilt agent"
            );
        });
    }

    #[gpui::test]
    fn test_no_tx_stored_does_not_panic_on_version_change(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(cx, vec![make_npx_agent("test-agent", "1.0.0")]);
        set_registry_settings(cx, &["test-agent"]);
        let _store = create_agent_server_store(cx);

        // Update the registry without having stored any tx — should not panic.
        registry.update(cx, |store, cx| {
            store.set_agents(vec![make_npx_agent("test-agent", "2.0.0")], cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn test_multiple_agents_independent_notifications(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(
            cx,
            vec![
                make_npx_agent("agent-a", "1.0.0"),
                make_npx_agent("agent-b", "3.0.0"),
            ],
        );
        set_registry_settings(cx, &["agent-a", "agent-b"]);
        let store = create_agent_server_store(cx);

        let (tx_a, mut rx_a) = watch::channel::<Option<String>>(None);
        let (tx_b, mut rx_b) = watch::channel::<Option<String>>(None);
        store.update(cx, |store, _| {
            store
                .external_agents
                .get_mut(&AgentId::new("agent-a"))
                .expect("agent-a should be registered")
                .server
                .set_new_version_available_tx(tx_a);
            store
                .external_agents
                .get_mut(&AgentId::new("agent-b"))
                .expect("agent-b should be registered")
                .server
                .set_new_version_available_tx(tx_b);
        });

        // Update only agent-a to a new version; agent-b stays the same.
        registry.update(cx, |store, cx| {
            store.set_agents(
                vec![
                    make_npx_agent("agent-a", "2.0.0"),
                    make_npx_agent("agent-b", "3.0.0"),
                ],
                cx,
            );
        });
        cx.run_until_parked();

        // agent-a should have received a notification.
        assert_eq!(rx_a.borrow().as_deref(), Some("2.0.0"));

        // agent-b should NOT have received a notification.
        assert_eq!(rx_b.borrow().as_deref(), None);

        // agent-b's tx should have been transferred.
        store.update(cx, |store, _| {
            assert!(
                store
                    .external_agents
                    .get_mut(&AgentId::new("agent-b"))
                    .expect("agent-b should be registered")
                    .server
                    .take_new_version_available_tx()
                    .is_some(),
                "agent-b tx should have been transferred"
            );
        });
    }
}
