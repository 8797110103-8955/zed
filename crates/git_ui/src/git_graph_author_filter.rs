use super::{CommitEntry, GitGraph, ItemEvent, LogOrder};
use collections::{HashMap, HashSet, IndexSet};
use editor::{Editor, EditorEvent};
use git::Oid;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, Context, Entity, FocusHandle, Focusable,
    Pixels, Rems, Role, ScrollHandle, ScrollStrategy, SharedString, Subscription,
    TextStyleRefinement, Toggled, Window, point, prelude::*, px, size,
};
use project::git_store::Repository;
use std::rc::Rc;
use ui::{Checkbox, Divider, ElevationIndex, TextSize, Tooltip, WithScrollbar, prelude::*};

const ROW_HEIGHT: Rems = rems(2.);

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Author {
    name: SharedString,
    email: SharedString,
}

struct AuthorGroup {
    members: Vec<(Author, usize)>,
    count: usize,
}

impl AuthorGroup {
    fn state(&self, selected: &HashSet<Author>) -> ToggleState {
        let count = self
            .members
            .iter()
            .filter(|(author, _)| selected.contains(author))
            .count();
        if count == 0 {
            ToggleState::Unselected
        } else if count == self.members.len() {
            ToggleState::Selected
        } else {
            ToggleState::Indeterminate
        }
    }
}

#[derive(Default)]
struct AuthorSnapshot {
    commits: HashMap<Oid, Author>,
    groups: Vec<AuthorGroup>,
}

impl AuthorSnapshot {
    fn collect(commits: &[Rc<CommitEntry>], repository: &Repository) -> Self {
        let mut snapshot = Self::default();
        let mut counts = HashMap::default();
        for commit in commits {
            let sha = commit.data.sha;
            let Some(data) = repository.loaded_commit_data(sha) else {
                continue;
            };
            let author = Author {
                name: data.author_name.clone(),
                email: data.author_email.clone(),
            };
            *counts.entry(author.clone()).or_insert(0) += 1;
            snapshot.commits.insert(sha, author);
        }
        snapshot.groups = Self::group(counts);
        snapshot
    }

    fn group(counts: HashMap<Author, usize>) -> Vec<AuthorGroup> {
        fn root(parents: &mut [usize], mut index: usize) -> usize {
            while parents[index] != index {
                parents[index] = parents[parents[index]];
                index = parents[index];
            }
            index
        }

        let mut authors: Vec<_> = counts.into_iter().collect();
        authors.sort_unstable_by(|(first, _), (second, _)| first.cmp(second));
        let mut parents: Vec<_> = (0..authors.len()).collect();
        let mut names = HashMap::default();
        let mut emails = HashMap::default();
        for (index, (author, _)) in authors.iter().enumerate() {
            let same_name = names.insert(&author.name, index);
            let same_email = (!author.email.is_empty())
                .then(|| emails.insert(&author.email, index))
                .flatten();
            for other in same_name.into_iter().chain(same_email) {
                let first = root(&mut parents, other);
                let second = root(&mut parents, index);
                parents[first.max(second)] = first.min(second);
            }
        }

        let mut groups: Vec<AuthorGroup> = Vec::new();
        let mut group_indices = HashMap::default();
        for (index, (author, count)) in authors.into_iter().enumerate() {
            let group_index = *group_indices
                .entry(root(&mut parents, index))
                .or_insert_with(|| {
                    groups.push(AuthorGroup {
                        members: Vec::new(),
                        count: 0,
                    });
                    groups.len() - 1
                });
            groups[group_index].count += count;
            groups[group_index].members.push((author, count));
        }
        for group in &mut groups {
            group
                .members
                .sort_by_key(|(author, _)| author.name.eq_ignore_ascii_case(author.email.as_str()));
        }
        groups
    }
}

#[derive(Clone, Copy)]
pub(super) struct FilteredEdge {
    pub child_row: usize,
    pub parent_row: usize,
    pub child_lane: usize,
    pub parent_lane: usize,
    pub color: usize,
    pub skipped_commits: bool,
}

pub(super) struct FilteredCommits {
    pub rows: Vec<usize>,
    pub shas: HashSet<Oid>,
    pub edges: Vec<FilteredEdge>,
}

