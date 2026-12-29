use std::ops::Range;

use client::zed_urls;
use collections::HashMap;
use editor::Editor;
use fs::Fs;
use futures::future::join_all;
use gpui::{
    Anchor, AppContext as _, ClipboardItem, Entity, EventEmitter, Focusable, Point, Task,
    UniformListScrollHandle, WeakEntity, point, uniform_list,
};
use project::agent_registry_store::RegistryNpxPackageUpdated;
use project::agent_server_store::{
    AllAgentServersSettings, CustomAgentServerSettings, split_npm_package_spec,
};
use project::{AgentRegistryStore, RegistryAgent};
use settings::{Settings, SettingsStore, update_settings_file};
use ui::{ContextMenu, PopoverMenu, ScrollableHandle, WithScrollbar, prelude::*};
use util::ResultExt as _;
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
    workspace_error::PortalError,
};

use crate::agent_version_selector::{AgentVersionSelector, AgentVersionSelectorDelegate};
use crate::ui::registry::{self, RegistryAction, RegistryCard, RegistryFilter, RegistryPage};

const TITLE: &str = "ACP Registry";

pub struct AgentRegistryPage {
    workspace: Option<WeakEntity<Workspace>>,
    registry_store: Entity<AgentRegistryStore>,
    list: UniformListScrollHandle,
    registry_agents: Vec<RegistryAgent>,
    filtered_registry_indices: Vec<usize>,
    installed_versions: HashMap<String, SharedString>,
    installed_versions_task: Option<Task<()>>,
    query_editor: Entity<Editor>,
    filter: RegistryFilter,
    _subscriptions: Vec<gpui::Subscription>,
}

