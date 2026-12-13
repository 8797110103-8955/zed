use std::collections::HashSet;
use std::mem;
use std::path::Path;

use editor::Editor;
use file_icons::FileIcons;
use gpui::{
    App, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Global, IntoElement,
    ParentElement, Render, Styled, Subscription, Task, WeakEntity, Window, div,
};
use language::{Buffer, BufferEvent};
use multi_buffer::MultiBuffer;
use project::ProjectPath;
use ui::{Tooltip, prelude::*};
use workspace::item::{Item, ItemHandle};
use workspace::notifications::NotifyResultExt;
use workspace::{Pane, Workspace};

use crate::{OpenFollowingPreview, OpenPreview, OpenPreviewToTheSide};

#[path = "svg_preview_zoom.rs"]
mod zoom;

use zoom::{SvgPreviewImage, SvgPreviewZoom};

/// Editors the user switched to from a preview, which must not be turned back
/// into previews when they are added to a pane.
#[derive(Default)]
struct SourceModeEditors(HashSet<EntityId>);

impl Global for SourceModeEditors {}

pub struct SvgPreviewView {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    mode: SvgPreviewMode,
    buffer: Option<Entity<Buffer>>,
    current_svg: Option<Result<SvgPreviewImage, SharedString>>,
    zoom: SvgPreviewZoom,
    _refresh: Task<()>,
    _buffer_subscription: Option<Subscription>,
    _workspace_subscription: Option<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvgPreviewMode {
    /// The preview will always show the contents of the provided editor.
    Default,
    /// The preview will "follow" the last active editor of an SVG file.
    Follow,
}

impl SvgPreviewView {
    pub fn new(
        mode: SvgPreviewMode,
        active_buffer: Entity<MultiBuffer>,
        workspace_handle: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let workspace_subscription = if mode == SvgPreviewMode::Follow
                && let Some(workspace) = workspace_handle.upgrade()
            {
                Some(Self::subscribe_to_workspace(workspace, window, cx))
            } else {
                None
            };

            let buffer = active_buffer.read_with(cx, |buffer, _cx| buffer.as_singleton());

            let subscription = buffer
                .as_ref()
                .map(|buffer| Self::create_buffer_subscription(buffer, window, cx));

            let mut this = Self {
                focus_handle: cx.focus_handle(),
                workspace: workspace_handle,
                mode,
                buffer,
                current_svg: None,
                zoom: SvgPreviewZoom::default(),
                _buffer_subscription: subscription,
                _workspace_subscription: workspace_subscription,
                _refresh: Task::ready(()),
            };
            this.render_image(window, cx);

            this
        })
    }

    fn subscribe_to_workspace(
        workspace: Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            &workspace,
            window,
            move |this: &mut SvgPreviewView, workspace, event: &workspace::Event, window, cx| {
                if let workspace::Event::ActiveItemChanged = event {
                    let workspace = workspace.read(cx);
                    if let Some(active_item) = workspace.active_item(cx)
                        && let Some(buffer) = active_item.downcast::<MultiBuffer>()
                        && Self::is_svg_file(&buffer, cx)
                    {
                        let Some(buffer) = buffer.read(cx).as_singleton() else {
                            return;
                        };
                        if this.buffer.as_ref() != Some(&buffer) {
                            this._buffer_subscription =
                                Some(Self::create_buffer_subscription(&buffer, window, cx));
                            this.buffer = Some(buffer);
                            this.render_image(window, cx);
                            cx.notify();
                        }
                    } else {
                        this.buffer = None;
                        this._buffer_subscription = None;
                        this._refresh = Task::ready(());
                        this.set_current(None, window, cx);
                    }
                }
            },
        )
    }

    fn render_image(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(buffer) = self.buffer.as_ref() else {
            return;
        };
        let renderer = cx.svg_renderer();
        let content = buffer.read(cx).snapshot();
        let scale = self.zoom.begin_source_load();
        let background_task = cx.background_spawn(async move {
            SvgPreviewImage::from_source(&renderer, content.text().as_bytes(), scale)
        });

        self._refresh = cx.spawn_in(window, async move |this, cx| {
            let result = background_task.await;

            this.update_in(cx, |view, window, cx| {
                view.zoom.finish_source_load();
                let current = result.map_err(|error| error.to_string().into());
                view.set_current(Some(current), window, cx);
            })
            .ok();
        });
    }

    pub fn open_for_project_path(
        project_path: ProjectPath,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let open_buffer = workspace
            .project()
            .update(cx, |project, cx| project.open_buffer(project_path, cx));

        cx.spawn_in(window, async move |workspace, cx| {
            let Some(buffer) = open_buffer
                .await
                .notify_workspace_async_err(workspace.clone(), cx)
            else {
                return;
            };

            workspace
                .update_in(cx, |workspace, window, cx| {
                    let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
                    let pane = workspace.active_pane().clone();
                    Self::open_preview_in_pane(workspace, buffer, pane, window, cx);
                })
                .ok();
        })
        .detach();
    }

    fn set_current(
        &mut self,
        image: Option<Result<SvgPreviewImage, SharedString>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Ok(image)) = mem::replace(&mut self.current_svg, image) {
            window.drop_image(image.image).ok();
        }
        cx.notify();
    }

    fn find_existing_preview_item_idx(
        pane: &Pane,
        buffer: &Entity<MultiBuffer>,
        cx: &App,
    ) -> Option<usize> {
        let buffer_id = buffer.read(cx).as_singleton()?.entity_id();
        pane.items_of_type::<SvgPreviewView>()
            .find(|view| {
                view.read(cx)
                    .buffer
                    .as_ref()
                    .is_some_and(|buffer| buffer.entity_id() == buffer_id)
            })
            .and_then(|view| pane.index_for_item(&view))
    }

    pub fn resolve_active_item_as_svg_buffer(
        workspace: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<MultiBuffer>> {
        workspace
            .active_item(cx)?
            .act_as::<MultiBuffer>(cx)
            .filter(|buffer| Self::is_svg_file(&buffer, cx))
    }

    fn create_svg_view(
        mode: SvgPreviewMode,
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<SvgPreviewView> {
        let workspace_handle = workspace.weak_handle();
        SvgPreviewView::new(mode, buffer, workspace_handle, window, cx)
    }

    fn create_buffer_subscription(
        buffer: &Entity<Buffer>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            buffer,
            window,
            move |this, _buffer, event: &BufferEvent, window, cx| match event {
                BufferEvent::Edited { .. } | BufferEvent::Saved => {
                    this.render_image(window, cx);
                }
                _ => {}
            },
        )
    }

    pub fn is_svg_path(path: &Path) -> bool {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
    }

    pub fn is_svg_file(buffer: &Entity<MultiBuffer>, cx: &App) -> bool {
        buffer
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| Self::is_svg_path(Path::new(file.file_name(cx))))
    }

    pub fn open_preview_in_pane(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        Self::activate_or_add_preview(workspace, buffer, pane, true, window, cx);
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        origin_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
        Self::activate_or_add_preview(workspace, buffer, target_pane, false, window, cx);
    }

    fn activate_or_add_preview(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing_view_idx = Self::find_existing_preview_item_idx(pane.read(cx), &buffer, cx);
        if let Some(existing_view_idx) = existing_view_idx {
            pane.update(cx, |pane, cx| {
                pane.activate_item(existing_view_idx, focus, focus, window, cx);
            });
        } else {
            let view =
                Self::create_svg_view(SvgPreviewMode::Default, workspace, buffer, window, cx);
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view), focus, focus, None, window, cx)
            });
        }
        cx.notify();
    }

    /// Replaces this preview with a regular editor for the same buffer.
    fn show_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(buffer), Some(workspace)) = (self.buffer.clone(), self.workspace.upgrade())
        else {
            return;
        };
        let preview_id = cx.entity_id();
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let Some(pane) = workspace.pane_for_item_id(preview_id) else {
                    return;
                };
                let project = workspace.project().clone();
                let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                cx.default_global::<SourceModeEditors>()
                    .0
                    .insert(editor.entity_id());
                Self::replace_pane_item(&pane, preview_id, Box::new(editor), true, window, cx);
            });
        });
    }

    fn replace_pane_item(
        pane: &Entity<Pane>,
        old_item_id: EntityId,
        new_item: Box<dyn ItemHandle>,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        pane.update(cx, |pane, cx| {
            let index = pane.items().position(|item| item.item_id() == old_item_id);
            let is_active = pane
                .active_item()
                .is_some_and(|item| item.item_id() == old_item_id);
            let was_preview = pane.is_active_preview_item(old_item_id);
            let new_item_id = new_item.item_id();
            pane.add_item_inner(new_item, focus, focus, is_active, index, window, cx);
            if was_preview {
                pane.replace_preview_item_id(new_item_id, window, cx);
            } else {
                pane.remove_item(old_item_id, false, false, window, cx);
            }
        });
    }

    /// Shows SVG files as a preview by default when an editor for one is
    /// opened in a pane.
    fn preview_added_svg_editor(
        workspace: &mut Workspace,
        item: &dyn ItemHandle,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if item.downcast::<Editor>().is_none()
            || item.is_dirty(cx)
            || cx
                .try_global::<SourceModeEditors>()
                .is_some_and(|editors| editors.0.contains(&item.item_id()))
        {
            return;
        }
        let Some(buffer) = item.act_as::<MultiBuffer>(cx) else {
            return;
        };
        if !Self::is_svg_file(&buffer, cx) {
            return;
        }
        let Some(pane) = workspace.pane_for(item) else {
            return;
        };
        let focus = item.item_focus_handle(cx).contains_focused(window, cx);

        if let Some(existing_index) =
            Self::find_existing_preview_item_idx(pane.read(cx), &buffer, cx)
        {
            let item_id = item.item_id();
            pane.update(cx, |pane, cx| {
                pane.activate_item(existing_index, focus, focus, window, cx);
                pane.remove_item(item_id, false, false, window, cx);
            });
            return;
        }

        let view = Self::create_svg_view(SvgPreviewMode::Default, workspace, buffer, window, cx);
        Self::replace_pane_item(&pane, item.item_id(), Box::new(view), focus, window, cx);
    }

    pub fn register(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        cx.subscribe_in(
            &cx.entity(),
            window,
            |workspace, _, event: &workspace::Event, window, cx| {
                if let workspace::Event::ItemAdded { item } = event {
                    Self::preview_added_svg_editor(workspace, item.as_ref(), window, cx);
                }
            },
        )
        .detach();

        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(item) = workspace.item_for_action(window, cx)
                && let Some(buffer) = item.act_as::<MultiBuffer>(cx)
                && Self::is_svg_file(&buffer, cx)
                && let Some(pane) = workspace.pane_for_item_id(item.item_id())
            {
                Self::open_preview_in_pane(workspace, buffer, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(buffer) = Self::resolve_active_item_as_svg_buffer(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, buffer, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenFollowingPreview, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_svg_buffer(workspace, cx)
                && Self::is_svg_file(&editor, cx)
            {
                let view =
                    Self::create_svg_view(SvgPreviewMode::Follow, workspace, editor, window, cx);
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.add_item(Box::new(view), true, true, None, window, cx)
                });
                cx.notify();
            }
        });
    }
}