impl FilteredCommits {
    fn edges(&self, commits: &[Rc<CommitEntry>], order: LogOrder) -> Vec<FilteredEdge> {
        let Some((&first, &last)) = self.rows.first().zip(self.rows.last()) else {
            return Vec::new();
        };

        // Walk parents before children and share the results down hidden linear histories.
        let mut ancestors: HashMap<Oid, Rc<[usize]>> = HashMap::default();
        let mut edges = Vec::new();
        for offset in 0..=last - first {
            let index = if order == LogOrder::ReverseChronological {
                first + offset
            } else {
                last - offset
            };
            let commit = &commits[index];
            if let Ok(child_row) = self.rows.binary_search(&index) {
                let mut parents = HashMap::default();
                for parent in &commit.data.parents {
                    let skipped = !self.shas.contains(parent);
                    for &parent_row in ancestors
                        .get(parent)
                        .into_iter()
                        .flat_map(|rows| rows.iter())
                    {
                        parents
                            .entry(parent_row)
                            .and_modify(|previous| *previous &= skipped)
                            .or_insert(skipped);
                    }
                }
                let mut parents: Vec<_> = parents.into_iter().collect();
                parents.sort_unstable();
                edges.extend(parents.into_iter().map(|(parent_row, skipped_commits)| {
                    let parent = &commits[self.rows[parent_row]];
                    FilteredEdge {
                        child_row,
                        parent_row,
                        child_lane: commit.lane,
                        parent_lane: parent.lane,
                        color: if commit.lane > parent.lane {
                            commit.color_idx
                        } else {
                            parent.color_idx
                        },
                        skipped_commits,
                    }
                }));
                ancestors.insert(commit.data.sha, Rc::new([child_row]));
            } else {
                let mut parent_rows = commit
                    .data
                    .parents
                    .iter()
                    .filter_map(|parent| ancestors.get(parent));
                if let Some(first_parent) = parent_rows.next() {
                    let rows = if let Some(second_parent) = parent_rows.next() {
                        first_parent
                            .iter()
                            .chain(second_parent.iter())
                            .chain(parent_rows.flat_map(|rows| rows.iter()))
                            .copied()
                            .collect::<IndexSet<_>>()
                            .into_iter()
                            .collect()
                    } else {
                        first_parent.clone()
                    };
                    ancestors.insert(commit.data.sha, rows);
                }
            }
        }
        edges
    }
}

pub(super) struct AuthorFilter {
    pub filtered: Option<FilteredCommits>,
    pub open: bool,
    snapshot: AuthorSnapshot,
    selected: HashSet<Author>,
    expanded: HashSet<Author>,
    trigger_focus: FocusHandle,
    search: Entity<Editor>,
    search_changed: bool,
    search_scroll_offset: Option<Pixels>,
    scroll: ScrollHandle,
    repository_observation: Option<Subscription>,
    snapshot_dirty: bool,
}

impl AuthorFilter {
    pub fn new(window: &mut Window, cx: &mut Context<GitGraph>) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search authors…", window, cx);
            editor.set_text_style_refinement(TextStyleRefinement {
                font_size: Some(TextSize::Small.rems(cx).into()),
                ..Default::default()
            });
            editor
        });
        cx.subscribe(&search, |graph, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                graph.author_filter.search_changed = true;
                cx.notify();
            }
        })
        .detach();
        Self {
            filtered: None,
            open: false,
            snapshot: AuthorSnapshot::default(),
            selected: HashSet::default(),
            expanded: HashSet::default(),
            trigger_focus: cx.focus_handle(),
            search,
            search_changed: false,
            search_scroll_offset: None,
            scroll: ScrollHandle::new(),
            repository_observation: None,
            snapshot_dirty: false,
        }
    }

    pub fn reset(&mut self) {
        self.close();
        self.filtered = None;
        self.snapshot = AuthorSnapshot::default();
        self.selected.clear();
        self.expanded.clear();
        self.search_scroll_offset = None;
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    pub fn close(&mut self) {
        self.open = false;
        self.search_changed = false;
        self.repository_observation = None;
    }

    pub fn commit_counts(&self) -> Option<(usize, usize)> {
        Some((
            self.filtered.as_ref()?.rows.len(),
            self.snapshot.commits.len(),
        ))
    }
}

