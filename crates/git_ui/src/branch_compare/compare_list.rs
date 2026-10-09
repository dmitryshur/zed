use std::{ops::Range, sync::Arc};

use anyhow::Result;
use collections::HashSet;
use editor::{Editor, EditorEvent, scroll::ScrollAmount};
use file_icons::FileIcons;
use fuzzy_nucleo::{StringMatchCandidate, StringMatchOptions};
use git::{Oid, repository::RepoPath};
use gpui::{
    Action as _, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _,
    ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity,
    WeakFocusHandle, Window, point, uniform_list,
};
use settings::Settings as _;
use ui::{
    Banner, ContextMenu, IndentGuideColors, ListItem, ListItemSpacing, PopoverMenu, Severity,
    Tooltip, prelude::*,
};
use util::paths::PathStyle;
use workspace::Workspace;

use super::{
    ClearCompareFilter, CompareBranches,
    compare_diff_view::CompareDiffView,
    comparison::{
        BranchComparison, CompareLocation, ComparisonEntry, ComparisonEvent, ComparisonMode,
        ComparisonState, LoadedCompareFile,
    },
    file_tree::{CompareRow, build_rows},
};
use crate::{
    git_panel_settings::GitPanelSettings,
    git_status_icon,
    pull_request::{PullRequestReview, ReviewRange},
};

const TREE_INDENT: f32 = 16.0;

fn matching_entry_indices(entries: &[ComparisonEntry], query: &str) -> HashSet<usize> {
    let candidates = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            StringMatchCandidate::new(index, entry.repo_path.as_unix_str().to_string())
        })
        .collect::<Vec<_>>();
    fuzzy_nucleo::match_strings(&candidates, query, StringMatchOptions::default())
        .into_iter()
        .map(|matched| matched.candidate_id)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerticalDirection {
    Up,
    Down,
}

/// Identifies a row across rebuilds of the tree, when row indices shift.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowKey {
    File(RepoPath),
    Directory(RepoPath),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComparedFile {
    entry: ComparisonEntry,
    compared_commit: Option<Oid>,
    mode: ComparisonMode,
    review_range: Option<ReviewRange>,
}

struct LoadingFile {
    file: ComparedFile,
    activation: Option<ActivationRequest>,
    focus_when_loaded: Option<FocusRequest>,
    initial_row: Option<u32>,
}

struct ActivationRequest {
    origin: Option<WeakFocusHandle>,
    active_item: Option<gpui::EntityId>,
}

struct FocusRequest {
    origin: WeakFocusHandle,
    _subscription: Subscription,
}

/// The contents of the git panel's Compare tab: the files of a branch comparison, as a tree. The
/// confirmed file is shown in a single [`CompareDiffView`] tab.
pub(crate) struct CompareList {
    workspace: WeakEntity<Workspace>,
    comparison: Option<Entity<BranchComparison>>,
    entries: Arc<[ComparisonEntry]>,
    rows: Vec<CompareRow>,
    collapsed_directories: HashSet<RepoPath>,
    filtered_collapsed_directories: HashSet<RepoPath>,
    filter_editor: Option<Entity<Editor>>,
    filter_query: String,
    filter_visible: bool,
    selected_row: Option<usize>,
    confirmed_file: Option<RepoPath>,
    initial_file_pending: bool,
    initial_location: Option<CompareLocation>,
    /// The number of rows in the last render, which the page size is measured against.
    rendered_row_count: usize,
    scroll_handle: UniformListScrollHandle,
    diff_view: WeakEntity<CompareDiffView>,
    loading_file: Option<LoadingFile>,
    shown: Option<ComparedFile>,
    file_load_task: Task<()>,
    blame_commit_task: Task<()>,
    _blame_lookup_subscription: Option<Subscription>,
    _comparison_subscription: Option<Subscription>,
    _review_subscriptions: Vec<Subscription>,
    review_task: Task<()>,
    _filter_subscriptions: Vec<Subscription>,
}