impl AgentRegistryPage {
    pub fn new(
        workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let registry_store = AgentRegistryStore::global(cx);
        let query_editor = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_placeholder_text("Search agents...", window, cx);
            input
        });
        let subscriptions = vec![
            cx.subscribe(&query_editor, |this, _, event, cx| {
                if matches!(event, editor::EditorEvent::Edited { .. }) {
                    this.filters_changed(cx);
                }
            }),
            cx.observe(&registry_store, |this, _, cx| {
                this.reload_registry_agents(cx);
            }),
            cx.subscribe(
                &registry_store,
                |this, _, _: &RegistryNpxPackageUpdated, cx| {
                    this.refresh_installed_versions(cx);
                },
            ),
            cx.observe_global::<SettingsStore>(|this, cx| {
                this.refresh_installed_versions(cx);
                this.filter_registry_agents(cx);
            }),
        ];
        let mut this = Self {
            workspace,
            registry_store,
            list: UniformListScrollHandle::new(),
            registry_agents: Vec::new(),
            filtered_registry_indices: Vec::new(),
            installed_versions: HashMap::default(),
            installed_versions_task: None,
            query_editor,
            filter: RegistryFilter::All,
            _subscriptions: subscriptions,
        };
        this.reload_registry_agents(cx);
        this.registry_store
            .update(cx, |store, cx| store.refresh(cx));
        this
    }

    fn reload_registry_agents(&mut self, cx: &mut Context<Self>) {
        self.registry_agents = self.registry_store.read(cx).agents().to_vec();
        self.registry_agents.sort_by_cached_key(|agent| {
            (
                agent.name().to_lowercase(),
                agent.id().as_ref().to_lowercase(),
            )
        });
        self.refresh_installed_versions(cx);
        self.filter_registry_agents(cx);
    }

    fn refresh_installed_versions(&mut self, cx: &mut Context<Self>) {
        let settings = AllAgentServersSettings::get_global(cx);
        let agents: Vec<_> = self
            .registry_agents
            .iter()
            .filter_map(|agent| match agent {
                RegistryAgent::Npx(agent)
                    if matches!(
                        settings.get(agent.metadata.id.as_ref()),
                        Some(CustomAgentServerSettings::Registry { .. })
                    ) =>
                {
                    Some(agent.clone())
                }
                _ => None,
            })
            .collect();

        let versions = cx.background_spawn(async move {
            join_all(agents.into_iter().map(|agent| async move {
                let version = agent.installed_version().await.log_err().flatten()?;
                Some((
                    agent.metadata.id.to_string(),
                    SharedString::from(format!("v{version}")),
                ))
            }))
            .await
            .into_iter()
            .flatten()
            .collect()
        });
        self.installed_versions_task = Some(cx.spawn(async move |this, cx| {
            let versions = versions.await;
            this.update(cx, |this, cx| {
                this.installed_versions = versions;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn filters_changed(&mut self, cx: &mut Context<Self>) {
        self.list.set_offset(point(px(0.), px(0.)));
        self.filter_registry_agents(cx);
    }

    fn search_query(&self, cx: &App) -> Option<String> {
        let search = self.query_editor.read(cx).text(cx);
        (!search.trim().is_empty()).then_some(search)
    }

    fn filter_registry_agents(&mut self, cx: &mut Context<Self>) {
        let search = self.search_query(cx).map(|search| search.to_lowercase());
        let settings = AllAgentServersSettings::get_global(cx);
        self.filtered_registry_indices = self
            .registry_agents
            .iter()
            .enumerate()
            .filter(|(_, agent)| {
                self.filter
                    .matches(settings.contains_key(agent.id().as_ref()))
                    && search.as_deref().is_none_or(|query| {
                        agent.id().as_ref().to_lowercase().contains(query)
                            || agent.name().to_lowercase().contains(query)
                            || agent.description().to_lowercase().contains(query)
                    })
            })
            .map(|(index, _)| index)
            .collect();

        cx.notify();
    }

    fn render_empty_state(&self, cx: &Context<Self>) -> Div {
        let store = self.registry_store.read(cx);
        let error = store.fetch_error();
        let message = if store.is_fetching() {
            "Loading registry..."
        } else if error.is_some() {
            "Failed to load the agent registry. Please check your connection and try again."
        } else {
            match (self.filter, self.search_query(cx).is_some()) {
                (RegistryFilter::All, false) => "No agents available.",
                (RegistryFilter::All, true) => "No agents match your search.",
                (RegistryFilter::Installed, false) => "No installed agents.",
                (RegistryFilter::Installed, true) => "No installed agents match your search.",
                (RegistryFilter::NotInstalled, false) => "No uninstalled agents.",
                (RegistryFilter::NotInstalled, true) => "No uninstalled agents match your search.",
            }
        };

        registry::empty_state(
            message,
            error,
            cx.listener(|this, _, _, cx| {
                this.registry_store
                    .update(cx, |store, cx| store.refresh(cx))
            }),
        )
    }

    fn render_agents(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<RegistryCard> {
        range
            .filter_map(|index| self.filtered_registry_indices.get(index))
            .filter_map(|&index| self.registry_agents.get(index))
            .map(|agent| self.registry_card(agent, cx))
            .collect()
    }

    fn registry_card(&self, agent: &RegistryAgent, cx: &mut Context<Self>) -> RegistryCard {
        let id = agent.id();
        let icon = match agent.icon_path() {
            Some(icon_path) => Icon::from_external_svg(icon_path.clone()),
            None => Icon::new(IconName::Sparkle),
        };
        let links = [
            (
                "repo",
                IconName::Github,
                "Visit Agent Repository",
                agent.repository(),
            ),
            (
                "website",
                IconName::Link,
                "Visit Agent Website",
                agent.website(),
            ),
            (
                "license",
                IconName::FileTextOutlined,
                "View Agent License or Terms of Service",
                agent.license_url(),
            ),
        ]
        .into_iter()
        .filter_map(|(kind, icon, tooltip, url)| {
            url.map(|url| registry::link_button(format!("agent-{kind}-{id}"), icon, tooltip, url))
        })
        .collect();
        let package = match agent {
            RegistryAgent::Npx(agent) => Some(agent.package.to_string()),
            RegistryAgent::Binary(_) => None,
        };
        let agent_id = agent.id().to_string();
        let weak_self = cx.entity().downgrade();
        let context_menu_button_id = SharedString::from(format!("agent-menu-{}", agent.id()));
        let context_menu = PopoverMenu::new(context_menu_button_id.clone())
            .trigger(
                IconButton::new(context_menu_button_id, IconName::Ellipsis)
                    .icon_size(IconSize::Small),
            )
            .anchor(Anchor::TopRight)
            .offset(Point {
                x: px(0.0),
                y: px(2.0),
            })
            .menu(move |window, cx| {
                let agent_id = agent_id.clone();
                let package = package.clone();
                let this = weak_self.upgrade()?;
                Some(ContextMenu::build(
                    window,
                    cx,
                    move |mut menu, window, cx| {
                        if let Some(package) = package {
                            let agent_id = agent_id.clone();
                            menu = menu.entry(
                                "Install Another Version...",
                                None,
                                window.handler_for(&this, {
                                    move |this: &mut AgentRegistryPage, window, cx| {
                                        this.show_agent_version_list(
                                            agent_id.clone(),
                                            package.clone(),
                                            window,
                                            cx,
                                        );
                                    }
                                }),
                            );
                        }
                        if let Some(settings @ CustomAgentServerSettings::Registry { .. }) =
                            AllAgentServersSettings::get_global(cx).get(&agent_id)
                        {
                            let auto_update = settings.should_auto_update();
                            let agent_id = agent_id.clone();
                            menu = menu.entry(
                                if auto_update {
                                    "Disable Auto Update"
                                } else {
                                    "Enable Auto Update"
                                },
                                None,
                                move |_, cx| {
                                    let fs = <dyn Fs>::global(cx);
                                    let agent_id = agent_id.clone();
                                    update_settings_file(fs, cx, move |settings, _| {
                                        let Some(agents) = settings.agent_servers.as_mut() else {
                                            return;
                                        };
                                        let Some(key) =
                                            AllAgentServersSettings::registry_settings_key(
                                                agents, &agent_id,
                                            )
                                            .map(str::to_owned)
                                        else {
                                            return;
                                        };
                                        if let Some(
                                            settings::CustomAgentServerSettings::Registry {
                                                auto_update: setting,
                                                package_version,
                                                ..
                                            },
                                        ) = agents.get_mut(&key)
                                        {
                                            *setting = Some(!auto_update);
                                            if !auto_update {
                                                *package_version = None;
                                            }
                                        }
                                    });
                                },
                            );
                        }
                        menu.entry("Copy Agent ID", None, move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(agent_id.clone()));
                        })
                    },
                ))
            });

        let version = if matches!(agent, RegistryAgent::Npx(_))
            && matches!(
                AllAgentServersSettings::get_global(cx).get(id.as_ref()),
                Some(CustomAgentServerSettings::Registry { .. })
            ) {
            self.installed_versions
                .get(id.as_ref())
                .cloned()
                .unwrap_or_else(|| "Version unavailable".into())
        } else {
            format!("v{}", agent.version()).into()
        };
        RegistryCard {
            id: id.0.clone(),
            name: agent.name().clone(),
            version,
            version_error: self.registry_store.read(cx).auto_update_error(id).cloned(),
            description: agent.description().clone(),
            icon,
            warning: (!agent.supports_current_platform())
                .then_some("Not supported on this platform"),
            action: Self::install_button(agent, cx),
            links,
            menu: Some(context_menu.into_any_element()),
        }
    }

    fn show_agent_version_list(
        &mut self,
        agent_id: String,
        package: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let agent_servers = workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .clone();

        cx.spawn_in(window, async move |_, cx| {
            let (package_name, _) = split_npm_package_spec(&package);
            let package_info = agent_servers
                .update(cx, |store, cx| {
                    store.registry_package_info(agent_id.clone(), package_name.into(), cx)
                })
                .await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let workspace_handle = cx.weak_entity();
                workspace.toggle_modal(window, cx, |window, cx| {
                    let delegate = AgentVersionSelectorDelegate::new(
                        cx.entity().downgrade(),
                        package_info.versions,
                        move |version, window, cx| {
                            let install = agent_servers.update(cx, |store, cx| {
                                store.install_registry_npx_version(agent_id.clone(), version, cx)
                            });
                            let workspace = workspace_handle.clone();
                            let agent_id = agent_id.clone();
                            window
                                .spawn(cx, async move |cx| match install.await {
                                    Ok(()) => cx.update(|window, cx| {
                                        window.dispatch_action(
                                            Box::new(zed_actions::agent::SelectAgent {
                                                agent: agent_id,
                                            }),
                                            cx,
                                        );
                                    }),
                                    Err(error) => workspace.update(cx, |workspace, cx| {
                                        workspace.show_error(
                                            PortalError::new(format!(
                                                "Failed to install {agent_id}: {error:#}"
                                            )),
                                            cx,
                                        );
                                    }),
                                })
                                .detach_and_log_err(cx);
                        },
                    );
                    AgentVersionSelector::new(delegate, window, cx)
                });
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn install_button(agent: &RegistryAgent, cx: &App) -> Button {
        let agent_id = agent.id().0.clone();
        let button_id = format!("install-agent-{agent_id}");
        if !agent.supports_current_platform() {
            return RegistryAction::Unavailable.button(button_id);
        }

        match AllAgentServersSettings::get_global(cx).get(agent_id.as_ref()) {
            None => RegistryAction::Install
                .button(button_id)
                .on_click(move |_, window, cx| {
                    update_settings_file(<dyn Fs>::global(cx), cx, {
                        let agent_id = agent_id.to_string();
                        move |settings, _| {
                            settings
                                .agent_servers
                                .get_or_insert_default()
                                .entry(agent_id)
                                .or_insert_with(agent_servers::default_registry_agent_settings);
                        }
                    });
                    window.dispatch_action(
                        Box::new(zed_actions::agent::SelectAgent {
                            agent: agent_id.to_string(),
                        }),
                        cx,
                    );
                }),
            Some(CustomAgentServerSettings::Registry { .. }) => RegistryAction::Remove
                .button(button_id)
                .on_click(move |_, _, cx| {
                    let agent_id = agent_id.clone();
                    update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
                        if let Some(agent_servers) = settings.agent_servers.as_mut()
                            && let Some(key) = AllAgentServersSettings::registry_settings_key(
                                agent_servers,
                                agent_id.as_ref(),
                            )
                            .map(str::to_owned)
                        {
                            agent_servers.remove(&key);
                        }
                    });
                }),
            Some(CustomAgentServerSettings::Custom { .. }) => {
                RegistryAction::Installed.button(button_id)
            }
        }
    }
}

impl Render for AgentRegistryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = v_flex().px_4().size_full().overflow_y_hidden();
        let count = self.filtered_registry_indices.len();
        let content = if count == 0 {
            body.child(self.render_empty_state(cx)).into_any_element()
        } else {
            body.child(
                uniform_list("registry-entries", count, cx.processor(Self::render_agents))
                    .flex_grow_1()
                    .pb_4()
                    .track_scroll(&self.list),
            )
            .vertical_scrollbar_for(&self.list, window, cx)
            .into_any_element()
        };
        RegistryPage {
            title: TITLE,
            learn_more_url: zed_urls::acp_registry_blog,
            query_editor: self.query_editor.clone(),
            filters: self.filter.buttons(cx, |this, filter, cx| {
                this.filter = filter;
                this.filters_changed(cx);
            }),
            content,
        }
    }
}

impl EventEmitter<ItemEvent> for AgentRegistryPage {}

impl Focusable for AgentRegistryPage {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.query_editor.read(cx).focus_handle(cx)
    }
}

impl Item for AgentRegistryPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        TITLE.into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("ACP Registry Page Opened")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::UpdateGlobal as _;
    use project::agent_registry_store::{RegistryAgentMetadata, RegistryBinaryAgent};

    #[gpui::test]
    fn registry_actions_follow_search_and_settings(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        cx.update(|cx| {
            let agents = ["available", "managed", "manual", "unsupported"].map(|name| {
                RegistryAgent::Binary(RegistryBinaryAgent {
                    metadata: RegistryAgentMetadata {
                        id: name.into(),
                        name: name.into(),
                        description: format!("Description of {name}").into(),
                        version: "1.0".into(),
                        repository: None,
                        website: Some(format!("https://example.test/{name}").into()),
                        license_url: None,
                        icon_path: None,
                    },
                    targets: Default::default(),
                    supports_current_platform: name != "unsupported",
                })
            });
            AgentRegistryStore::init_test_global(cx, agents.into());
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"agent_servers": {
                            "managed": {"type": "registry"},
                            "manual": {"type": "custom", "command": "custom"}
                        }}"#,
                        cx,
                    )
                    .expect("agent settings");
            });
        });
        let (page, cx) = cx.add_window_view(|window, cx| AgentRegistryPage::new(None, window, cx));
        cx.simulate_accessibility_activation();
        for (query, expected) in [
            ("available", "Install"),
            ("MANAGED", "Remove"),
            ("unsupported", "Unavailable"),
            ("manual", "Installed"),
        ] {
            page.update_in(cx, |page, window, cx| {
                page.query_editor
                    .update(cx, |editor, cx| editor.set_text(query, window, cx));
            });
            cx.run_until_parked();
            let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("registry"));
            assert_eq!(tree.matches("install-agent-").count(), 1, "{query}");
            assert!(tree.contains(&format!("\"{expected}\"")), "{query}: {tree}");
        }
        let website = cx.debug_bounds("ICON-Link").expect("agent website");
        cx.simulate_click(website.center(), gpui::Modifiers::default());
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://example.test/manual")
        );
    }
}