impl GitGraph {
    pub(super) fn refresh_author_snapshot(&mut self, cx: &App) {
        let filter = &self.author_filter;
        if !filter.open || !filter.snapshot_dirty || !filter.selected.is_empty() {
            return;
        }
        if let Some(repository) = self.get_repository(cx) {
            self.author_filter.snapshot =
                AuthorSnapshot::collect(&self.graph_data.commits, repository.read(cx));
        }
        self.author_filter.snapshot_dirty = false;
    }

    fn update_author_filter(&mut self, window: &Window, cx: &mut Context<Self>) {
        let row_height = Self::row_height(window, cx);
        let table = self.table_interaction_state.read(cx);
        let offset = table.scroll_offset();
        let top_row = (-offset.y / row_height).max(0.).floor() as usize;
        let anchor = self.displayed_commit(top_row).map(|commit| commit.data.sha);
        let selected_was_visible = self.selected_entry_idx.is_some();

        let filter = &mut self.author_filter;
        filter.filtered = if filter.selected.is_empty() {
            filter.snapshot_dirty = true;
            None
        } else {
            let mut filtered = FilteredCommits {
                rows: Vec::new(),
                shas: HashSet::default(),
                edges: Vec::new(),
            };
            for (index, commit) in self.graph_data.commits.iter().enumerate() {
                let sha = commit.data.sha;
                if filter
                    .snapshot
                    .commits
                    .get(&sha)
                    .is_some_and(|author| filter.selected.contains(author))
                {
                    filtered.rows.push(index);
                    filtered.shas.insert(sha);
                }
            }
            filtered.edges = filtered.edges(&self.graph_data.commits, self.log_order);
            Some(filtered)
        };

        self.hovered_entry_idx = None;
        self.context_menu = None;
        self.selected_entry_idx = self
            .selected_commit_sha
            .and_then(|sha| self.row_for_sha(sha, cx));

        let anchor = anchor.and_then(|sha| self.graph_index_for_sha(sha, cx));
        let anchor_row = match (&self.author_filter.filtered, anchor) {
            (Some(filtered), Some(index)) => filtered.rows.partition_point(|&row| row < index),
            (None, Some(index)) => index,
            (_, None) => 0,
        }
        .min(self.displayed_commit_count().saturating_sub(1));
        let fractional_offset = offset.y + top_row as f32 * row_height;
        let table = self.table_interaction_state.read(cx);
        table.set_scroll_offset(point(
            offset.x,
            (fractional_offset - anchor_row as f32 * row_height).min(px(0.)),
        ));
        if let Some(row) = self.selected_entry_idx {
            if selected_was_visible {
                table
                    .scroll_handle
                    .scroll_to_item(row, ScrollStrategy::Nearest);
            } else {
                table
                    .scroll_handle
                    .scroll_to_item_strict(row, ScrollStrategy::Center);
            }
        }
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    pub(super) fn dismiss_author_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.author_filter.close();
        self.author_filter.trigger_focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn render_author_filter_trigger(&self, cx: &mut Context<Self>) -> AnyElement {
        let filter = &self.author_filter;
        let selected_count = filter
            .snapshot
            .groups
            .iter()
            .filter(|group| group.state(&filter.selected) != ToggleState::Unselected)
            .count();
        let color = if selected_count == 0 {
            Color::Muted
        } else {
            Color::Accent
        };
        let graph = cx.weak_entity();
        let open = filter.open;
        let focus_border = cx.theme().colors().border_focused;
        div()
            .mx_neg_1()
            .my(rems(-0.125))
            .on_children_prepainted(move |children, window, cx| {
                if open && let Some(&bounds) = children.first() {
                    graph
                        .update(cx, |graph, cx| {
                            graph.prepaint_author_filter(bounds, window, cx);
                        })
                        .ok();
                }
            })
            .child(
                h_flex()
                    .id("author-filter-trigger")
                    .debug_selector(|| "author-filter-trigger".into())
                    .role(Role::Button)
                    .aria_label(if selected_count == 0 {
                        "Filter by Author".to_string()
                    } else {
                        format!("Filter by Author, {selected_count} selected")
                    })
                    .aria_expanded(open)
                    .track_focus(&filter.trigger_focus)
                    .tab_stop(true)
                    .w_full()
                    .px_1()
                    .py_0p5()
                    .gap_1()
                    .cursor_pointer()
                    .focus_visible(move |style| style.border_1().border_color(focus_border))
                    .child(Label::new("Author").color(color).truncate())
                    .child(
                        Icon::new(if open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall)
                        .color(color),
                    )
                    .when(selected_count > 0, |trigger| {
                        trigger.child(
                            div()
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().colors().element_selected)
                                .child(
                                    Label::new(selected_count.to_string())
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                ),
                        )
                    })
                    .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                        if event.is_right_click() {
                            return;
                        }
                        if this.author_filter.open {
                            this.dismiss_author_filter(window, cx);
                        } else {
                            this.author_filter.open = true;
                            this.author_filter.snapshot_dirty = true;
                            this.author_filter.repository_observation =
                                this.get_repository(cx).map(|repo| {
                                    cx.observe(&repo, |this, _, cx| {
                                        this.author_filter.snapshot_dirty = true;
                                        if this.author_filter.selected.is_empty() {
                                            cx.notify();
                                        }
                                    })
                                });
                            let search = &this.author_filter.search;
                            if !search.read(cx).is_empty(cx) {
                                search.update(cx, |editor, cx| editor.set_text("", window, cx));
                            }
                            search.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }

    fn prepaint_author_filter(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filter = &mut self.author_filter;
        let margin = px(8.);
        let gap = px(4.);
        let viewport = window.viewport_size();
        let width = rems(17.5)
            .to_pixels(window.rem_size())
            .min(viewport.width - margin * 2.);
        let row_height = window.pixel_snap(ROW_HEIGHT.to_pixels(window.rem_size()));
        let frame_height = rems(0.5).to_pixels(window.rem_size()) + px(3.);
        let query = filter.search.read(cx).text(cx).trim().to_lowercase();
        let groups = filter
            .snapshot
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| {
                query.is_empty()
                    || group.members.iter().any(|(author, _)| {
                        author.name.to_lowercase().contains(&query)
                            || author.email.to_lowercase().contains(&query)
                    })
            })
            .map(|(index, group)| {
                let expanded = group.members.len() > 1
                    && group
                        .members
                        .first()
                        .is_some_and(|(author, _)| filter.expanded.contains(author));
                (index, group, expanded)
            })
            .collect::<Vec<_>>();
        let search_changed = std::mem::take(&mut filter.search_changed);
        let mut row_count = 0;
        let mut selected_row = None;
        for &(_, group, expanded) in &groups {
            if search_changed && selected_row.is_none() {
                match group.state(&filter.selected) {
                    ToggleState::Unselected => {}
                    ToggleState::Indeterminate if expanded => {
                        selected_row = group
                            .members
                            .iter()
                            .position(|(author, _)| filter.selected.contains(author))
                            .map(|index| row_count + 1 + index);
                    }
                    _ => selected_row = Some(row_count),
                }
            }
            row_count += 1 + if expanded { group.members.len() } else { 0 };
        }
        let desired_height = row_height * row_count.max(1) as f32;
        let below = viewport.height - bounds.bottom() - gap - margin;
        let above = bounds.top() - gap - margin;
        let preferred_height = (desired_height + row_height + frame_height).min(px(444.));
        let place_above = preferred_height > below && above > below;
        let available = if place_above { above } else { below };
        let list_height = (preferred_height.min(available) - row_height - frame_height).max(px(0.));
        if search_changed {
            let mut offset = filter.scroll.offset();
            let previous = filter.search_scroll_offset.take();
            if let Some(row) = selected_row {
                let top = row_height * row as f32;
                let visible_height = (window.pixel_snap(list_height) - row_height).max(px(0.));
                offset.y = offset.y.clamp(-top, -top + visible_height);
            } else {
                // Keep the offset through short result lists unless the user scrolls again.
                if let Some(previous) = previous
                    && offset.y == previous.max(-filter.scroll.max_offset().y)
                {
                    offset.y = previous;
                }
                filter.search_scroll_offset = Some(offset.y);
            }
            filter.scroll.set_offset(offset);
        }
        let border = cx.theme().colors().border_variant;
        let list = v_flex()
            .id("author-filter-options")
            .debug_selector(|| "author-filter-options".into())
            .w_full()
            .max_h(list_height)
            .overflow_y_scroll()
            .track_scroll(&filter.scroll)
            .when(groups.is_empty(), |list| {
                let message = if query.is_empty() {
                    "No authors loaded"
                } else {
                    "No matching authors"
                };
                list.child(
                    h_flex().h(row_height).px_2().child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .children(groups.into_iter().map(|(index, group, expanded)| {
                Self::render_author_group(index, group, expanded, &filter.selected, cx)
            }));

        let mut popover = v_flex()
            .id("author-filter")
            .debug_selector(|| "author-filter".into())
            .role(Role::Dialog)
            .aria_label("Filter by Author")
            .tab_group()
            .occlude()
            .elevation_2(cx)
            .w(width.max(px(0.)))
            .p_1()
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.dismiss_author_filter(window, cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    if !bounds.contains(&event.position) {
                        this.author_filter.close();
                        cx.notify();
                    }
                }),
            )
            .child(
                h_flex()
                    .id("author-filter-header")
                    .debug_selector(|| "author-filter-header".into())
                    .relative()
                    .h(row_height)
                    .w_full()
                    .child(
                        h_flex()
                            .size_full()
                            .pl_2()
                            .pr(rems(3.5))
                            .track_focus(&filter.search.focus_handle(cx).tab_stop(true))
                            .child(filter.search.clone()),
                    )
                    .child(
                        h_flex()
                            .id("author-filter-clear")
                            .debug_selector(|| "author-filter-clear".into())
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .right_2()
                            .child(
                                Button::new("clear-author-filter", "Clear")
                                    .label_size(LabelSize::Small)
                                    .color(Color::Accent)
                                    .disabled(filter.selected.is_empty())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.author_filter.selected.clear();
                                        this.author_filter.search_scroll_offset = None;
                                        this.author_filter.scroll.set_offset(point(px(0.), px(0.)));
                                        this.update_author_filter(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(Divider::horizontal())
            .child(
                div()
                    .relative()
                    .w_full()
                    .child(list)
                    .vertical_scrollbar_for(&filter.scroll, window, cx),
            )
            .border_color(border)
            .into_any_element();
        let popover_size = popover.layout_as_root(
            size(
                AvailableSpace::Definite(width.max(px(0.))),
                AvailableSpace::MaxContent,
            ),
            window,
            cx,
        );
        let left = (bounds.center().x - popover_size.width / 2.)
            .min(viewport.width - popover_size.width - margin)
            .max(margin);
        let top = if place_above {
            bounds.top() - popover_size.height - gap
        } else {
            bounds.bottom() + gap
        };
        window.defer_draw(popover, point(left, top.max(margin)), 1, None);
    }

    fn render_author_group(
        index: usize,
        group: &AuthorGroup,
        expanded: bool,
        selected_authors: &HashSet<Author>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((first, _)) = group.members.first() else {
            return div().into_any_element();
        };
        let colors = cx.theme().colors();
        let hover = colors.element_hover;
        let focused = colors.border_focused;
        let selected = colors.element_selected;
        let expandable = group.members.len() > 1;
        let state = group.state(selected_authors);
        let disclosure_width = rems(1.375);

        let group_author = first.clone();
        v_flex()
            .id((gpui::ElementId::from("author-group"), first.name.clone()))
            .flex_none()
            .child(
                h_flex()
                    .id("author-group-row")
                    .debug_selector(move || format!("author-group-row-{index}"))
                    .h(ROW_HEIGHT)
                    .w_full()
                    .rounded_sm()
                    .when(state != ToggleState::Unselected, |row| row.bg(selected))
                    .hover(move |row| row.bg(hover))
                    .child(
                        h_flex()
                            .id("author-disclosure")
                            .debug_selector(move || format!("author-disclosure-{index}"))
                            .h_full()
                            .w(disclosure_width)
                            .flex_none()
                            .justify_center()
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::XSmall)
                                .color(if expandable {
                                    Color::Default
                                } else {
                                    Color::Placeholder
                                }),
                            )
                            .when(expandable, |disclosure| {
                                let first = first.clone();
                                disclosure
                                    .focusable()
                                    .role(Role::Button)
                                    .aria_label(format!("{} author entries", first.name))
                                    .aria_expanded(expanded)
                                    .focus_visible(move |style| {
                                        style.border_1().border_color(focused)
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, _, cx| {
                                            if event.is_right_click() {
                                                return;
                                            }
                                            if !this.author_filter.expanded.remove(&first) {
                                                this.author_filter.expanded.insert(first.clone());
                                            }
                                            cx.notify();
                                        },
                                    ))
                            }),
                    )
                    .child(
                        author_option("author-group-option", state, first, group.count, false, cx)
                            .debug_selector(move || format!("author-group-option-{index}"))
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if event.is_right_click() {
                                    return;
                                }
                                let filter = &mut this.author_filter;
                                let Some(group) = filter.snapshot.groups.iter().find(|group| {
                                    group
                                        .members
                                        .iter()
                                        .any(|(author, _)| author == &group_author)
                                }) else {
                                    return;
                                };
                                let select = group.state(&filter.selected) != ToggleState::Selected;
                                for (author, _) in &group.members {
                                    if select {
                                        filter.selected.insert(author.clone());
                                    } else {
                                        filter.selected.remove(author);
                                    }
                                }
                                this.update_author_filter(window, cx);
                            })),
                    ),
            )
            .when(expanded, |group_element| {
                group_element.child(
                    v_flex()
                        .relative()
                        .w_full()
                        .children(group.members.iter().enumerate().map(
                            |(member_index, (author, count))| {
                                let state = ToggleState::from(selected_authors.contains(author));
                                let option = author_option(
                                    ("author-member", member_index),
                                    state,
                                    author,
                                    *count,
                                    true,
                                    cx,
                                );
                                let author = author.clone();
                                option
                                    .debug_selector(move || {
                                        format!("author-member-{index}-{member_index}")
                                    })
                                    .flex_none()
                                    .w_full()
                                    .pl(disclosure_width)
                                    .rounded_sm()
                                    .when(state == ToggleState::Selected, |row| row.bg(selected))
                                    .hover(move |row| row.bg(hover))
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if event.is_right_click() {
                                                return;
                                            }
                                            if !this.author_filter.selected.remove(&author) {
                                                this.author_filter.selected.insert(author.clone());
                                            }
                                            this.update_author_filter(window, cx);
                                        },
                                    ))
                            },
                        ))
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom(ROW_HEIGHT / 2.)
                                .left(disclosure_width / 2.)
                                .w(px(1.))
                                .bg(cx.theme().colors().border_variant),
                        ),
                )
            })
            .into_any_element()
    }
}