impl CompareList {
    pub(crate) fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self {
            workspace,
            comparison: None,
            entries: Arc::from([]),
            rows: Vec::new(),
            collapsed_directories: HashSet::default(),
            filtered_collapsed_directories: HashSet::default(),
            filter_editor: None,
            filter_query: String::new(),
            filter_visible: false,
            selected_row: None,
            confirmed_file: None,
            initial_file_pending: false,
            initial_location: None,
            rendered_row_count: 0,
            scroll_handle: UniformListScrollHandle::new(),
            diff_view: WeakEntity::new_invalid(),
            loading_file: None,
            shown: None,
            file_load_task: Task::ready(()),
            blame_commit_task: Task::ready(()),
            _blame_lookup_subscription: None,
            _comparison_subscription: None,
            _review_subscriptions: Vec::new(),
            review_task: Task::ready(()),
            _filter_subscriptions: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn entry_paths(&self) -> Vec<(String, Option<String>)> {
        self.entries
            .iter()
            .map(|entry| {
                (
                    entry.repo_path.as_unix_str().to_string(),
                    entry
                        .old_path
                        .as_ref()
                        .map(|path| path.as_unix_str().to_string()),
                )
            })
            .collect()
    }

    pub(crate) fn pull_request_review(&self, cx: &App) -> Option<Entity<PullRequestReview>> {
        self.comparison
            .as_ref()?
            .read(cx)
            .pull_request_review()
            .cloned()
    }

    pub(crate) fn set_comparison(
        &mut self,
        comparison: Option<Entity<BranchComparison>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_blame_commit_lookup();
        self.initial_location = None;
        self._comparison_subscription = comparison.as_ref().map(|comparison| {
            cx.subscribe_in(comparison, window, |this, _, event, window, cx| {
                this.handle_comparison_event(event, window, cx);
            })
        });
        self.review_task = Task::ready(());
        self._review_subscriptions = comparison
            .as_ref()
            .and_then(|comparison| comparison.read(cx).pull_request_review().cloned())
            .map(|review| {
                vec![
                    cx.observe(&review, |_, _, cx| cx.notify()),
                    cx.observe_window_activation(window, move |_, window, cx| {
                        if window.is_window_active() {
                            review.update(cx, |review, cx| review.refresh_if_stale(cx));
                        }
                    }),
                ]
            })
            .unwrap_or_default();
        if comparison.is_none()
            && let Some(view) = self.diff_view.upgrade()
        {
            view.update(cx, |view, cx| view.clear_review(cx));
        }
        self.initial_file_pending = comparison.is_some();
        self.comparison = comparison;
        self.entries = Arc::from([]);
        self.rows.clear();
        self.collapsed_directories.clear();
        self.filtered_collapsed_directories.clear();
        self.filter_query.clear();
        self.filter_visible = false;
        if let Some(editor) = &self.filter_editor {
            editor.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        self.selected_row = None;
        self.confirmed_file = None;
        self.loading_file = None;
        self.shown = None;
        self.file_load_task = Task::ready(());
        cx.notify();
    }

    pub(crate) fn cancel_blame_commit_lookup(&mut self) {
        self._blame_lookup_subscription = None;
        self.blame_commit_task = Task::ready(());
    }

    pub(crate) fn set_blame_commit_task(
        &mut self,
        task: Task<()>,
        origin: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_blame_commit_lookup();
        self.blame_commit_task = task;
        self._blame_lookup_subscription = Some(cx.on_focus_out(origin, window, |list, _, _, _| {
            list.cancel_blame_commit_lookup();
        }));
    }

    pub(crate) fn finish_blame_commit_lookup(&mut self) {
        self._blame_lookup_subscription = None;
    }

    pub(crate) fn set_commit_comparison(
        &mut self,
        comparison: Entity<BranchComparison>,
        location: CompareLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_comparison(Some(comparison), window, cx);
        self.initial_location = Some(location);
        self.handle_comparison_event(&ComparisonEvent::EntriesChanged, window, cx);
    }

    fn rebuild_rows(&mut self) {
        let visible_entry_indices = self
            .has_filter()
            .then(|| matching_entry_indices(&self.entries, &self.filter_query));
        let collapsed = if self.has_filter() {
            &self.filtered_collapsed_directories
        } else {
            &self.collapsed_directories
        };
        self.rows = build_rows(&self.entries, collapsed, visible_entry_indices.as_ref());
    }

    fn has_filter(&self) -> bool {
        !self.filter_query.is_empty()
    }

    pub(crate) fn filter_is_visible(&self) -> bool {
        self.filter_visible
    }

    pub(crate) fn filter_is_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.filter_editor
            .as_ref()
            .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
    }

    pub(crate) fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_confirmation();
        let editor = match &self.filter_editor {
            Some(editor) => editor.clone(),
            None => {
                let editor = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_placeholder_text("Filter files…", window, cx);
                    editor
                });
                self._filter_subscriptions.push(cx.subscribe(
                    &editor,
                    |this, editor, event: &EditorEvent, cx| {
                        if matches!(event, EditorEvent::BufferEdited) {
                            let query = editor.read(cx).text(cx);
                            this.update_filter(query, cx);
                        }
                    },
                ));
                let focus_handle = editor.focus_handle(cx);
                self._filter_subscriptions.push(cx.on_focus_in(
                    &focus_handle,
                    window,
                    |_, _, cx| cx.notify(),
                ));
                self._filter_subscriptions.push(cx.on_focus_out(
                    &focus_handle,
                    window,
                    |_, _, _, cx| cx.notify(),
                ));
                self.filter_editor = Some(editor.clone());
                editor
            }
        };
        self.filter_visible = true;
        editor.update(cx, |editor, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn finish_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_confirmation();
        if self.has_filter() {
            self.filter_visible = true;
            cx.notify();
        } else {
            self.clear_filter(window, cx);
        }
    }

    pub(crate) fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_confirmation();
        self.update_filter(String::new(), cx);
        self.filter_visible = false;
        if let Some(editor) = &self.filter_editor {
            editor.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        cx.notify();
    }

    fn update_filter(&mut self, query: String, cx: &mut Context<Self>) {
        self.reset_confirmation();
        let query = query.trim().to_string();
        if self.filter_query == query {
            return;
        }
        let selected = self.selected_row.and_then(|row| self.row_key(row));
        self.filter_query = query;
        self.filtered_collapsed_directories.clear();
        self.rebuild_rows();
        self.selected_row = selected
            .as_ref()
            .and_then(|key| self.row_index(key))
            .or_else(|| {
                self.rows
                    .iter()
                    .position(|row| matches!(row, CompareRow::File { .. }))
            });
        if let Some(row) = self.selected_row {
            self.scroll_handle
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn row_key(&self, row_index: usize) -> Option<RowKey> {
        match self.rows.get(row_index)? {
            CompareRow::Directory { path, .. } => Some(RowKey::Directory(path.clone())),
            CompareRow::File { entry_index, .. } => self
                .entries
                .get(*entry_index)
                .map(|entry| RowKey::File(entry.repo_path.clone())),
        }
    }

    fn row_index(&self, key: &RowKey) -> Option<usize> {
        self.rows.iter().position(|row| match (row, key) {
            (CompareRow::Directory { path, .. }, RowKey::Directory(key_path)) => path == key_path,
            (CompareRow::File { entry_index, .. }, RowKey::File(key_path)) => self
                .entries
                .get(*entry_index)
                .is_some_and(|entry| &entry.repo_path == key_path),
            _ => false,
        })
    }

    fn entry_for_row(&self, row_index: usize) -> Option<&ComparisonEntry> {
        match self.rows.get(row_index)? {
            CompareRow::File { entry_index, .. } => self.entries.get(*entry_index),
            CompareRow::Directory { .. } => None,
        }
    }

    fn selected_entry(&self) -> Option<ComparisonEntry> {
        self.entry_for_row(self.selected_row?).cloned()
    }

    fn handle_comparison_event(
        &mut self,
        event: &ComparisonEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, ComparisonEvent::ModeChanged) {
            // The entries still describe the old mode until `EntriesChanged` follows.
            return;
        }
        let previously_selected = self.selected_row.and_then(|row| self.row_key(row));
        let entries =
            self.comparison
                .as_ref()
                .and_then(|comparison| match comparison.read(cx).state() {
                    ComparisonState::Loaded(entries) => Some(entries.clone()),
                    ComparisonState::Loading | ComparisonState::Failed(_) => None,
                });
        let loaded = entries.is_some();
        self.entries = entries.unwrap_or_else(|| Arc::from([]));
        self.rebuild_rows();
        let first_file_row = self
            .rows
            .iter()
            .position(|row| matches!(row, CompareRow::File { .. }));
        self.selected_row = match &previously_selected {
            Some(key) => self.row_index(key).or_else(|| {
                self.selected_row
                    .map(|row| row.min(self.rows.len().saturating_sub(1)))
                    .filter(|_| !self.rows.is_empty())
            }),
            None => self
                .initial_location
                .as_ref()
                .and_then(|location| self.row_index(&RowKey::File(location.repo_path.clone())))
                .or(first_file_row),
        };

        if loaded {
            if self.initial_file_pending {
                self.initial_file_pending = false;
                if let Some(entry) = self.selected_entry() {
                    let activation = self.activation_request(window, cx);
                    self.load_file(entry, Some(activation), None, window, cx);
                }
                if let Some(row) = self.selected_row {
                    self.scroll_handle
                        .scroll_to_item(row, ScrollStrategy::Nearest);
                }
            } else {
                self.refresh_displayed_file(window, cx);
            }
        }
        cx.notify();
    }

    fn refresh_displayed_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let file = match &self.loading_file {
            Some(loading) => &loading.file,
            None => {
                let Some(file) = self.shown.as_ref() else {
                    return;
                };
                if self.existing_diff_view(cx).is_none() {
                    return;
                }
                file
            }
        };
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.repo_path == file.entry.repo_path)
            .cloned()
        else {
            return;
        };
        let Some(comparison) = self.comparison.as_ref() else {
            return;
        };
        let comparison = comparison.read(cx);
        let updated_file = ComparedFile {
            entry: entry.clone(),
            compared_commit: comparison.compared_commit(),
            mode: comparison.mode(),
            review_range: comparison.review_range(),
        };
        if file != &updated_file {
            let focus = self
                .loading_file
                .as_mut()
                .and_then(|loading| loading.focus_when_loaded.take());
            let activation = self
                .loading_file
                .as_mut()
                .and_then(|loading| loading.activation.take());
            self.load_file(entry, activation, focus, window, cx);
        }
    }

    pub(crate) fn select_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_row(|_, _| Some(0), window, cx);
    }

    pub(crate) fn select_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_row(|_, count| count.checked_sub(1), window, cx);
    }

    pub(crate) fn select_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_row(
            |selected, count| match selected {
                Some(selected) => Some((selected + 1).min(count.saturating_sub(1))),
                None => Some(0),
            },
            window,
            cx,
        );
    }

    pub(crate) fn select_previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_row(
            |selected, _| Some(selected.map_or(0, |selected| selected.saturating_sub(1))),
            window,
            cx,
        );
    }

    /// Moves the selection by half the number of rows that fit in the list.
    pub(crate) fn select_half_page(
        &mut self,
        direction: VerticalDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let step = (self.rows_per_page() / 2).max(1);
        self.select_row(
            |selected, count| {
                Some(match (direction, selected) {
                    (_, None) => 0,
                    (VerticalDirection::Down, Some(selected)) => {
                        (selected + step).min(count.saturating_sub(1))
                    }
                    (VerticalDirection::Up, Some(selected)) => selected.saturating_sub(step),
                })
            },
            window,
            cx,
        );
    }

    /// Scrolls the list by half its height, leaving the selection (and the diff) as is.
    pub(crate) fn scroll_half_page(
        &mut self,
        direction: VerticalDirection,
        cx: &mut Context<Self>,
    ) {
        self.reset_confirmation();
        let state = self.scroll_handle.0.borrow();
        let Some(item_size) = state.last_item_size else {
            return;
        };
        let scroll_handle = state.base_handle.clone();
        drop(state);

        let distance = item_size.item.height / 2.;
        let offset = scroll_handle.offset();
        let lowest_offset = -scroll_handle.max_offset().y;
        let new_y = match direction {
            VerticalDirection::Down => {
                let new_y = offset.y - distance;
                if new_y < lowest_offset {
                    lowest_offset
                } else {
                    new_y
                }
            }
            VerticalDirection::Up => {
                let new_y = offset.y + distance;
                if new_y > px(0.) { px(0.) } else { new_y }
            }
        };
        scroll_handle.set_offset(point(offset.x, new_y));
        cx.notify();
    }

    pub(crate) fn scroll_diff(
        &mut self,
        direction: VerticalDirection,
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_confirmation();
        let (Some(comparison), Some(view)) = (self.comparison.as_ref(), self.diff_view.upgrade())
        else {
            return;
        };
        if self.shown.is_none()
            || !matches!(comparison.read(cx).state(), ComparisonState::Loaded(_))
        {
            return;
        }
        let Some(pane) = workspace.pane_for(&view) else {
            return;
        };
        if pane
            .read(cx)
            .active_item()
            .is_none_or(|item| item.item_id() != view.entity_id())
        {
            return;
        }
        let amount = ScrollAmount::Page(match direction {
            VerticalDirection::Down => 0.5,
            VerticalDirection::Up => -0.5,
        });
        view.update(cx, |view, cx| view.scroll(&amount, window, cx));
    }

    fn rows_per_page(&self) -> usize {
        let Some(item_size) = self.scroll_handle.0.borrow().last_item_size else {
            return 1;
        };
        if self.rendered_row_count == 0 {
            return 1;
        }
        let row_height = item_size.contents.height / self.rendered_row_count as f32;
        if row_height > px(0.) {
            ((item_size.item.height / row_height) as usize).max(1)
        } else {
            1
        }
    }

    fn select_row(
        &mut self,
        new_row: impl FnOnce(Option<usize>, usize) -> Option<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_confirmation();
        let count = self.rows.len();
        if count == 0 {
            return;
        }
        let Some(row) = new_row(self.selected_row, count) else {
            return;
        };
        if self.selected_row == Some(row) {
            return;
        }
        self.selected_row = Some(row);
        self.scroll_handle
            .scroll_to_item(row, ScrollStrategy::Center);
        cx.notify();
    }

    pub(crate) fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected_path = self.selected_entry().map(|entry| entry.repo_path);
        let focus_editor = selected_path.as_ref().is_some_and(|path| {
            self.confirmed_file.as_ref() == Some(path)
                && (self
                    .loading_file
                    .as_ref()
                    .is_some_and(|loading| &loading.file.entry.repo_path == path)
                    || self
                        .existing_diff_view(cx)
                        .is_some_and(|view| view.read(cx).shown_path() == Some(path)))
        });
        self.confirmed_file = selected_path;
        self.confirm_selected(focus_editor, window, cx);
    }

    fn confirm_selected(
        &mut self,
        focus_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(CompareRow::Directory { path, .. }) =
            self.selected_row.and_then(|row| self.rows.get(row))
        {
            let path = path.clone();
            self.toggle_directory(path, cx);
            return;
        }
        let Some(selected_entry) = self.selected_entry() else {
            return;
        };
        let focus = if focus_editor {
            Self::focus_request(window, cx)
        } else {
            None
        };
        let activation = self.activation_request(window, cx);
        if let Some(loading) = self.loading_file.as_mut()
            && loading.file.entry.repo_path == selected_entry.repo_path
        {
            loading.activation = Some(activation);
            loading.focus_when_loaded = focus;
            return;
        }
        if self.loading_file.take().is_some() {
            self.file_load_task = Task::ready(());
        }
        let shown_view = self
            .existing_diff_view(cx)
            .filter(|view| view.read(cx).shown_path() == Some(&selected_entry.repo_path));
        match shown_view {
            Some(view) => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.activate_item(&view, focus_editor, focus_editor, window, cx);
                    });
                }
            }
            None => self.load_file(selected_entry, Some(activation), focus, window, cx),
        }
    }

    fn reset_confirmation(&mut self) {
        self.confirmed_file = None;
        if let Some(loading) = self.loading_file.as_mut() {
            loading.focus_when_loaded = None;
        }
    }

    fn activation_request(&self, window: &Window, cx: &gpui::App) -> ActivationRequest {
        ActivationRequest {
            origin: window.focused(cx).map(|focus| focus.downgrade()),
            active_item: self.workspace.upgrade().and_then(|workspace| {
                workspace
                    .read(cx)
                    .active_item(cx)
                    .map(|item| item.item_id())
            }),
        }
    }

    fn focus_request(window: &mut Window, cx: &mut Context<Self>) -> Option<FocusRequest> {
        let origin = window.focused(cx)?;
        let subscription =
            cx.on_focus_out(&origin, window, |list, _, _, _| list.reset_confirmation());
        Some(FocusRequest {
            origin: origin.downgrade(),
            _subscription: subscription,
        })
    }

    /// Opens a collapsed folder; otherwise moves to the next row.
    pub(crate) fn expand_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_confirmation();
        if let Some(CompareRow::Directory {
            path,
            expanded: false,
            ..
        }) = self.selected_row.and_then(|row| self.rows.get(row))
        {
            let path = path.clone();
            self.toggle_directory(path, cx);
        } else {
            self.select_next(window, cx);
        }
    }

    /// Closes the selected folder or the nearest open folder above the selection, and selects it;
    /// otherwise moves to the previous row.
    pub(crate) fn collapse_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_confirmation();
        let Some(selected_row) = self.selected_row else {
            return;
        };
        let start_path = match self.rows.get(selected_row) {
            Some(CompareRow::Directory {
                path,
                expanded: true,
                ..
            }) => {
                let path = path.clone();
                self.toggle_directory(path, cx);
                return;
            }
            Some(CompareRow::Directory { path, .. }) => path.clone(),
            Some(CompareRow::File { entry_index, .. }) => match self.entries.get(*entry_index) {
                Some(entry) => entry.repo_path.clone(),
                None => return,
            },
            None => return,
        };
        let mut ancestor = start_path.parent().map(RepoPath::from_rel_path);
        while let Some(path) = ancestor {
            let has_expanded_row = self.rows.iter().any(|row| {
                matches!(
                    row,
                    CompareRow::Directory { path: row_path, expanded: true, .. } if row_path == &path
                )
            });
            if has_expanded_row {
                self.toggle_directory(path, cx);
                return;
            }
            ancestor = path.parent().map(RepoPath::from_rel_path);
        }
        self.select_previous(window, cx);
    }

    /// Collapses or expands a folder and selects it.
    fn toggle_directory(&mut self, path: RepoPath, cx: &mut Context<Self>) {
        self.reset_confirmation();
        let collapsed = if self.has_filter() {
            &mut self.filtered_collapsed_directories
        } else {
            &mut self.collapsed_directories
        };
        if !collapsed.remove(&path) {
            collapsed.insert(path.clone());
        }
        self.rebuild_rows();
        self.selected_row = self.row_index(&RowKey::Directory(path));
        if let Some(row) = self.selected_row {
            self.scroll_handle
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn select_and_confirm(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_confirmation();
        if self.selected_row != Some(row) {
            self.selected_row = Some(row);
        }
        self.confirm_selected(false, window, cx);
        cx.notify();
    }

    fn load_file(
        &mut self,
        entry: ComparisonEntry,
        activation: Option<ActivationRequest>,
        focus: Option<FocusRequest>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(comparison) = self.comparison.clone() else {
            return;
        };
        self.loading_file = Some(LoadingFile {
            file: ComparedFile {
                entry: entry.clone(),
                compared_commit: comparison.read(cx).compared_commit(),
                mode: comparison.read(cx).mode(),
                review_range: comparison.read(cx).review_range(),
            },
            activation,
            focus_when_loaded: focus,
            initial_row: self
                .initial_location
                .take()
                .filter(|location| location.repo_path == entry.repo_path)
                .map(|location| location.row),
        });
        self.file_load_task = cx.spawn_in(window, async move |this, cx| {
            let Ok(load) = this.update_in(cx, |_, window, cx| {
                comparison.update(cx, |comparison, cx| {
                    comparison.load_file(&entry, window, cx)
                })
            }) else {
                return;
            };
            let result = load.await;
            this.update_in(cx, |this, window, cx| {
                this.finish_file_load(&comparison, result, window, cx);
            })
            .ok();
        });
    }

    fn finish_file_load(
        &mut self,
        comparison: &Entity<BranchComparison>,
        result: Result<LoadedCompareFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(loading) = self.loading_file.take() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let activate = loading.activation.as_ref().is_some_and(|request| {
            let origin_contains_focus = request.origin.as_ref().is_none_or(|origin| {
                origin
                    .upgrade()
                    .is_some_and(|origin| origin.contains_focused(window, cx))
            });
            origin_contains_focus
                && workspace
                    .read(cx)
                    .active_item(cx)
                    .map(|item| item.item_id())
                    == request.active_item
        });
        let view = if activate {
            self.diff_view_or_create(&workspace, window, cx)
        } else {
            let Some(view) = self.existing_diff_view(cx) else {
                return;
            };
            view
        };
        let comparison = comparison.read(cx);
        let title = comparison.title();
        let review = result
            .as_ref()
            .ok()
            .and_then(|file| comparison.review_file_context(&file.repo_path));
        let focus_editor = result.is_ok()
            && loading
                .focus_when_loaded
                .as_ref()
                .and_then(|request| request.origin.upgrade())
                .is_some_and(|origin| origin.is_focused(window));
        self.shown = Some(loading.file);
        view.update(cx, |view, cx| match result {
            Ok(file) => {
                view.show_file(file, title, review, window, cx);
                if let Some(row) = loading.initial_row {
                    view.reveal_row(row, window, cx);
                }
            }
            Err(error) => view.show_error(format!("{error:#}").into(), title, cx),
        });
        if activate {
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(&view, focus_editor, focus_editor, window, cx);
            });
        }
    }

    fn existing_diff_view(&self, cx: &gpui::App) -> Option<Entity<CompareDiffView>> {
        let view = self.diff_view.upgrade()?;
        self.workspace.upgrade()?.read(cx).pane_for(&view)?;
        Some(view)
    }

    fn diff_view_or_create(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<CompareDiffView> {
        if let Some(view) = self.diff_view.upgrade()
            && workspace.read(cx).pane_for(&view).is_some()
        {
            return view;
        }
        let project = workspace.read(cx).project().clone();
        let view = cx.new(|cx| CompareDiffView::new(project, workspace.clone(), window, cx));
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, false, window, cx);
        });
        self.diff_view = view.downgrade();
        view
    }

    fn render_pull_request_header(
        &self,
        comparison: &Entity<BranchComparison>,
        review: &Entity<PullRequestReview>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border_color = cx.theme().colors().border_variant;
        let range = comparison.read(cx).review_range();
        let review_entity = review.clone();
        let review = review.read(cx);
        let details = review.details();
        let url = details.url.clone();
        let pending_count = review.pending_comment_count();
        let byline = format!(
            "@{} · {} ← {}",
            details.author.as_deref().unwrap_or("ghost"),
            details.base_ref_name,
            details.head_ref_name
        );
        let range_label: SharedString = match range {
            Some(ReviewRange::SinceLastReview(_)) => "Since your last review".into(),
            Some(ReviewRange::Commit { sha, .. }) => details
                .commits
                .iter()
                .find(|commit| commit.oid == sha)
                .map(|commit| SharedString::from(commit.short_oid.clone()))
                .unwrap_or_else(|| "One commit".into()),
            Some(ReviewRange::All) | None => "All changes".into(),
        };
        let new_commits = review.new_commit_count(cx);
        let on_branch = review.is_on_branch(cx);
        let refresh_error = review.refresh_error().cloned();
        let title = comparison.read(cx).title();
        let range_menu = {
            let comparison = comparison.downgrade();
            let last_review_commit = details.last_review_commit.filter(|commit| {
                details
                    .commits
                    .iter()
                    .any(|pull_request_commit| pull_request_commit.oid == *commit)
            });
            let commits = details
                .commits
                .iter()
                .filter_map(|commit| {
                    Some((
                        commit.oid,
                        commit.parent?,
                        format!("{} {}", commit.short_oid, commit.headline),
                    ))
                })
                .collect::<Vec<_>>();
            PopoverMenu::new("pull-request-range")
                .trigger_with_tooltip(
                    Button::new("pull-request-range-trigger", range_label)
                        .label_size(LabelSize::Small)
                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                    Tooltip::text("Choose Which Changes to Show"),
                )
                .menu(move |window, cx| {
                    let comparison = comparison.clone();
                    let commits = commits.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        let set_range = {
                            let comparison = comparison.clone();
                            move |range: ReviewRange| {
                                let comparison = comparison.clone();
                                move |_: &mut Window, cx: &mut App| {
                                    comparison
                                        .update(cx, |comparison, cx| {
                                            comparison.set_review_range(range, cx)
                                        })
                                        .ok();
                                }
                            }
                        };
                        let mut menu = menu.toggleable_entry(
                            "All changes",
                            range == Some(ReviewRange::All),
                            IconPosition::Start,
                            None,
                            set_range(ReviewRange::All),
                        );
                        if let Some(commit) = last_review_commit {
                            let since = ReviewRange::SinceLastReview(commit);
                            menu = menu.toggleable_entry(
                                "Since your last review",
                                range == Some(since),
                                IconPosition::Start,
                                None,
                                set_range(since),
                            );
                        }
                        menu = menu.separator().header("Commits");
                        for (sha, parent, label) in commits.iter().rev() {
                            let commit_range = ReviewRange::Commit {
                                sha: *sha,
                                parent: *parent,
                            };
                            menu = menu.toggleable_entry(
                                label.clone(),
                                range == Some(commit_range),
                                IconPosition::Start,
                                None,
                                set_range(commit_range),
                            );
                        }
                        menu
                    }))
                })
        };
        v_flex()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(border_color)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::PullRequest)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(title).size(LabelSize::Small).truncate()),
                    )
                    .child(
                        IconButton::new("open-pull-request", IconName::ArrowUpRight)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Open on GitHub"))
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                    .child(
                        IconButton::new("refresh-pull-request", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Refresh"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(review) = this.pull_request_review(cx) {
                                    review.update(cx, |review, cx| review.refresh(cx));
                                }
                            })),
                    )
                    .child(
                        IconButton::new("clear-branch-comparison", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Close Review"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_comparison(None, window, cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(byline)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .child(range_menu)
                    .child(
                        Button::new(
                            "submit-pull-request-review",
                            if pending_count == 0 {
                                "Submit".to_string()
                            } else {
                                format!("Submit ({pending_count})")
                            },
                        )
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                crate::pull_request::SubmitPullRequestReview.boxed_clone(),
                                cx,
                            )
                        }),
                    ),
            )
            .when_some(new_commits.filter(|count| *count > 0), |this, count| {
                this.child(
                    Banner::new()
                        .severity(Severity::Info)
                        .child(
                            Label::new(if count == 1 {
                                "1 new commit".to_string()
                            } else {
                                format!("{count} new commits")
                            })
                            .size(LabelSize::Small),
                        )
                        .action_slot(
                            Button::new("update-pull-request", "Update")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update_pull_request_checkout(&review_entity, cx);
                                })),
                        ),
                )
            })
            .when(!on_branch, |this| {
                this.child(
                    Banner::new().severity(Severity::Warning).child(
                        Label::new(
                            "Showing the pull request's commits: its branch isn't checked out",
                        )
                        .size(LabelSize::Small),
                    ),
                )
            })
            .when_some(refresh_error, |this, error| {
                this.child(
                    Banner::new()
                        .severity(Severity::Error)
                        .child(Label::new(error).size(LabelSize::Small)),
                )
            })
            .into_any_element()
    }

    fn update_pull_request_checkout(
        &mut self,
        review: &Entity<PullRequestReview>,
        cx: &mut Context<Self>,
    ) {
        let task = review.update(cx, |review, cx| review.update_checkout(cx));
        let workspace = self.workspace.clone();
        self.review_task = cx.spawn(async move |_, cx| {
            if let Err(error) = task.await {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .ok();
            }
        });
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(comparison) = self.comparison.clone()
            && let Some(review) = comparison.read(cx).pull_request_review().cloned()
        {
            return self.render_pull_request_header(&comparison, &review, cx);
        }
        let title = self
            .comparison
            .as_ref()
            .map(|comparison| comparison.read(cx).title());
        h_flex()
            .h(rems(1.75))
            .px_2()
            .gap_1()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new(
                    title
                        .clone()
                        .unwrap_or_else(|| "No branch comparison".into()),
                )
                .size(LabelSize::Small)
                .color(if title.is_some() {
                    Color::Default
                } else {
                    Color::Muted
                })
                .truncate(),
            )
            .when(title.is_some(), |header| {
                header.child(
                    IconButton::new("clear-branch-comparison", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Clear Comparison"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_comparison(None, window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn render_message(message: SharedString) -> AnyElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .px_2()
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(comparison) = self.comparison.as_ref() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Label::new("Compare two branches to list their changed files")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("compare-branches", "Compare Branches…").on_click(
                        |_, window, cx| window.dispatch_action(CompareBranches.boxed_clone(), cx),
                    ),
                )
                .into_any_element();
        };
        match comparison.read(cx).state() {
            ComparisonState::Loading => return Self::render_message("Comparing…".into()),
            ComparisonState::Failed(message) => return Self::render_message(message.clone()),
            ComparisonState::Loaded(entries) if entries.is_empty() => {
                return Self::render_message("No changes".into());
            }
            ComparisonState::Loaded(_) => {}
        }
        if self.has_filter() && self.rows.is_empty() {
            return Self::render_message("No matching files".into());
        }
        uniform_list(
            "branch-comparison-rows",
            self.rows.len(),
            cx.processor(|this, range: Range<usize>, _window, cx| {
                range
                    .filter_map(|row_index| this.render_row(row_index, cx))
                    .collect()
            }),
        )
        .with_decoration(
            ui::indent_guides(px(TREE_INDENT), IndentGuideColors::panel(cx))
                .with_left_offset(ui::LIST_ITEM_INDENT_GUIDE_LEFT_OFFSET - px(2.))
                .with_compute_indents_fn(cx.entity(), |this, range, _window, _cx| {
                    range
                        .map(|row_index| this.rows.get(row_index).map_or(0, CompareRow::depth))
                        .collect()
                }),
        )
        .track_scroll(&self.scroll_handle)
        .size_full()
        .into_any_element()
    }

    fn render_row(&self, row_index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let selected = self.selected_row == Some(row_index);
        let item = match self.rows.get(row_index)? {
            CompareRow::Directory {
                path,
                name,
                depth,
                expanded,
            } => {
                let folder_indicator = GitPanelSettings::get_global(cx).folder_indicator;
                let indicators = FileIcons::get_folder_indicators(
                    folder_indicator,
                    *expanded,
                    path.as_std_path(),
                    cx,
                );
                let render_indicator = |themed: Option<SharedString>, fallback: IconName| {
                    themed
                        .map(Icon::from_path)
                        .unwrap_or_else(|| Icon::new(fallback))
                        .size(IconSize::Small)
                        .color(Color::Muted)
                };
                let mut icons = Vec::new();
                if folder_indicator.shows_chevron() {
                    icons.push(render_indicator(
                        indicators.chevron,
                        if *expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                    ));
                }
                if folder_indicator.shows_icon() {
                    icons.push(render_indicator(
                        indicators.icon,
                        if *expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        },
                    ));
                }
                ListItem::new(("branch-comparison-directory", row_index))
                    .indent_level(*depth)
                    .indent_step_size(px(TREE_INDENT))
                    .start_slot(h_flex().gap_0p5().children(icons))
                    .child(
                        Label::new(name.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .tooltip(Tooltip::text(path.display(PathStyle::local()).to_string()))
            }
            CompareRow::File { entry_index, depth } => {
                let entry = self.entries.get(*entry_index)?;
                let file_name = entry
                    .repo_path
                    .file_name()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let thread_counts = self.pull_request_review(cx).and_then(|review| {
                    review
                        .read(cx)
                        .thread_counts()
                        .get(entry.repo_path.as_unix_str())
                        .copied()
                });
                let tooltip = match &entry.old_path {
                    Some(old_path) => format!(
                        "{} → {}",
                        old_path.display(PathStyle::local()),
                        entry.repo_path.display(PathStyle::local())
                    ),
                    None => entry.repo_path.display(PathStyle::local()).to_string(),
                };
                ListItem::new(("branch-comparison-file", row_index))
                    .indent_level(*depth)
                    .indent_step_size(px(TREE_INDENT))
                    .start_slot(git_status_icon(entry.status))
                    .child(
                        Label::new(file_name)
                            .size(LabelSize::Small)
                            .color(if entry.status.is_deleted() {
                                Color::Disabled
                            } else {
                                Color::Default
                            })
                            .truncate(),
                    )
                    .end_slot::<AnyElement>(thread_counts.map(|(total, unresolved)| {
                        h_flex()
                            .gap_0p5()
                            .child(Icon::new(IconName::Chat).size(IconSize::XSmall).color(
                                if unresolved > 0 {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(Label::new(total.to_string()).size(LabelSize::XSmall).color(
                                if unresolved > 0 {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                },
                            ))
                            .into_any_element()
                    }))
                    .tooltip(Tooltip::text(tooltip))
            }
        };
        Some(
            item.spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_and_confirm(row_index, window, cx);
                }))
                .into_any_element(),
        )
    }
}

impl Render for CompareList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rendered_row_count = self.rows.len();
        v_flex()
            .size_full()
            .child(self.render_header(cx))
            .when(self.filter_visible, |this| {
                this.children(self.filter_editor.as_ref().map(|editor| {
                    h_flex()
                        .h(rems(1.75))
                        .px_2()
                        .gap_1()
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(Icon::new(IconName::MagnifyingGlass).size(IconSize::Small))
                        .child(div().flex_1().min_w_0().child(editor.clone()))
                        .child(
                            IconButton::new("clear-compare-filter", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Clear Filter"))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(ClearCompareFilter.boxed_clone(), cx);
                                }),
                        )
                }))
            })
            .child(div().flex_1().min_h_0().child(self.render_body(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        branch_compare::{
            comparison::tests::{branch, setup},
            start_comparison,
        },
        git_panel::GitPanel,
    };
    use editor::{DiffViewStyle, Editor, ScrollBeyondLastLine};
    use gpui::{
        KeyBinding, KeyBindingContextPredicate, Modifiers, TestAppContext, UpdateGlobal,
        VisualTestContext, size,
    };
    use settings::{KeymapFile, KeymapFileLoadResult, SettingsStore};
    use std::time::Duration;
    use workspace::{MultiWorkspace, item::ItemHandle as _};

    fn diff_views(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Vec<Entity<CompareDiffView>> {
        workspace.read_with(cx, |workspace, cx| {
            workspace.items_of_type::<CompareDiffView>(cx).collect()
        })
    }

    fn shown_path(view: &Entity<CompareDiffView>, cx: &mut VisualTestContext) -> Option<String> {
        view.read_with(cx, |view, _| {
            view.shown_path()
                .map(|repo_path| repo_path.as_unix_str().to_string())
        })
    }

    fn diff_has_focus(view: &Entity<CompareDiffView>, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| view.focus_handle(cx).contains_focused(window, cx))
    }

    fn bind_compare_keys(cx: &mut VisualTestContext) {
        for source in [
            include_str!("../../../../assets/keymaps/default-linux.json"),
            include_str!("../../../../assets/keymaps/vim.json"),
        ] {
            let keymap = KeymapFile::parse(source).expect("keymap should parse");
            let compare_sections = keymap
                .sections()
                .filter(|section| {
                    section.context.starts_with("GitPanel") && section.context.contains("Compare")
                })
                .collect::<Vec<_>>();
            let contexts = compare_sections
                .iter()
                .map(|section| {
                    KeyBindingContextPredicate::parse(&section.context)
                        .expect("Compare context should parse")
                })
                .collect::<Vec<_>>();
            let expected_bindings = compare_sections
                .iter()
                .map(|section| section.bindings().count())
                .sum::<usize>();
            cx.update(|_, cx| {
                // Bindings for actions this test doesn't register fail to load; only the Compare
                // sections' bindings are kept.
                let key_bindings = match keymap.load_keymap(cx) {
                    KeymapFileLoadResult::Success { key_bindings }
                    | KeymapFileLoadResult::SomeFailedToLoad { key_bindings, .. } => key_bindings,
                    KeymapFileLoadResult::JsonParseFailure { error } => {
                        panic!("keymap should parse: {error}")
                    }
                };
                let bindings = key_bindings
                    .into_iter()
                    .filter(|binding| {
                        binding
                            .predicate()
                            .is_some_and(|predicate| contexts.contains(&predicate))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    bindings.len(),
                    expected_bindings,
                    "every Compare binding should load"
                );
                cx.bind_keys(bindings);
            });
        }
    }

    fn editor_scroll_y(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> f64 {
        editor.update_in(cx, |editor, _, cx| editor.scroll_position(cx).y)
    }

    struct NormalModeContext;

    impl editor::Addon for NormalModeContext {
        fn extend_key_context(&self, context: &mut gpui::KeyContext, _: &gpui::App) {
            context.add("VimControl");
            context.set("vim_mode", "normal");
        }

        fn to_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    struct BlameCompareTest {
        workspace: Entity<Workspace>,
        panel: Entity<GitPanel>,
        source: Entity<Editor>,
        project: Entity<project::Project>,
        repository: Entity<project::git_store::Repository>,
        fs: std::sync::Arc<fs::FakeFs>,
        cx: VisualTestContext,
    }

    fn blame_entry(sha: git::Oid, filename: &str) -> git::blame::BlameEntry {
        git::blame::BlameEntry {
            sha,
            filename: filename.into(),
            range: 2..6,
            original_line_number: 80,
            author: None,
            author_mail: None,
            author_time: None,
            author_tz: None,
            committer_name: None,
            committer_email: None,
            committer_time: None,
            committer_tz: None,
            summary: Some("Change historical lines".into()),
            previous: None,
            boundary: false,
        }
    }

    fn set_commit_fixture(fs: &fs::FakeFs, sha: git::Oid, shallow: bool) {
        let new_text = (0..160)
            .map(|row| format!("committed line {row}\n"))
            .collect::<String>();
        let old_text = new_text.replace("committed line 8", "previous line 8");
        fs.with_git_state(
            std::path::Path::new(util::path!("/project/.git")),
            false,
            |state| {
                state.commit_diffs.insert(
                    sha,
                    std::sync::Arc::new(git::repository::CommitDiff {
                        files: vec![
                            git::repository::CommitFile {
                                path: RepoPath::new("aaa/new.rs").expect("valid path"),
                                old_content: None,
                                new_content: Some(b"added\n".to_vec()),
                                is_binary: false,
                            },
                            git::repository::CommitFile {
                                path: RepoPath::new("src/old.rs").expect("valid path"),
                                old_content: Some(old_text.into_bytes()),
                                new_content: Some(new_text.into_bytes()),
                                is_binary: false,
                            },
                            git::repository::CommitFile {
                                path: RepoPath::new("zzz/deleted.rs").expect("valid path"),
                                old_content: Some(b"deleted\n".to_vec()),
                                new_content: None,
                                is_binary: false,
                            },
                            git::repository::CommitFile {
                                path: RepoPath::new("zzz/binary.dat").expect("valid path"),
                                old_content: None,
                                new_content: Some(vec![0, 1]),
                                is_binary: true,
                            },
                        ],
                        is_shallow_boundary: shallow,
                    }),
                );
            },
        )
        .expect("repository should exist");
    }

    async fn setup_blame_compare(cx: &mut TestAppContext) -> BlameCompareTest {
        let (project, repository, fs) = setup("main", cx).await;
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .git
                    .get_or_insert_default()
                    .inline_blame
                    .get_or_insert_default()
                    .enabled = Some(false);
            })
        });
        let sha = super::super::comparison::tests::FEATURE_SHA
            .parse()
            .expect("valid sha");
        set_commit_fixture(&fs, sha, false);
        fs.set_blame_for_repo(
            std::path::Path::new(util::path!("/project/.git")),
            vec![(
                RepoPath::new("src/changed.rs").expect("valid path"),
                git::blame::Blame {
                    entries: vec![blame_entry(sha, "src/old.rs")],
                    ..Default::default()
                },
            )],
        );
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("workspace should exist");
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        let panel = workspace.update_in(&mut cx, GitPanel::new_test);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx)
        });
        let worktree_id = project.read_with(&cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id()
        });
        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_buffer(
                    project::ProjectPath {
                        worktree_id,
                        path: util::rel_path::RelPath::from_unix_str("src/changed.rs")
                            .expect("valid path")
                            .into_arc(),
                    },
                    cx,
                )
            })
            .await
            .expect("source buffer should open");
        let source = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer, Some(project.clone()), window, cx)
        });
        source.update_in(&mut cx, |source, window, cx| {
            source.register_addon(NormalModeContext);
            source.set_text(
                "preface\npreface\nline 79\nline 80\nline 81\nline 82\n",
                window,
                cx,
            );
            let point = language::Point::new(4, 0);
            source.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([point..point])
            });
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(source.clone()), None, true, window, cx);
        });
        cx.update(|_, cx| {
            cx.bind_keys([KeyBinding::new(
                "space g o",
                super::super::CompareBlameCommit,
                Some("VimControl && vim_mode == normal"),
            )])
        });
        bind_compare_keys(&mut cx);
        cx.run_until_parked();
        BlameCompareTest {
            workspace,
            panel,
            source,
            project,
            repository,
            fs,
            cx,
        }
    }

    #[gpui::test]
    async fn test_compare_blame_commit_keyboard_flow(cx: &mut TestAppContext) {
        for style in [DiffViewStyle::Unified, DiffViewStyle::Split] {
            let BlameCompareTest {
                workspace,
                panel,
                source,
                project: _,
                repository,
                fs,
                mut cx,
            } = setup_blame_compare(cx).await;
            let cx = &mut cx;
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.editor.diff_view_style = Some(style)
                    });
                })
            });
            workspace.update_in(cx, |workspace, window, cx| {
                start_comparison(
                    workspace,
                    repository.clone(),
                    branch("refs/heads/main"),
                    branch("refs/heads/feature"),
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            let existing = diff_views(&workspace, cx)
                .into_iter()
                .next()
                .expect("branch diff");
            let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
            list.update_in(cx, |list, window, cx| {
                list.focus_filter(window, cx);
                list.update_filter("added".into(), cx);
            });
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.activate_item(&source, true, true, window, cx)
            });
            assert!(
                !source.read_with(cx, |source, _| source.show_git_blame_gutter()
                    || source.blame().is_some())
            );
            cx.simulate_keystrokes("space g o");
            cx.run_until_parked();
            assert_eq!(diff_views(&workspace, cx), vec![existing.clone()]);
            assert_eq!(shown_path(&existing, cx).as_deref(), Some("src/old.rs"));
            assert!(!diff_has_focus(&existing, cx));
            assert!(cx.update(|window, cx| panel.focus_handle(cx).contains_focused(window, cx)));
            assert!(
                !source.read_with(cx, |source, _| source.show_git_blame_gutter()
                    || source.blame().is_some())
            );
            list.read_with(cx, |list, cx| {
                assert!(!list.filter_visible);
                assert_eq!(
                    list.selected_entry()
                        .expect("selection")
                        .repo_path
                        .as_unix_str(),
                    "src/old.rs"
                );
                assert_eq!(list.entries.len(), 4);
                assert_eq!(
                    list.comparison
                        .as_ref()
                        .expect("comparison")
                        .read(cx)
                        .mode(),
                    ComparisonMode::Committed
                );
            });
            let editor =
                existing.read_with(cx, |view, cx| view.editor().read(cx).rhs_editor().clone());
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                let cursor = editor
                    .selections
                    .newest::<language::Point>(&snapshot.display_snapshot)
                    .head();
                let (_, point) = snapshot
                    .buffer_snapshot()
                    .point_to_buffer_point(cursor)
                    .expect("historical buffer point");
                assert_eq!(point.row, 81);
                assert!(editor.read_only(cx));
                assert!(editor.text(cx).contains("committed line 81"));
            });
            assert!(editor_scroll_y(&editor, cx) > 0.0);
            cx.simulate_keystrokes("j j");
            assert_eq!(shown_path(&existing, cx).as_deref(), Some("src/old.rs"));
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(shown_path(&existing, cx).as_deref(), Some("zzz/binary.dat"));
            assert!(editor.read_with(cx, |editor, cx| {
                editor.text(cx).contains("binary file not shown")
            }));
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.activate_item(&source, true, true, window, cx)
            });
            source.update_in(cx, |source, window, cx| {
                source.toggle_git_blame(&git::Blame, window, cx)
            });
            cx.run_until_parked();
            let blame = source.read_with(cx, |source, _| source.blame().cloned());
            cx.simulate_keystrokes("space g o");
            cx.run_until_parked();
            assert!(source.read_with(cx, |source, _| source.show_git_blame_gutter()));
            assert_eq!(
                source.read_with(cx, |source, _| source.blame().cloned()),
                blame
            );
            assert_eq!(shown_path(&existing, cx).as_deref(), Some("src/old.rs"));
            assert_eq!(diff_views(&workspace, cx), vec![existing.clone()]);
            let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
            let comparison =
                list.read_with(cx, |list, _| list.comparison.clone().expect("comparison"));
            fs.set_branch_name(
                std::path::Path::new(util::path!("/project/.git")),
                Some("feature"),
            );
            cx.run_until_parked();
            assert_eq!(
                comparison.read_with(cx, |comparison, _| comparison.mode()),
                ComparisonMode::Committed
            );
        }
    }

    #[gpui::test]
    async fn test_compare_blame_commit_errors_preserve_comparison(cx: &mut TestAppContext) {
        let BlameCompareTest {
            workspace,
            panel,
            source,
            repository,
            fs,
            mut cx,
            ..
        } = setup_blame_compare(cx).await;
        let cx = &mut cx;
        workspace.update_in(cx, |workspace, window, cx| {
            start_comparison(
                workspace,
                repository,
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        let previous = list.read_with(cx, |list, _| list.comparison.clone().expect("comparison"));
        let view = diff_views(&workspace, cx).into_iter().next().expect("diff");
        let previous_path = shown_path(&view, cx);
        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        let sha = super::super::comparison::tests::FEATURE_SHA
            .parse()
            .expect("valid sha");
        for failure in ["uncommitted", "empty", "missing_file", "shallow", "error"] {
            let mut entry = blame_entry(sha, "src/old.rs");
            if failure == "uncommitted" {
                entry.sha = git::Oid::from_bytes(&[0; 20]).expect("zero oid");
            }
            if failure == "missing_file" {
                entry.filename = "missing.rs".into();
            }
            fs.set_blame_for_repo(
                dot_git,
                vec![(
                    RepoPath::new("src/changed.rs").expect("path"),
                    git::blame::Blame {
                        entries: if failure == "empty" {
                            vec![]
                        } else {
                            vec![entry]
                        },
                        ..Default::default()
                    },
                )],
            );
            set_commit_fixture(&fs, sha, failure == "shallow");
            fs.with_git_state(dot_git, false, |state| {
                state.simulated_commit_diff_error =
                    (failure == "error").then(|| "failed to read commit".into())
            })
            .expect("repo");
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.clear_all_notifications(cx);
                workspace.activate_item(&source, true, true, window, cx);
            });
            cx.simulate_keystrokes("space g o");
            cx.run_until_parked();
            assert_eq!(
                list.read_with(cx, |list, _| list.comparison.clone()),
                Some(previous.clone()),
                "{failure}"
            );
            assert_eq!(shown_path(&view, cx), previous_path, "{failure}");
            assert!(
                !workspace.read_with(cx, |workspace, _| workspace.notification_ids().is_empty()),
                "{failure}"
            );
            assert!(cx.update(|window, cx| source.focus_handle(cx).contains_focused(window, cx)));
        }
        let unsupported = cx.new_window_entity(Editor::multi_line);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.clear_all_notifications(cx);
            workspace.add_item_to_active_pane(Box::new(unsupported), None, true, window, cx);
        });
        cx.dispatch_action(super::super::CompareBlameCommit);
        cx.run_until_parked();
        assert_eq!(
            list.read_with(cx, |list, _| list.comparison.clone()),
            Some(previous)
        );
        assert_eq!(shown_path(&view, cx), previous_path);
        assert!(!workspace.read_with(cx, |workspace, _| workspace.notification_ids().is_empty()));
    }

    #[gpui::test]
    async fn test_compare_blame_commit_cancelled_lookup(cx: &mut TestAppContext) {
        let BlameCompareTest {
            workspace,
            panel,
            source,
            fs,
            mut cx,
            ..
        } = setup_blame_compare(cx).await;
        let cx = &mut cx;
        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        let first_sha = super::super::comparison::tests::FEATURE_SHA
            .parse()
            .expect("sha");
        let second_sha = git::Oid::from_bytes(&[3; 20]).expect("sha");
        set_commit_fixture(&fs, second_sha, false);
        let gate = fs::FakeBlobReadGate::default();
        fs.with_git_state(dot_git, false, |state| {
            state.commit_diff_read_gate = Some(gate.clone())
        })
        .expect("repo");
        cx.simulate_keystrokes("space g o");
        cx.run_until_parked();
        assert!(gate.is_waiting(first_sha));
        fs.set_blame_for_repo(
            dot_git,
            vec![(
                RepoPath::new("src/changed.rs").expect("path"),
                git::blame::Blame {
                    entries: vec![blame_entry(second_sha, "src/old.rs")],
                    ..Default::default()
                },
            )],
        );
        cx.simulate_keystrokes("space g o");
        cx.run_until_parked();
        assert!(gate.is_waiting(second_sha));
        assert!(!gate.is_waiting(first_sha));
        let other = cx.new_window_entity(Editor::multi_line);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(other.clone()), None, true, window, cx)
        });
        cx.run_until_parked();
        gate.open();
        cx.run_until_parked();
        assert!(diff_views(&workspace, cx).is_empty());
        assert!(panel.read_with(cx, |panel, cx| {
            panel.compare_list().read(cx).comparison.is_none()
        }));
        assert!(cx.update(|window, cx| other.focus_handle(cx).contains_focused(window, cx)));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&source, true, true, window, cx)
        });
        cx.simulate_keystrokes("space g o");
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        assert_eq!(
            list.read_with(cx, |list, cx| list
                .comparison
                .as_ref()
                .expect("comparison")
                .read(cx)
                .compared_commit()),
            Some(second_sha)
        );
        let pending = fs::FakeBlobReadGate::default();
        fs.with_git_state(dot_git, false, |state| {
            state.commit_diff_read_gate = Some(pending.clone())
        })
        .expect("repo");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&source, true, true, window, cx)
        });
        cx.simulate_keystrokes("space g o");
        cx.run_until_parked();
        assert!(pending.is_waiting(second_sha));
        list.update_in(cx, |list, window, cx| list.set_comparison(None, window, cx));
        cx.run_until_parked();
        pending.open();
        cx.run_until_parked();
        assert!(list.read_with(cx, |list, _| list.comparison.is_none()));
    }

    #[gpui::test]
    async fn test_compare_blame_commit_from_excerpts_uses_cursor_repository(
        cx: &mut TestAppContext,
    ) {
        let BlameCompareTest {
            workspace,
            panel,
            source,
            project,
            fs,
            mut cx,
            ..
        } = setup_blame_compare(cx).await;
        let cx = &mut cx;
        let other_dot_git = std::path::Path::new(util::path!("/other/.git"));
        fs.insert_tree(
            util::path!("/other"),
            serde_json::json!({ ".git": {}, "other.rs": "a\nb\nc\nd\ne\nf\n" }),
        )
        .await;
        let sha = git::Oid::from_bytes(&[4; 20]).expect("sha");
        fs.set_head_for_repo(
            other_dot_git,
            &[("other.rs", "a\nb\nc\nd\ne\nf\n".into())],
            sha.to_string(),
        );
        fs.set_blame_for_repo(
            other_dot_git,
            vec![(
                RepoPath::new("other.rs").expect("path"),
                git::blame::Blame {
                    entries: vec![blame_entry(sha, "src/old.rs")],
                    ..Default::default()
                },
            )],
        );
        let first_sha = super::super::comparison::tests::FEATURE_SHA
            .parse()
            .expect("sha");
        let diff = fs
            .with_git_state(
                std::path::Path::new(util::path!("/project/.git")),
                false,
                |state| state.commit_diffs.get(&first_sha).expect("fixture").clone(),
            )
            .expect("repo");
        fs.with_git_state(other_dot_git, false, |state| {
            state.commit_diffs.insert(sha, diff);
        })
        .expect("repo");
        let (other_worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(util::path!("/other"), true, cx)
            })
            .await
            .expect("other worktree");
        cx.run_until_parked();
        let other_worktree_id = other_worktree.read_with(cx, |worktree, _| worktree.id());
        let other_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(
                    project::ProjectPath {
                        worktree_id: other_worktree_id,
                        path: util::rel_path::RelPath::from_unix_str("other.rs")
                            .expect("path")
                            .into_arc(),
                    },
                    cx,
                )
            })
            .await
            .expect("other buffer");
        let source_buffer = source.read_with(cx, |source, cx| {
            source.buffer().read(cx).as_singleton().expect("source")
        });
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = multi_buffer::MultiBuffer::new(language::Capability::ReadWrite);
            multibuffer.set_excerpts_for_buffer(
                source_buffer,
                [language::Point::zero()..language::Point::new(5, 0)],
                0,
                cx,
            );
            multibuffer.set_excerpts_for_buffer(
                other_buffer.clone(),
                [language::Point::new(2, 0)..language::Point::new(5, 0)],
                0,
                cx,
            );
            multibuffer
        });
        let excerpt_editor = cx.new_window_entity(|window, cx| {
            Editor::for_multibuffer(multibuffer, Some(project.clone()), window, cx)
        });
        excerpt_editor.update_in(cx, |editor, window, cx| {
            editor.register_addon(NormalModeContext);
            let text_anchor = other_buffer
                .read(cx)
                .anchor_before(language::Point::new(4, 0));
            let anchor = editor
                .buffer()
                .read(cx)
                .snapshot(cx)
                .anchor_in_buffer(text_anchor)
                .expect("excerpt anchor");
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([anchor..anchor])
            });
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(excerpt_editor), None, true, window, cx)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("excerpt editor");
            editor.update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);
                let cursor = editor
                    .selections
                    .newest::<language::Point>(&snapshot.display_snapshot)
                    .head();
                let (_, point) = snapshot
                    .buffer_snapshot()
                    .point_to_buffer_point(cursor)
                    .expect("buffer point");
                assert_eq!(point.row, 4, "source excerpt cursor");
            });
        });
        cx.simulate_keystrokes("space g o");
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        assert_eq!(
            list.read_with(cx, |list, cx| list
                .comparison
                .as_ref()
                .expect("comparison")
                .read(cx)
                .compared_commit()),
            Some(sha)
        );
        let view = diff_views(&workspace, cx).into_iter().next().expect("diff");
        let editor = view.read_with(cx, |view, cx| view.editor().read(cx).rhs_editor().clone());
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            let cursor = editor
                .selections
                .newest::<language::Point>(&snapshot.display_snapshot)
                .head();
            let (_, point) = snapshot
                .buffer_snapshot()
                .point_to_buffer_point(cursor)
                .expect("historical buffer point");
            assert_eq!(point.row, 81);
            assert_eq!(
                editor
                    .file_at(editor.selections.newest_anchor().head(), cx)
                    .expect("file")
                    .worktree_id(cx),
                other_worktree_id
            );
        });
    }

    #[gpui::test]
    async fn test_compare_blame_commit_added_and_deleted_snapshots(cx: &mut TestAppContext) {
        let BlameCompareTest { panel, mut cx, .. } = setup_blame_compare(cx).await;
        let cx = &mut cx;
        cx.simulate_keystrokes("space g o");
        cx.run_until_parked();
        let comparison = panel.read_with(cx, |panel, cx| {
            panel
                .compare_list()
                .read(cx)
                .comparison
                .clone()
                .expect("comparison")
        });
        for (path, new_text, old_text) in [
            ("aaa/new.rs", "added\n", None),
            ("zzz/deleted.rs", "", Some("deleted\n")),
        ] {
            let entry = comparison.read_with(cx, |comparison, _| {
                let ComparisonState::Loaded(entries) = comparison.state() else {
                    panic!("commit should be loaded");
                };
                entries
                    .iter()
                    .find(|entry| entry.repo_path.as_unix_str() == path)
                    .expect("entry")
                    .clone()
            });
            let loaded = comparison
                .update_in(cx, |comparison, window, cx| {
                    comparison.load_file(&entry, window, cx)
                })
                .await
                .expect("snapshot should load");
            assert!(loaded.read_only);
            loaded.buffer.read_with(cx, |buffer, _| {
                assert_eq!(buffer.text(), new_text);
                assert_eq!(buffer.capability(), language::Capability::ReadOnly);
            });
            loaded.diff.read_with(cx, |diff, cx| {
                assert_eq!(diff.base_text_string(cx).as_deref(), old_text)
            });
        }
    }

    #[test]
    fn test_matching_entry_indices() {
        let entries = [
            "README.md",
            "src/CompareList.rs",
            "src/compare_diff_view.rs",
            "crates/editor/src/editor.rs",
        ]
        .map(|path| ComparisonEntry {
            repo_path: RepoPath::new(path).expect("path should be valid"),
            status: git::status::FileStatus::Untracked,
            old_side: super::super::comparison::OldSide::Absent,
            old_path: None,
        });
        for (query, expected) in [
            ("cmp", vec![1, 2]),
            ("cdv", vec![2]),
            ("crates/ed", vec![3]),
            ("ComL", vec![1]),
            ("SRC", vec![1, 2, 3]),
            ("missing", vec![]),
            ("", vec![0, 1, 2, 3]),
        ] {
            assert_eq!(
                matching_entry_indices(&entries, query),
                expected.into_iter().collect::<HashSet<_>>(),
                "query: {query}"
            );
        }
    }

    #[gpui::test]
    async fn test_compare_filter_keyboard_flow(cx: &mut TestAppContext) {
        let (project, repository, fs) = setup("main", cx).await;
        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        let long_text = (0..200)
            .map(|index| format!("line {index}\n"))
            .collect::<String>();
        fs.set_head_for_repo(
            dot_git,
            &[
                ("src/added.rs", long_text),
                ("src/changed.rs", "fn new() {}\n".into()),
            ],
            super::super::comparison::tests::FEATURE_SHA,
        );
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("workspace should exist");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        bind_compare_keys(cx);
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            start_comparison(
                workspace,
                repository.clone(),
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        let view = diff_views(&workspace, cx)
            .into_iter()
            .next()
            .expect("comparison should display a diff");
        let right_editor =
            view.read_with(cx, |view, cx| view.editor().read(cx).rhs_editor().clone());
        let src = RepoPath::new("src").expect("path should be valid");
        cx.simulate_keystrokes("k h");
        list.read_with(cx, |list, _| {
            assert!(list.collapsed_directories.contains(&src));
            assert_eq!(list.rows.len(), 1);
        });

        cx.simulate_keystrokes("/");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<GitPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert!(!list.read_with(cx, |list, _| list.filter_is_visible()));

        cx.simulate_keystrokes("/");
        assert!(cx.update(|window, cx| { list.read(cx).filter_is_focused(window, cx) }));
        cx.simulate_keystrokes("j k h l /");
        list.read_with(cx, |list, _| {
            assert_eq!(list.filter_query, "jkhl/");
            assert!(list.rows.is_empty());
            assert_eq!(list.selected_row, None);
            assert_eq!(list.entries.len(), 3);
        });
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        cx.simulate_keystrokes("enter enter");
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        cx.simulate_keystrokes("escape");
        list.read_with(cx, |list, _| {
            assert!(!list.has_filter());
            assert!(!list.filter_visible);
            assert_eq!(list.rows.len(), 1);
        });

        cx.simulate_keystrokes("/");
        cx.simulate_input("src/chg");
        cx.simulate_keystrokes("enter");
        list.read_with(cx, |list, _| {
            assert_eq!(list.filter_query, "src/chg");
            assert_eq!(list.rows.len(), 2);
            assert!(list.collapsed_directories.contains(&src));
            assert!(list.filtered_collapsed_directories.is_empty());
        });
        assert!(!cx.update(|window, cx| { list.read(cx).filter_is_focused(window, cx) }));
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        cx.simulate_keystrokes("ctrl-f");
        assert!(editor_scroll_y(&right_editor, cx) > 0.);
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));

        cx.dispatch_action(crate::git_panel::ActivateChangesTab);
        cx.run_until_parked();
        cx.simulate_keystrokes("/");
        assert!(!cx.update(|window, cx| { list.read(cx).filter_is_focused(window, cx) }));
        cx.dispatch_action(super::super::ActivateCompareTab);
        cx.run_until_parked();
        assert_eq!(
            list.read_with(cx, |list, _| list.filter_query.clone()),
            "src/chg"
        );

        cx.simulate_keystrokes("h");
        assert_eq!(list.read_with(cx, |list, _| list.rows.len()), 1);
        cx.simulate_keystrokes("l j enter");
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
        assert_eq!(diff_views(&workspace, cx), vec![view.clone()]);
        assert!(cx.update(|window, cx| panel.focus_handle(cx).contains_focused(window, cx)));
        cx.simulate_keystrokes("escape");
        list.read_with(cx, |list, _| {
            assert!(!list.has_filter());
            assert!(!list.filter_visible);
            assert!(list.collapsed_directories.contains(&src));
            assert_eq!(list.rows.len(), 1);
        });
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
        cx.simulate_keystrokes("/");
        cx.simulate_input("chg");
        cx.simulate_keystrokes("enter");
        list.update_in(cx, |list, window, cx| {
            list.set_comparison(None, window, cx);
        });
        cx.run_until_parked();
        list.read_with(cx, |list, _| {
            assert!(list.comparison.is_none());
            assert!(!list.has_filter());
            assert!(!list.filter_visible);
            assert!(list.rows.is_empty());
        });
    }

    #[gpui::test]
    async fn test_refresh_keeps_the_displayed_file(cx: &mut TestAppContext) {
        let (project, repository, fs) = setup("main", cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("workspace should exist");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        bind_compare_keys(cx);
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            start_comparison(
                workspace,
                repository.clone(),
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let view = diff_views(&workspace, cx)
            .into_iter()
            .next()
            .expect("comparison should display a diff");
        let right_editor =
            view.read_with(cx, |view, cx| view.editor().read(cx).rhs_editor().clone());
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        cx.simulate_keystrokes("j /");
        cx.simulate_input("chg");
        cx.simulate_keystrokes("enter");
        let assert_selection = |cx: &mut VisualTestContext| {
            assert_eq!(
                list.read_with(cx, |list, _| list.filter_query.clone()),
                "chg"
            );
            assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
            assert_eq!(
                list.read_with(cx, |list, _| {
                    list.selected_entry()
                        .map(|entry| entry.repo_path.as_unix_str().to_string())
                })
                .as_deref(),
                Some("src/changed.rs")
            );
            assert!(
                cx.update(|window, cx| { panel.focus_handle(cx).contains_focused(window, cx) })
            );
        };
        let settle_refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        };
        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        for (branch_name, read_only) in [("feature", false), ("main", true)] {
            fs.set_branch_name(dot_git, Some(branch_name));
            settle_refresh(cx);
            assert_selection(cx);
            assert_eq!(
                right_editor.read_with(cx, |editor, cx| editor.read_only(cx)),
                read_only
            );
        }

        let refresh_head = |contents: &[(&str, String)], sha: &str, cx: &mut VisualTestContext| {
            fs.set_head_for_repo(dot_git, contents, sha);
            fs.with_git_state(dot_git, true, |state| {
                state.refs.insert("refs/heads/feature".into(), sha.into());
            })
            .expect("repository should exist");
            settle_refresh(cx);
        };
        let other_editor = cx.new_window_entity(Editor::single_line);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(other_editor.clone()),
                None,
                true,
                window,
                cx,
            );
            workspace.focus_panel::<GitPanel>(window, cx);
        });
        refresh_head(
            &[
                ("src/added.rs", "updated added\n".into()),
                ("src/changed.rs", "updated changed\n".into()),
            ],
            "3333333333333333333333333333333333333333",
            cx,
        );
        assert_selection(cx);
        assert_eq!(
            right_editor.read_with(cx, |editor, cx| {
                editor.buffer().read(cx).snapshot(cx).text()
            }),
            "updated added\n"
        );
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .map(|item| item.item_id())
            }),
            Some(other_editor.item_id()),
            "refreshing a hidden diff must not activate it"
        );

        refresh_head(
            &[("src/changed.rs", "updated changed\n".into())],
            "4444444444444444444444444444444444444444",
            cx,
        );
        assert_selection(cx);
        assert_eq!(
            diff_views(&workspace, cx),
            vec![view.clone()],
            "removing the displayed path keeps the existing view"
        );
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.remove_item(view.item_id(), false, false, window, cx);
            });
        });
        refresh_head(
            &[
                ("src/added.rs", "added again\n".into()),
                ("src/changed.rs", "updated changed\n".into()),
            ],
            "5555555555555555555555555555555555555555",
            cx,
        );
        assert!(diff_views(&workspace, cx).is_empty());
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .map(|item| item.item_id())
            }),
            Some(other_editor.item_id())
        );
        workspace.update_in(cx, |workspace, window, cx| {
            start_comparison(
                workspace,
                repository.clone(),
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        list.read_with(cx, |list, _| {
            assert!(!list.has_filter());
            assert!(!list.filter_visible);
            assert_eq!(list.entries.len(), 3);
        });
    }

    #[gpui::test]
    async fn test_scroll_diff_from_compare_list(cx: &mut TestAppContext) {
        for diff_view_style in [DiffViewStyle::Unified, DiffViewStyle::Split] {
            let (project, repository, fs) = setup("main", cx).await;
            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(diff_view_style);
                    settings.editor.scroll_beyond_last_line = Some(ScrollBeyondLastLine::Off);
                });
            });
            let old_text = (0..200)
                .map(|index| format!("line {index}\n"))
                .collect::<String>();
            let new_text = old_text.replacen("line 0", "changed line 0", 1);
            let dot_git = std::path::Path::new(util::path!("/project/.git"));
            fs.set_merge_base_content_for_repo(dot_git, &[("src/changed.rs", old_text)]);
            fs.set_head_for_repo(
                dot_git,
                &[
                    ("src/changed.rs", new_text),
                    ("src/other.rs", "other file\n".into()),
                ],
                super::super::comparison::tests::FEATURE_SHA,
            );
            let window_handle =
                cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
            let workspace = window_handle
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .expect("workspace should exist");
            let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
            cx.simulate_resize(size(px(1600.), px(900.)));
            bind_compare_keys(cx);
            let panel = workspace.update_in(cx, GitPanel::new_test);
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.add_panel(panel.clone(), window, cx);
                workspace.focus_panel::<GitPanel>(window, cx);
                panel.update(cx, |panel, cx| panel.activate_compare_tab(window, cx));
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("ctrl-f ctrl-b");
            assert!(diff_views(&workspace, cx).is_empty());

            workspace.update_in(cx, |workspace, window, cx| {
                start_comparison(
                    workspace,
                    repository.clone(),
                    branch("refs/heads/main"),
                    branch("refs/heads/feature"),
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            let view = diff_views(&workspace, cx)
                .into_iter()
                .next()
                .expect("comparison should display a diff");
            let editor = view.read_with(cx, |view, _| view.editor().clone());
            let (right_editor, left_editor) = editor.read_with(cx, |editor, _| {
                (editor.rhs_editor().clone(), editor.lhs_editor().cloned())
            });
            assert_eq!(
                left_editor.is_some(),
                diff_view_style == DiffViewStyle::Split
            );
            right_editor.update_in(cx, |editor, window, cx| {
                editor.set_scroll_position(point(0., 0.), window, cx);
            });
            cx.run_until_parked();
            let visible_line_count = right_editor.read_with(cx, |editor, _| {
                editor
                    .visible_line_count()
                    .expect("editor should be laid out")
            });
            assert!((2.0..200.0).contains(&visible_line_count));
            let selections =
                right_editor.read_with(cx, |editor, _| editor.selections.disjoint_anchors_arc());
            let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
            let sidebar_state = |cx: &mut VisualTestContext| {
                list.read_with(cx, |list, _| {
                    (
                        list.selected_row,
                        list.scroll_handle.0.borrow().base_handle.offset(),
                    )
                })
            };
            cx.simulate_keystrokes("j");
            assert_eq!(sidebar_state(cx).0, Some(2));
            assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
            let initial_sidebar_state = sidebar_state(cx);
            let assert_unchanged = |cx: &mut VisualTestContext| {
                assert_eq!(sidebar_state(cx), initial_sidebar_state);
                assert_eq!(diff_views(&workspace, cx), vec![view.clone()]);
                assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
                assert_eq!(
                    right_editor
                        .read_with(cx, |editor, _| { editor.selections.disjoint_anchors_arc() }),
                    selections
                );
                assert!(
                    cx.update(|window, cx| { panel.focus_handle(cx).contains_focused(window, cx) })
                );
            };

            cx.simulate_keystrokes("ctrl-f");
            let scrolled = editor_scroll_y(&right_editor, cx);
            assert!((scrolled - (visible_line_count / 2.).trunc()).abs() < 1.);
            assert_unchanged(cx);
            if let Some(left_editor) = &left_editor {
                assert_eq!(editor_scroll_y(left_editor, cx), scrolled);
            }
            cx.simulate_keystrokes("ctrl-b");
            assert_eq!(editor_scroll_y(&right_editor, cx), 0.);
            assert_unchanged(cx);

            cx.simulate_keystrokes(&"ctrl-f ".repeat(20));
            let bottom = editor_scroll_y(&right_editor, cx);
            assert!(bottom > scrolled);
            cx.simulate_keystrokes("ctrl-f");
            assert_eq!(editor_scroll_y(&right_editor, cx), bottom);
            cx.simulate_keystrokes(&"ctrl-b ".repeat(20));
            assert_eq!(editor_scroll_y(&right_editor, cx), 0.);
            cx.simulate_keystrokes("ctrl-b");
            assert_eq!(editor_scroll_y(&right_editor, cx), 0.);
            assert_unchanged(cx);

            cx.simulate_keystrokes("k ctrl-f");
            let confirmed_scroll = editor_scroll_y(&right_editor, cx);
            cx.simulate_keystrokes("g f");
            assert_eq!(editor_scroll_y(&right_editor, cx), confirmed_scroll);
            assert!(cx.update(|window, cx| panel.focus_handle(cx).contains_focused(window, cx)));
            cx.simulate_keystrokes("g f");
            assert_eq!(editor_scroll_y(&right_editor, cx), confirmed_scroll);
            assert!(diff_has_focus(&view, cx));
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<GitPanel>(window, cx)
            });

            cx.dispatch_action(menu::SelectPrevious);
            cx.run_until_parked();
            assert_eq!(sidebar_state(cx).0, Some(0));
            cx.simulate_keystrokes("ctrl-f");
            assert!(editor_scroll_y(&right_editor, cx) > 0.);
            assert_eq!(sidebar_state(cx).0, Some(0));
            assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));

            let other_editor = cx.new_window_entity(Editor::single_line);
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.add_item_to_active_pane(
                    Box::new(other_editor.clone()),
                    None,
                    true,
                    window,
                    cx,
                );
                workspace.focus_panel::<GitPanel>(window, cx);
            });
            cx.run_until_parked();
            let hidden_scroll = editor_scroll_y(&right_editor, cx);
            cx.simulate_keystrokes("ctrl-f");
            assert_eq!(editor_scroll_y(&right_editor, cx), hidden_scroll);
            assert_eq!(
                workspace.read_with(cx, |workspace, cx| {
                    workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .map(|item| item.item_id())
                }),
                Some(other_editor.item_id())
            );
            cx.simulate_keystrokes("ctrl-b");
            assert_eq!(editor_scroll_y(&right_editor, cx), hidden_scroll);
            workspace.update_in(cx, |workspace, window, cx| {
                let pane = workspace.active_pane().clone();
                pane.update(cx, |pane, cx| {
                    pane.remove_item(other_editor.item_id(), false, false, window, cx);
                });
            });
            cx.run_until_parked();

            view.update(cx, |view, cx| {
                view.show_error("Cannot load file".into(), "feature since main".into(), cx);
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("ctrl-f ctrl-b");
            assert_eq!(shown_path(&view, cx), None);
            assert_eq!(diff_views(&workspace, cx), vec![view.clone()]);

            workspace.update_in(cx, |workspace, window, cx| {
                let pane = workspace.active_pane().clone();
                pane.update(cx, |pane, cx| {
                    pane.remove_item(view.item_id(), false, false, window, cx);
                });
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("ctrl-f ctrl-b");
            assert!(diff_views(&workspace, cx).is_empty());
            assert!(
                cx.update(|window, cx| { panel.focus_handle(cx).contains_focused(window, cx) })
            );
        }
    }

    #[gpui::test]
    async fn test_compare_tree_folders_and_paging(cx: &mut TestAppContext) {
        let (project, repository, _fs) = setup("main", cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            start_comparison(
                workspace,
                repository.clone(),
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        let state = |cx: &mut VisualTestContext| {
            list.read_with(cx, |list, _| (list.rows.len(), list.selected_row))
        };
        let shown = |cx: &mut VisualTestContext| {
            list.read_with(cx, |list, _| {
                list.shown
                    .as_ref()
                    .map(|file| file.entry.repo_path.as_unix_str().to_string())
            })
        };
        let settle = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
        };

        assert_eq!(
            state(cx),
            (4, Some(1)),
            "src/ plus three files; the first file is selected"
        );
        assert_eq!(shown(cx).as_deref(), Some("src/added.rs"));

        cx.dispatch_action(menu::SelectPrevious);
        settle(cx);
        assert_eq!(state(cx), (4, Some(0)));
        assert_eq!(
            shown(cx).as_deref(),
            Some("src/added.rs"),
            "a selected folder keeps the last file's diff"
        );

        cx.dispatch_action(super::super::CollapseCompareEntry);
        cx.run_until_parked();
        assert_eq!(
            state(cx),
            (1, Some(0)),
            "collapsing hides the folder's files"
        );
        cx.dispatch_action(super::super::ExpandCompareEntry);
        cx.run_until_parked();
        assert_eq!(state(cx), (4, Some(0)));

        cx.dispatch_action(menu::SelectLast);
        settle(cx);
        assert_eq!(state(cx), (4, Some(3)));
        cx.dispatch_action(super::super::CollapseCompareEntry);
        cx.run_until_parked();
        assert_eq!(
            state(cx),
            (1, Some(0)),
            "collapsing from a file closes and selects its folder"
        );
        cx.dispatch_action(super::super::ExpandCompareEntry);
        cx.run_until_parked();

        cx.dispatch_action(super::super::ScrollCompareListDown);
        settle(cx);
        assert_eq!(
            state(cx),
            (4, Some(0)),
            "scrolling leaves the selection alone"
        );
        assert_eq!(shown(cx).as_deref(), Some("src/added.rs"));

        cx.dispatch_action(super::super::SelectCompareHalfPageDown);
        settle(cx);
        let (_, selected_row) = state(cx);
        assert!(
            selected_row.is_some_and(|row| row > 0),
            "the selection moves down"
        );
    }

    #[gpui::test]
    async fn test_half_page_scrolling_and_selection(cx: &mut TestAppContext) {
        let (project, repository, fs) = setup("main", cx).await;
        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        let many_files = (0..60)
            .map(|index| {
                (
                    format!("src/many/file_{index:02}.rs"),
                    format!("// {index}\n"),
                )
            })
            .collect::<Vec<_>>();
        fs.set_merge_base_content_for_repo(
            dot_git,
            &many_files
                .iter()
                .map(|(path, content)| (path.as_str(), format!("{content}// old\n")))
                .collect::<Vec<_>>(),
        );
        fs.set_head_for_repo(
            dot_git,
            &many_files
                .iter()
                .map(|(path, content)| (path.as_str(), content.clone()))
                .collect::<Vec<_>>(),
            super::super::comparison::tests::FEATURE_SHA,
        );
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            start_comparison(
                workspace,
                repository.clone(),
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        let scroll_y = |cx: &mut VisualTestContext| {
            list.read_with(cx, |list, _| {
                list.scroll_handle.0.borrow().base_handle.offset().y
            })
        };
        let selected_row =
            |cx: &mut VisualTestContext| list.read_with(cx, |list, _| list.selected_row);
        assert_eq!(list.read_with(cx, |list, _| list.rows.len()), 61);
        assert_eq!(selected_row(cx), Some(1));
        assert_eq!(scroll_y(cx), px(0.));

        cx.dispatch_action(super::super::ScrollCompareListDown);
        cx.run_until_parked();
        let scrolled = scroll_y(cx);
        assert!(scrolled < px(0.), "the list scrolls down");
        assert_eq!(
            selected_row(cx),
            Some(1),
            "scrolling leaves the selection alone"
        );
        cx.dispatch_action(super::super::ScrollCompareListUp);
        cx.run_until_parked();
        assert_eq!(scroll_y(cx), px(0.));

        let rows_per_page = list.read_with(cx, |list, _| list.rows_per_page());
        assert!(rows_per_page > 2, "the test window fits several rows");
        cx.dispatch_action(super::super::SelectCompareHalfPageDown);
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(1 + rows_per_page / 2));
        cx.dispatch_action(super::super::SelectCompareHalfPageUp);
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(1));

        bind_compare_keys(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<GitPanel>(window, cx);
        });
        let view = diff_views(&workspace, cx).into_iter().next().unwrap();
        let original_path = shown_path(&view, cx);
        let half_page = (rows_per_page / 2).max(1);
        cx.simulate_keystrokes("ctrl-d");
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(1 + half_page));
        cx.simulate_keystrokes("ctrl-d");
        cx.run_until_parked();
        let after_paging = selected_row(cx).unwrap();
        assert_eq!(after_paging, 1 + half_page * 2);
        let paged_offset = scroll_y(cx);
        assert!(paged_offset < px(0.));
        let row_height = list.read_with(cx, |list, _| {
            list.scroll_handle
                .0
                .borrow()
                .last_item_size
                .unwrap()
                .contents
                .height
                / list.rows.len() as f32
        });
        cx.simulate_keystrokes("j");
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(after_paging + 1));
        assert!((scroll_y(cx) - paged_offset).abs() <= row_height + px(1.));
        cx.simulate_keystrokes("k");
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(after_paging));
        assert_eq!(scroll_y(cx), paged_offset);
        cx.simulate_keystrokes("ctrl-u");
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(after_paging - half_page));

        let row_count = list.read_with(cx, |list, _| list.rows.len());
        for _ in 0..row_count.div_ceil(half_page) {
            cx.simulate_keystrokes("ctrl-d");
            cx.run_until_parked();
        }
        assert_eq!(selected_row(cx), Some(row_count - 1));
        let bottom_offset = scroll_y(cx);
        cx.simulate_keystrokes("ctrl-d j");
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(row_count - 1));
        assert_eq!(scroll_y(cx), bottom_offset);
        for _ in 0..row_count.div_ceil(half_page) {
            cx.simulate_keystrokes("ctrl-u");
            cx.run_until_parked();
        }
        assert_eq!(selected_row(cx), Some(0));
        cx.simulate_keystrokes("ctrl-u k");
        cx.run_until_parked();
        assert_eq!(selected_row(cx), Some(0));
        assert_eq!(scroll_y(cx), px(0.));

        cx.simulate_keystrokes("/");
        cx.simulate_input("file_0");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (filtered_count, filtered_selection, filtered_half_page) =
            list.read_with(cx, |list, _| {
                assert_eq!(list.filter_query, "file_0");
                (
                    list.rows.len(),
                    list.selected_row.unwrap(),
                    (list.rows_per_page() / 2).max(1),
                )
            });
        assert!(filtered_count > 1 && filtered_count < row_count);
        cx.simulate_keystrokes("ctrl-d");
        cx.run_until_parked();
        let filtered_after_paging =
            (filtered_selection + filtered_half_page).min(filtered_count - 1);
        assert_eq!(selected_row(cx), Some(filtered_after_paging));
        cx.simulate_keystrokes("ctrl-u");
        cx.run_until_parked();
        assert_eq!(
            selected_row(cx),
            Some(filtered_after_paging.saturating_sub(filtered_half_page))
        );
        assert_eq!(shown_path(&view, cx), original_path);
        assert!(
            cx.update(|window, cx| panel.read(cx).focus_handle(cx).contains_focused(window, cx))
        );

        cx.simulate_keystrokes("/");
        cx.simulate_input("missing-file");
        cx.simulate_keystrokes("enter ctrl-d ctrl-u j k");
        cx.run_until_parked();
        assert!(list.read_with(cx, |list, _| list.rows.is_empty()));
        assert_eq!(selected_row(cx), None);
        assert_eq!(shown_path(&view, cx), original_path);
    }

    #[gpui::test]
    async fn test_compare_tab_shows_confirmed_file_in_one_tab(cx: &mut TestAppContext) {
        let (project, repository, fs) = setup("main", cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        bind_compare_keys(cx);
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            start_comparison(
                workspace,
                repository.clone(),
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let views = diff_views(&workspace, cx);
        assert_eq!(views.len(), 1);
        let view = views
            .into_iter()
            .next()
            .expect("comparison should display a diff");
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        let panel_has_focus = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| panel.focus_handle(cx).contains_focused(window, cx))
        };
        assert!(panel_has_focus(cx), "focus stays in the panel");

        cx.simulate_keystrokes("j shift-g g g j j");
        assert_eq!(diff_views(&workspace, cx), vec![view.clone()]);
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        assert_eq!(list.read_with(cx, |list, _| list.selected_row), Some(2));
        assert!(
            panel_has_focus(cx),
            "moving the selection keeps focus in the panel"
        );

        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("g f g f");
        assert_eq!(gate.waiting(), 1);
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        cx.simulate_keystrokes("j");
        assert_eq!(list.read_with(cx, |list, _| list.selected_row), Some(3));
        assert_eq!(gate.waiting(), 1, "navigation keeps the confirmed load");
        cx.simulate_keystrokes("/");
        cx.simulate_input("deleted");
        cx.simulate_keystrokes("enter");
        assert_eq!(gate.waiting(), 1, "filtering keeps the confirmed load");
        gate.open();
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
        assert!(
            panel_has_focus(cx),
            "later navigation cancels the pending focus transfer"
        );
        cx.simulate_keystrokes("escape");

        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("g f");
        assert_eq!(gate.waiting(), 1);
        cx.simulate_keystrokes("k g f");
        gate.open();
        cx.run_until_parked();
        assert_eq!(
            shown_path(&view, cx).as_deref(),
            Some("src/changed.rs"),
            "confirming the displayed file cancels another pending load"
        );
        assert!(panel_has_focus(cx));
        cx.simulate_keystrokes("g f");
        assert!(diff_has_focus(&view, cx));

        list.update_in(cx, |list, window, cx| {
            list.select_first(window, cx);
            list.select_next(window, cx);
            list.confirm(window, cx);
            list.select_last(window, cx);
            list.confirm(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/deleted.rs"));
        assert_eq!(diff_views(&workspace, cx), vec![view.clone()]);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<GitPanel>(window, cx)
        });

        let file_position = list.read_with(cx, |list, _| {
            let state = list.scroll_handle.0.borrow();
            let bounds = state.base_handle.bounds();
            let row_height = state
                .last_item_size
                .expect("list should be laid out")
                .contents
                .height
                / list.rows.len() as f32;
            point(
                bounds.left() + px(40.),
                bounds.top() + state.base_handle.offset().y + row_height * 1.5,
            )
        });
        cx.simulate_click(file_position, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/added.rs"));
        assert!(panel_has_focus(cx), "clicking keeps focus in the panel");
        cx.simulate_keystrokes("enter");
        assert!(
            panel_has_focus(cx),
            "a mouse preview does not count as confirmation"
        );
        cx.simulate_click(file_position, Modifiers::default());
        cx.simulate_keystrokes("enter");
        assert!(panel_has_focus(cx), "clicking resets keyboard confirmation");
        cx.simulate_keystrokes("g f");
        assert!(diff_has_focus(&view, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.remove_item(view.item_id(), false, false, window, cx)
            });
            workspace.focus_panel::<GitPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        assert!(diff_views(&workspace, cx).is_empty());
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let views = diff_views(&workspace, cx);
        assert_eq!(views.len(), 1, "confirmation reopens a closed diff tab");
        assert_ne!(views[0], view);
        assert_eq!(shown_path(&views[0], cx).as_deref(), Some("src/changed.rs"));
        assert!(panel_has_focus(cx));
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert!(diff_has_focus(&views[0], cx));
    }

    #[gpui::test]
    async fn test_keyboard_confirmation_focus_and_delayed_loads(cx: &mut TestAppContext) {
        let (project, repository, fs) = setup("main", cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        bind_compare_keys(cx);
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            start_comparison(
                workspace,
                repository,
                branch("refs/heads/main"),
                branch("refs/heads/feature"),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let list = panel.read_with(cx, |panel, _| panel.compare_list().clone());
        let view = diff_views(&workspace, cx).into_iter().next().unwrap();
        let panel_has_focus = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| panel.focus_handle(cx).contains_focused(window, cx))
        };
        let select_row = |row, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<GitPanel>(window, cx)
            });
            list.update_in(cx, |list, window, cx| {
                list.select_row(|_, _| Some(row), window, cx)
            });
        };
        assert!(
            panel_has_focus(cx),
            "the initial preview retains sidebar focus"
        );
        for (first_confirmation, second_confirmation) in [
            ("enter", "enter"),
            ("g f", "g f"),
            ("enter", "g f"),
            ("g f", "enter"),
        ] {
            select_row(1, cx);
            cx.simulate_keystrokes(first_confirmation);
            cx.run_until_parked();
            assert!(
                panel_has_focus(cx),
                "the first keyboard confirmation keeps sidebar focus"
            );
            cx.simulate_keystrokes(second_confirmation);
            cx.run_until_parked();
            assert!(
                diff_has_focus(&view, cx),
                "the second keyboard confirmation focuses the editor"
            );
        }

        select_row(1, cx);
        cx.simulate_keystrokes("enter j k enter");
        assert!(
            panel_has_focus(cx),
            "navigation resets keyboard confirmation"
        );
        cx.simulate_keystrokes("g f");
        assert!(diff_has_focus(&view, cx));

        select_row(1, cx);
        cx.simulate_keystrokes("enter /");
        cx.simulate_input("added");
        cx.simulate_keystrokes("enter enter");
        assert!(
            panel_has_focus(cx),
            "filtering resets keyboard confirmation"
        );
        cx.simulate_keystrokes("g f");
        assert!(diff_has_focus(&view, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<GitPanel>(window, cx)
        });
        cx.simulate_keystrokes("escape");

        let dot_git = std::path::Path::new(util::path!("/project/.git"));
        select_row(2, cx);
        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("enter");
        assert_eq!(gate.waiting(), 1);
        gate.open();
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
        assert!(
            panel_has_focus(cx),
            "the first confirmation only previews a loaded file"
        );
        cx.simulate_keystrokes("enter");
        assert!(diff_has_focus(&view, cx));

        select_row(1, cx);
        cx.simulate_keystrokes("enter");
        assert!(panel_has_focus(cx));
        select_row(2, cx);
        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("enter");
        assert_eq!(gate.waiting(), 1);
        assert!(panel_has_focus(cx));
        cx.simulate_keystrokes("g f");
        assert_eq!(
            gate.waiting(),
            1,
            "confirming the pending file reuses its load"
        );
        gate.open();
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
        assert!(
            diff_has_focus(&view, cx),
            "a confirmed load focuses the editor on completion"
        );

        select_row(3, cx);
        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("g f g f");
        assert_eq!(gate.waiting(), 1);
        let other_editor = cx.new_window_entity(Editor::single_line);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(other_editor.clone()),
                None,
                true,
                window,
                cx,
            );
        });
        gate.open();
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/deleted.rs"));
        assert!(cx.update(|window, cx| other_editor.focus_handle(cx).is_focused(window)));
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_item(cx)
                .unwrap()
                .item_id()),
            other_editor.entity_id(),
            "a delayed load does not reactivate the diff after switching tabs"
        );

        select_row(2, cx);
        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("enter enter");
        assert_eq!(gate.waiting(), 1);
        workspace.update_in(cx, |_, window, cx| {
            other_editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<GitPanel>(window, cx);
        });
        cx.run_until_parked();
        gate.open();
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/changed.rs"));
        assert!(
            panel_has_focus(cx),
            "leaving and returning to the sidebar cancels the focus request"
        );

        select_row(3, cx);
        let gate = fs.install_blob_read_gate_for_repo(dot_git);
        cx.simulate_keystrokes("g f g f");
        assert_eq!(gate.waiting(), 1);
        cx.simulate_keystrokes("/");
        cx.simulate_input("changed");
        gate.open();
        cx.run_until_parked();
        assert_eq!(shown_path(&view, cx).as_deref(), Some("src/deleted.rs"));
        assert!(cx.update(|window, cx| list.read(cx).filter_is_focused(window, cx)));
        cx.simulate_keystrokes("enter escape");
        select_row(0, cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            panel_has_focus(cx),
            "directory confirmation retains sidebar focus"
        );
    }
}