impl Render for SvgPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let is_fit = self.is_fit();
        // Occluding keeps clicks on the toolbar from starting a drag or zoom in
        // the preview underneath.
        let toolbar = h_flex()
            .occlude()
            .absolute()
            .top_2()
            .right_2()
            .gap_0p5()
            .p_0p5()
            .rounded_md()
            .border_1()
            .border_color(colors.border_variant)
            .bg(colors.elevated_surface_background)
            .when(self.mode == SvgPreviewMode::Default, |this| {
                this.child(
                    IconButton::new("svg-preview-show-source", IconName::Eye)
                        .icon_size(IconSize::Small)
                        .toggle_state(true)
                        .selected_icon_color(Color::Accent)
                        .tooltip(Tooltip::text("Show Source"))
                        .on_click(cx.listener(|this, _, window, cx| this.show_source(window, cx))),
                )
            })
            .when(self.image_size().is_some(), |this| {
                this.child(
                    IconButton::new("svg-preview-fit", IconName::Maximize)
                        .icon_size(IconSize::Small)
                        .toggle_state(is_fit)
                        .selected_icon_color(Color::Accent)
                        .tooltip(Tooltip::text(if is_fit {
                            "Restore Previous Size"
                        } else {
                            "Fit to View"
                        }))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_fit(cx))),
                )
            });

        v_flex()
            .id("SvgPreview")
            .key_context("SvgPreview")
            .track_focus(&self.focus_handle(cx))
            .size_full()
            .relative()
            .bg(colors.editor_background)
            .flex()
            .justify_center()
            .items_center()
            .map(|this| match &self.current_svg {
                Some(Ok(_)) => this.child(self.render_zoomed_image(cx)),
                Some(Err(error)) => this.child(div().p_4().child(error.clone()).into_any_element()),
                None => this.child(div().p_4().child("No SVG file selected")),
            })
            .child(toolbar)
    }
}

impl Focusable for SvgPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for SvgPreviewView {}

impl Item for SvgPreviewView {
    type Event = ();

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        self.buffer
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .and_then(|file| FileIcons::get_icon(file.path().as_std_path(), cx))
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::Image)))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .as_ref()
            .and_then(|svg_path| svg_path.read(cx).file())
            .map(|name| format!("Preview {}", name.file_name(cx)).into())
            .unwrap_or_else(|| "SVG Preview".into())
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("svg preview: open")
    }

    fn to_item_events(_event: &Self::Event, _f: &mut dyn FnMut(workspace::item::ItemEvent)) {}
}