fn author_option(
    id: impl Into<gpui::ElementId>,
    state: ToggleState,
    author: &Author,
    count: usize,
    is_member: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let focused = cx.theme().colors().border_focused;
    let identity = if is_member && !author.email.is_empty() {
        format!("{} ({})", author.name, author.email).into()
    } else {
        author.name.clone()
    };
    h_flex()
        .id(id)
        .role(Role::CheckBox)
        .aria_label(identity.clone())
        .aria_toggled(match state {
            ToggleState::Unselected => Toggled::False,
            ToggleState::Selected => Toggled::True,
            ToggleState::Indeterminate => Toggled::Mixed,
        })
        .focusable()
        .focus_visible(move |style| style.border_1().border_color(focused))
        .flex_1()
        .min_w_0()
        .h(ROW_HEIGHT)
        .pr_2()
        .gap_1()
        .cursor_pointer()
        .child(
            Checkbox::new("checkbox", state)
                .elevation(ElevationIndex::ElevatedSurface)
                .visualization_only(true),
        )
        .child(
            div().flex_1().min_w_0().child(
                Label::new(identity.clone())
                    .size(LabelSize::Small)
                    .truncate(),
            ),
        )
        .child(
            Label::new(count.to_string())
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .tooltip(move |_, cx| Tooltip::simple(identity.clone(), cx))
}
