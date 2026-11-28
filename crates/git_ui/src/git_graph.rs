pub use crate::commit_context_menu::{CopyCommitSha, CopyCommitTag, OpenCommitView};
use crate::{
    commit_context_menu::{CommitContextMenuData, CommitContextMenuSource, commit_context_menu},
    commit_tooltip::CommitAvatar,
    commit_view::CommitView,
    git_graph_actions::{
        CommitMenuTarget, GitRunner, GraphActions, add_commit_actions, add_ref_actions,
        classify_ref, is_remote_decoration, load_commit_authors, load_reflog_commits,
        open_repository_settings, stash_context_menu, stash_name, uncommitted_changes_context_menu,
    },
    git_status_icon,
};
use collections::{BTreeMap, HashMap, HashSet, IndexSet};
use db::kvp::KeyValueStore;
use editor::Editor;
use file_icons::FileIcons;
use git::{
    BuildCommitPermalinkParams, GitHostingProviderRegistry, GitRemote, Oid, ParsedGitRemote,
    parse_git_remote_url,
    repository::{InitialGraphCommitData, LogOrder, LogSource, RepoPath, SearchCommitArgs},
    status::{FileStatus, StatusCode, TrackedStatus},
};
use gpui::{
    Action, Anchor, AnyElement, App, Bounds, ClickEvent, ClipboardItem, DefiniteLength,
    DismissEvent, DragMoveEvent, ElementId, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Hsla, MouseButton, MouseDownEvent, PathBuilder, Pixels, Point, ScrollHandle,
    ScrollStrategy, ScrollWheelEvent, SharedString, Subscription, Task, TextStyleRefinement,
    UniformListScrollHandle, WeakEntity, Window, actions, anchored, deferred, point, prelude::*,
    px, uniform_list,
};
use i18n::{n, t};
use language::line_diff;
use markdown::{Markdown, MarkdownElement};
use menu::{Cancel, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use picker::{Picker, PickerDelegate};
use project::{
    ProjectPath,
    git_store::{
        CommitDataState, CommitDiff, CommitFile, GitGraphEvent, GitStore, GitStoreEvent,
        GraphDataResponse, Repository, RepositoryEvent, RepositoryId,
    },
    project_settings::ProjectSettings,
};
use settings::{GitGraphDateFormat, Settings as _};
use smallvec::{SmallVec, smallvec};
use std::{
    cell::Cell,
    collections::BTreeSet,
    ops::Range,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use wu_actions::{
    buffer_search,
    search::{SelectNextMatch, SelectPreviousMatch, ToggleCaseSensitive},
};

use theme::AccentColors;
use time::{OffsetDateTime, UtcOffset, format_description::BorrowedFormatItem};
use ui::{
    ButtonLike, Checkbox, Chip, ColumnWidthConfig, CommonAnimationExt as _, ContextMenu, DiffStat,
    Divider, HeaderResizeInfo, HighlightedLabel, IndentGuideColors, ListItem, ListItemSpacing,
    PopoverMenu, RedistributableColumnsState, ScrollableHandle, Table, TableInteractionState,
    TableRenderContext, TableResizeBehavior, ToggleState, Tooltip, WithScrollbar,
    bind_redistributable_columns, prelude::*, redistribute_hidden_fractions,
    redistribute_hidden_widths, render_redistributable_columns_resize_handles, render_table_header,
    table_row::TableRow,
};
use util::{ResultExt, debug_panic};
use workspace::{
    ItemNavHistory, ModalView, Workspace,
    item::{Item, ItemEvent, TabTooltipContent},
    notifications::NotificationId,
};

const COMMIT_CIRCLE_RADIUS: Pixels = px(3.5);
const FOCUSED_BRANCH_COMMIT_CIRCLE_RADIUS: Pixels = px(5.);
/// Space between the checked out commit's dot and the ring around it.
const HEAD_RING_GAP: Pixels = px(3.);
const COMMIT_CIRCLE_STROKE_WIDTH: Pixels = px(1.5);
const FOCUSED_BRANCH_LINE_WIDTH: Pixels = px(3.5);
// Lines are painted in ascending layer order, so the focused branch's lines go on top of the others.
const FOCUSED_BRANCH_LINE_LAYER: usize = usize::MAX / 2;
const FLASH_DURATION: Duration = Duration::from_millis(2000);
const GIT_GRAPH_TAB_ICON: &str = "icon_themes/wu/git_graph.svg";
const VIEW_OPTIONS_NAMESPACE: &str = "git_graph_view_options";
const LANE_WIDTH: Pixels = px(16.0);
pub(crate) const LEFT_PADDING: Pixels = px(12.0);
pub(crate) const LINE_WIDTH: Pixels = px(1.5);
const RESIZE_HANDLE_WIDTH: f32 = 8.0;
const COPIED_STATE_DURATION: Duration = Duration::from_secs(2);
const COMMIT_TAG_LIST_WIDTH_IN_REMS: Rems = rems(10.);
const TREE_INDENT: f32 = 20.0;
const TABLE_COLUMN_COUNT: usize = 4;
const ROW_VERTICAL_PADDING: Pixels = px(4.0);

struct CopiedState {
    copied_at: Option<Instant>,
}

impl CopiedState {
    fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { copied_at: None }
    }

    fn is_copied(&self) -> bool {
        self.copied_at
            .map(|t| t.elapsed() < COPIED_STATE_DURATION)
            .unwrap_or(false)
    }

    fn mark_copied(&mut self) {
        self.copied_at = Some(Instant::now());
    }
}

struct DraggedSplitHandle;

struct CommitTagPicker {
    picker: Entity<Picker<CommitTagPickerDelegate>>,
}

impl CommitTagPicker {
    fn new(tag_names: Vec<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = CommitTagPickerDelegate {
            picker: cx.entity().downgrade(),
            tag_names,
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            Picker::nonsearchable_uniform_list(delegate, window, cx)
                .initial_width(COMMIT_TAG_LIST_WIDTH_IN_REMS)
        });
        Self { picker }
    }
}

impl EventEmitter<DismissEvent> for CommitTagPicker {}
impl ModalView for CommitTagPicker {}

impl Focusable for CommitTagPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for CommitTagPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().child(self.picker.clone())
    }
}

struct CommitTagPickerDelegate {
    picker: WeakEntity<CommitTagPicker>,
    tag_names: Vec<SharedString>,
    selected_index: usize,
}

impl PickerDelegate for CommitTagPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "commit-tag"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        t!("Copy Tag").as_str().into()
    }

    fn match_count(&self) -> usize {
        self.tag_names.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        _query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(tag_name) = self.tag_names.get(self.selected_index) {
            cx.write_to_clipboard(ClipboardItem::new_string(tag_name.to_string()));
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker
            .update(cx, |_this, cx| cx.emit(DismissEvent))
            .ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(self.tag_names.get(ix)?.clone())),
        )
    }
}

#[derive(Clone)]
struct ChangedFileEntry {
    status: FileStatus,
    file_name: SharedString,
    dir_path: SharedString,
    repo_path: RepoPath,
    /// Lines added and removed, unknown until the diff is measured and for binary files.
    line_counts: Option<(usize, usize)>,
}

impl ChangedFileEntry {
    fn from_commit_file(
        file: &CommitFile,
        line_counts: &HashMap<RepoPath, (usize, usize)>,
        _cx: &App,
    ) -> Self {
        let file_name: SharedString = file
            .path
            .file_name()
            .map(|n| n.to_string())
            .unwrap_or_default()
            .into();
        let dir_path: SharedString = file
            .path
            .parent()
            .map(|p| p.as_unix_str().to_string())
            .unwrap_or_default()
            .into();

        let status_code = match (&file.old_text, &file.new_text) {
            (None, Some(_)) => StatusCode::Added,
            (Some(_), None) => StatusCode::Deleted,
            _ => StatusCode::Modified,
        };

        let status = FileStatus::Tracked(TrackedStatus {
            index_status: status_code,
            worktree_status: StatusCode::Unmodified,
        });

        Self {
            status,
            file_name,
            dir_path,
            repo_path: file.path.clone(),
            line_counts: line_counts.get(&file.path).copied(),
        }
    }

    fn name_color(&self) -> Color {
        match self.status {
            FileStatus::Tracked(TrackedStatus {
                index_status: StatusCode::Added,
                ..
            }) => Color::Created,
            FileStatus::Tracked(TrackedStatus {
                index_status: StatusCode::Deleted,
                ..
            }) => Color::Deleted,
            _ => Color::Modified,
        }
    }

    fn open_in_commit_view(
        &self,
        commit_sha: &SharedString,
        repository: &WeakEntity<Repository>,
        workspace: &WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        CommitView::open(
            commit_sha.to_string(),
            repository.clone(),
            workspace.clone(),
            None,
            Some(self.repo_path.clone()),
            window,
            cx,
        );
    }

    fn render(
        &self,
        ix: usize,
        depth: usize,
        directory_label: Option<SharedString>,
        commit_sha: SharedString,
        repository: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        _cx: &App,
    ) -> AnyElement {
        let file_name = self.file_name.clone();
        let dir_path = self.dir_path.clone();

        ListItem::new(("changed-file", ix))
            .spacing(ListItemSpacing::Sparse)
            .indent_level(depth)
            .indent_step_size(px(TREE_INDENT))
            .start_slot(git_status_icon(self.status))
            .child(
                Label::new(file_name.clone())
                    .size(LabelSize::Small)
                    .color(self.name_color())
                    .truncate(),
            )
            .when_some(directory_label, |this, directory_label| {
                this.child(
                    Label::new(directory_label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate_start(),
                )
            })
            .when_some(self.line_counts, |this, (added, removed)| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_0p5()
                        .child(Label::new("(").size(LabelSize::Small).color(Color::Muted))
                        .child(
                            Label::new(format!("+{added}"))
                                .size(LabelSize::Small)
                                .color(Color::Created),
                        )
                        .child(Label::new("|").size(LabelSize::Small).color(Color::Muted))
                        .child(
                            Label::new(format!("-{removed}"))
                                .size(LabelSize::Small)
                                .color(Color::Deleted),
                        )
                        .child(Label::new(")").size(LabelSize::Small).color(Color::Muted)),
                )
            })
            .tooltip({
                let meta = if dir_path.is_empty() {
                    file_name
                } else {
                    format!("{}/{}", dir_path, file_name).into()
                };
                move |_, cx| Tooltip::with_meta(t!("View Changes"), None, meta.clone(), cx)
            })
            .on_click({
                let entry = self.clone();
                move |_, window, cx| {
                    entry.open_in_commit_view(&commit_sha, &repository, &workspace, window, cx);
                }
            })
            .into_any_element()
    }
}

enum ChangedFileTreeEntry {
    Directory(ChangedFileDirectoryEntry),
    File(ChangedFileTreeStatusEntry),
}

struct ChangedFileTreeStatusEntry {
    entry: ChangedFileEntry,
    depth: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChangedFilesViewMode {
    Flat,
    #[default]
    Tree,
}

impl ChangedFilesViewMode {
    fn toggled(self) -> Self {
        match self {
            Self::Flat => Self::Tree,
            Self::Tree => Self::Flat,
        }
    }

    fn is_tree(self) -> bool {
        matches!(self, Self::Tree)
    }
}

struct ChangedFileDirectoryEntry {
    path: RepoPath,
    name: SharedString,
    depth: usize,
    expanded: bool,
}

impl ChangedFileDirectoryEntry {
    fn render(&self, ix: usize, git_graph: WeakEntity<GitGraph>, cx: &App) -> AnyElement {
        let path = self.path.clone();
        let expanded = self.expanded;
        let folder_icon = FileIcons::get_folder_icon(expanded, path.as_std_path(), cx)
            .map(|icon| {
                Icon::from_path(icon)
                    .size(IconSize::Small)
                    .color(Color::Muted)
            })
            .unwrap_or_else(|| {
                let icon = if expanded {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                };
                Icon::new(icon).size(IconSize::Small).color(Color::Muted)
            });

        ListItem::new(("changed-file-dir", ix))
            .spacing(ListItemSpacing::Sparse)
            .indent_level(self.depth)
            .indent_step_size(px(TREE_INDENT))
            .start_slot(folder_icon)
            .child(
                Label::new(self.name.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .tooltip({
                let name = self.name.clone();
                move |_, cx| Tooltip::with_meta(t!("Toggle Folder"), None, name.clone(), cx)
            })
            .on_click(move |_, _, cx| {
                git_graph
                    .update(cx, |git_graph, cx| {
                        git_graph
                            .changed_files_expanded_dirs
                            .insert(path.clone(), !expanded);
                        cx.notify();
                    })
                    .ok();
            })
            .into_any_element()
    }
}

#[derive(Default)]
struct ChangedFileTreeNode {
    name: SharedString,
    path: Option<RepoPath>,
    children: BTreeMap<SharedString, ChangedFileTreeNode>,
    files: Vec<ChangedFileEntry>,
}

fn build_changed_file_tree_entries(
    mut files: Vec<ChangedFileEntry>,
    expanded_dirs: &HashMap<RepoPath, bool>,
) -> Vec<ChangedFileTreeEntry> {
    files.sort_by(|a, b| a.repo_path.cmp(&b.repo_path));

    let mut root = ChangedFileTreeNode::default();
    for file in files {
        let components: Vec<&str> = file.repo_path.components().collect();
        if components.is_empty() {
            root.files.push(file);
            continue;
        }

        let mut current = &mut root;
        let mut current_path = String::new();

        for (ix, component) in components.iter().enumerate() {
            if ix == components.len() - 1 {
                current.files.push(file.clone());
            } else {
                if !current_path.is_empty() {
                    current_path.push('/');
                }
                current_path.push_str(component);

                let Ok(dir_path) = RepoPath::new(&current_path) else {
                    continue;
                };
                let component = SharedString::from(component.to_string());

                current = current
                    .children
                    .entry(component.clone())
                    .or_insert_with(|| ChangedFileTreeNode {
                        name: component,
                        path: Some(dir_path),
                        ..Default::default()
                    });
            }
        }
    }

    flatten_changed_file_tree(&root, 0, expanded_dirs)
}

fn flatten_changed_file_tree(
    node: &ChangedFileTreeNode,
    depth: usize,
    expanded_dirs: &HashMap<RepoPath, bool>,
) -> Vec<ChangedFileTreeEntry> {
    let mut entries = Vec::new();

    for child in node.children.values() {
        let (terminal, name) = compact_changed_file_directory_chain(child);
        let Some(path) = terminal.path.clone().or_else(|| child.path.clone()) else {
            continue;
        };
        let expanded = *expanded_dirs.get(&path).unwrap_or(&true);
        let child_entries = flatten_changed_file_tree(terminal, depth + 1, expanded_dirs);

        entries.push(ChangedFileTreeEntry::Directory(ChangedFileDirectoryEntry {
            path,
            name,
            depth,
            expanded,
        }));

        if expanded {
            entries.extend(child_entries);
        }
    }

    entries.extend(
        node.files
            .iter()
            .cloned()
            .map(|entry| ChangedFileTreeEntry::File(ChangedFileTreeStatusEntry { entry, depth })),
    );
    entries
}

fn compact_changed_file_directory_chain(
    mut node: &ChangedFileTreeNode,
) -> (&ChangedFileTreeNode, SharedString) {
    let mut parts = vec![node.name.clone()];
    while node.files.is_empty() && node.children.len() == 1 {
        let Some(child) = node.children.values().next() else {
            continue;
        };
        if child.path.is_none() {
            break;
        }
        parts.push(child.name.clone());
        node = child;
    }
    (node, SharedString::from(parts.join("/")))
}

enum QueryState {
    Pending(SharedString),
    Confirmed((SharedString, Task<()>)),
    Empty,
}

impl QueryState {
    fn next_state(&mut self) {
        match self {
            Self::Confirmed((query, _)) => *self = Self::Pending(std::mem::take(query)),
            _ => {}
        };
    }
}

struct SearchState {
    case_sensitive: bool,
    editor: Entity<Editor>,
    state: QueryState,
    matches: IndexSet<Oid>,
    selected_index: Option<usize>,
}

struct SplitState {
    left_ratio: f32,
    visible_left_ratio: f32,
}

impl SplitState {
    fn new() -> Self {
        Self {
            left_ratio: 1.0,
            visible_left_ratio: 1.0,
        }
    }

    fn right_ratio(&self) -> f32 {
        1.0 - self.visible_left_ratio
    }

    fn on_drag_move(
        &mut self,
        drag_event: &DragMoveEvent<DraggedSplitHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let drag_position = drag_event.event.position;
        let bounds = drag_event.bounds;
        let bounds_width = bounds.right() - bounds.left();

        let min_ratio = 0.1;
        let max_ratio = 0.9;

        let new_ratio = (drag_position.x - bounds.left()) / bounds_width;
        self.visible_left_ratio = new_ratio.clamp(min_ratio, max_ratio);
    }

    fn commit_ratio(&mut self) {
        self.left_ratio = self.visible_left_ratio;
    }

    fn on_double_click(&mut self) {
        self.left_ratio = 1.0;
        self.visible_left_ratio = 1.0;
    }
}

actions!(
    git_graph,
    [
        /// Opens the Git Graph Tab.
        Open,
        /// Focuses the search field.
        FocusSearch,
        /// Focuses the next git graph tab stop.
        FocusNextTabStop,
        /// Focuses the previous git graph tab stop.
        FocusPreviousTabStop,
        /// Selects a commit half a page above the current selection.
        ScrollUp,
        /// Selects a commit half a page below the current selection.
        ScrollDown,
        /// Toggles the selected commit's changed files between flat and tree views.
        ToggleChangedFilesView,
        /// Scrolls to the checked out commit.
        GoToCurrentCommit,
        /// Goes to the newer commit on the branch of the focused commit.
        GoToNewerCommit,
        /// Goes to the older commit (the first parent) on the branch of the focused commit.
        GoToOlderCommit,
        /// Goes to the next fork point of the checked out branch that is closer to the current commit.
        GoToNewerForkPoint,
        /// Goes to the next older fork point of the checked out branch.
        GoToOlderForkPoint,
    ]
);

struct GitGraphNavigationMessage;

/// Narrows the graph to some branches or authors for a while.
#[derive(Clone, Default)]
struct GraphFilter {
    /// Shows only the history of these branches; empty shows every branch.
    branches: BTreeSet<SharedString>,
    /// Shows only these authors' commits; empty shows everyone's.
    authors: BTreeSet<SharedString>,
}

impl GraphFilter {
    fn is_active(&self) -> bool {
        !self.branches.is_empty() || !self.authors.is_empty()
    }
}

/// How a repository's graph is shown, remembered for each repository.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct GraphViewOptions {
    pub(crate) show_stashes: bool,
    pub(crate) show_tags: bool,
    pub(crate) hide_remote_branches: bool,
    pub(crate) include_reflog_commits: bool,
    pub(crate) first_parent_only: bool,
}

impl Default for GraphViewOptions {
    fn default() -> Self {
        Self {
            show_stashes: true,
            show_tags: true,
            hide_remote_branches: false,
            include_reflog_commits: false,
            first_parent_only: false,
        }
    }
}

impl GraphViewOptions {
    /// Whether the graph is laid out from every loaded commit at once rather than as commits load.
    fn needs_whole_history(&self) -> bool {
        !self.show_tags
            || self.hide_remote_branches
            || self.include_reflog_commits
            || self.first_parent_only
    }
}

#[derive(Clone, Copy, PartialEq)]
struct GraphStash {
    index: usize,
    oid: Oid,
    /// The commit the stash was made on.
    base: Oid,
}

#[derive(Clone, Copy)]
enum RowKind {
    Commit,
    UncommittedChanges,
    Stash { index: usize },
}

/// The uncommitted changes row has no commit, so it uses the all-zero SHA that no commit has.
fn uncommitted_changes_oid() -> Option<Oid> {
    Oid::from_bytes(&[0; 20]).ok()
}

/// The commits drawn on the same lane as the focused commit, mapped to their first parent.
struct FocusedBranch {
    commit: Oid,
    graph_generation: usize,
    first_parents: Rc<HashMap<Oid, Option<Oid>>>,
}

/// Opens the Git Graph Tab at a specific commit.
#[derive(Clone, PartialEq, serde::Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = git_graph)]
pub struct OpenAtCommit {
    pub sha: String,
}

fn timestamp_format(date_format: GitGraphDateFormat) -> &'static [BorrowedFormatItem<'static>] {
    static DEFAULT_FORMAT: OnceLock<Vec<BorrowedFormatItem<'static>>> = OnceLock::new();
    static ISO_FORMAT: OnceLock<Vec<BorrowedFormatItem<'static>>> = OnceLock::new();
    let (format, description) = match date_format {
        GitGraphDateFormat::Default => (
            &DEFAULT_FORMAT,
            "[day] [month repr:short] [year] [hour]:[minute]",
        ),
        GitGraphDateFormat::Iso => (&ISO_FORMAT, "[year]-[month]-[day] [hour]:[minute]:[second]"),
    };
    format.get_or_init(|| time::format_description::parse(description).unwrap_or_default())
}

fn format_timestamp(timestamp: i64, date_format: GitGraphDateFormat) -> String {
    let Ok(datetime) = OffsetDateTime::from_unix_timestamp(timestamp) else {
        return t!("Unknown").to_string();
    };

    let local_offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let local_datetime = datetime.to_offset(local_offset);

    local_datetime
        .format(timestamp_format(date_format))
        .unwrap_or_default()
}

fn accent_colors_count(accents: &AccentColors) -> usize {
    accents.0.len()
}

#[derive(Copy, Clone, Debug)]
struct BranchColor(u8);

#[derive(Debug)]
enum LaneState {
    Empty,
    Active {
        child: Oid,
        parent: Oid,
        color: Option<BranchColor>,
        starting_row: usize,
        starting_col: usize,
        destination_column: Option<usize>,
        segments: SmallVec<[CommitLineSegment; 1]>,
    },
}

impl LaneState {
    fn to_commit_lines(
        &mut self,
        ending_row: usize,
        lane_column: usize,
        parent_column: usize,
        parent_color: BranchColor,
    ) -> Option<CommitLine> {
        let state = std::mem::replace(self, LaneState::Empty);

        match state {
            LaneState::Active {
                parent,
                child,
                color,
                starting_row,
                starting_col,
                destination_column,
                mut segments,
            } => {
                let final_destination = destination_column.unwrap_or(parent_column);
                let final_color = color.unwrap_or(parent_color);

                Some(CommitLine {
                    child,
                    parent,
                    child_column: starting_col,
                    full_interval: starting_row..ending_row,
                    color_idx: final_color.0 as usize,
                    segments: {
                        match segments.last_mut() {
                            Some(CommitLineSegment::Straight { to_row })
                                if *to_row == usize::MAX =>
                            {
                                if final_destination != lane_column {
                                    *to_row = ending_row - 1;

                                    let curved_line = CommitLineSegment::Curve {
                                        to_column: final_destination,
                                        on_row: ending_row,
                                        curve_kind: CurveKind::Checkout,
                                    };

                                    if *to_row == starting_row {
                                        let last_index = segments.len() - 1;
                                        segments[last_index] = curved_line;
                                    } else {
                                        segments.push(curved_line);
                                    }
                                } else {
                                    *to_row = ending_row;
                                }
                            }
                            Some(CommitLineSegment::Curve {
                                on_row,
                                to_column,
                                curve_kind,
                            }) if *on_row == usize::MAX => {
                                if *to_column == usize::MAX {
                                    *to_column = final_destination;
                                }
                                if matches!(curve_kind, CurveKind::Merge) {
                                    *on_row = starting_row + 1;
                                    if *on_row < ending_row {
                                        if *to_column != final_destination {
                                            segments.push(CommitLineSegment::Straight {
                                                to_row: ending_row - 1,
                                            });
                                            segments.push(CommitLineSegment::Curve {
                                                to_column: final_destination,
                                                on_row: ending_row,
                                                curve_kind: CurveKind::Checkout,
                                            });
                                        } else {
                                            segments.push(CommitLineSegment::Straight {
                                                to_row: ending_row,
                                            });
                                        }
                                    } else if *to_column != final_destination {
                                        segments.push(CommitLineSegment::Curve {
                                            to_column: final_destination,
                                            on_row: ending_row,
                                            curve_kind: CurveKind::Checkout,
                                        });
                                    }
                                } else {
                                    *on_row = ending_row;
                                    if *to_column != final_destination {
                                        segments.push(CommitLineSegment::Straight {
                                            to_row: ending_row,
                                        });
                                        segments.push(CommitLineSegment::Curve {
                                            to_column: final_destination,
                                            on_row: ending_row,
                                            curve_kind: CurveKind::Checkout,
                                        });
                                    }
                                }
                            }
                            Some(CommitLineSegment::Curve {
                                on_row, to_column, ..
                            }) => {
                                if *on_row < ending_row {
                                    if *to_column != final_destination {
                                        segments.push(CommitLineSegment::Straight {
                                            to_row: ending_row - 1,
                                        });
                                        segments.push(CommitLineSegment::Curve {
                                            to_column: final_destination,
                                            on_row: ending_row,
                                            curve_kind: CurveKind::Checkout,
                                        });
                                    } else {
                                        segments.push(CommitLineSegment::Straight {
                                            to_row: ending_row,
                                        });
                                    }
                                } else if *to_column != final_destination {
                                    segments.push(CommitLineSegment::Curve {
                                        to_column: final_destination,
                                        on_row: ending_row,
                                        curve_kind: CurveKind::Checkout,
                                    });
                                }
                            }
                            _ => {}
                        }

                        segments
                    },
                })
            }
            LaneState::Empty => None,
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            LaneState::Empty => true,
            LaneState::Active { .. } => false,
        }
    }
}

pub(crate) struct CommitEntry {
    pub(crate) data: Arc<InitialGraphCommitData>,
    pub(crate) lane: usize,
    color_idx: usize,
}

type ActiveLaneIdx = usize;

enum AllCommitCount {
    NotLoaded,
    Loading(usize),
    FullyLoaded(usize),
}

#[derive(Debug)]
enum CurveKind {
    Merge,
    Checkout,
}

#[derive(Debug)]
enum CommitLineSegment {
    Straight {
        to_row: usize,
    },
    Curve {
        to_column: usize,
        on_row: usize,
        curve_kind: CurveKind,
    },
}

#[derive(Debug)]
pub(crate) struct CommitLine {
    child: Oid,
    parent: Oid,
    child_column: usize,
    pub(crate) full_interval: Range<usize>,
    color_idx: usize,
    segments: SmallVec<[CommitLineSegment; 1]>,
}

impl CommitLine {
    pub(crate) fn starts_with_merge(&self) -> bool {
        matches!(
            self.segments.first(),
            Some(CommitLineSegment::Curve {
                curve_kind: CurveKind::Merge,
                ..
            })
        )
    }

    /// Column the line runs in between `row` and the row after it.
    pub(crate) fn column_below_row(&self, row: usize) -> usize {
        let mut column = self.child_column;
        for segment in &self.segments {
            match segment {
                CommitLineSegment::Straight { to_row } => {
                    if *to_row > row {
                        break;
                    }
                }
                CommitLineSegment::Curve {
                    to_column,
                    on_row,
                    curve_kind,
                } => {
                    // Merges bend below the merge commit, checkouts above the commit they join.
                    let bent = match curve_kind {
                        CurveKind::Merge => *on_row <= row + 1,
                        CurveKind::Checkout => *on_row <= row,
                    };
                    if !bent {
                        break;
                    }
                    column = *to_column;
                }
            }
        }
        column
    }

    fn get_first_visible_segment_idx(&self, first_visible_row: usize) -> Option<(usize, usize)> {
        if first_visible_row > self.full_interval.end {
            return None;
        } else if first_visible_row <= self.full_interval.start {
            return Some((0, self.child_column));
        }

        let mut current_column = self.child_column;

        for (idx, segment) in self.segments.iter().enumerate() {
            match segment {
                CommitLineSegment::Straight { to_row } => {
                    if *to_row >= first_visible_row {
                        return Some((idx, current_column));
                    }
                }
                CommitLineSegment::Curve {
                    to_column, on_row, ..
                } => {
                    if *on_row >= first_visible_row {
                        return Some((idx, current_column));
                    }
                    current_column = *to_column;
                }
            }
        }

        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CommitLineKey {
    child: Oid,
    parent: Oid,
}

pub(crate) struct GraphData {
    lane_states: SmallVec<[LaneState; 8]>,
    lane_colors: HashMap<ActiveLaneIdx, BranchColor>,
    parent_to_lanes: HashMap<Oid, SmallVec<[usize; 1]>>,
    next_color: BranchColor,
    accent_colors_count: usize,
    pub(crate) commits: Vec<Rc<CommitEntry>>,
    max_commit_count: AllCommitCount,
    max_lanes: usize,
    pub(crate) lines: Vec<Rc<CommitLine>>,
    active_commit_lines: HashMap<CommitLineKey, usize>,
    active_commit_lines_by_parent: HashMap<Oid, SmallVec<[usize; 1]>>,
    row_by_oid: HashMap<Oid, usize>,
    child_rows: HashMap<Oid, SmallVec<[usize; 2]>>,
    /// Changes whenever commits are added or cleared, so derived data knows when to recompute.
    generation: usize,
    /// How many commits from the log have been added, not counting injected rows.
    source_commit_count: usize,
    injected_rows: InjectedRows,
    injected_oids: HashSet<Oid>,
}

/// Rows that aren't in the log, each placed right before the commit it belongs above.
#[derive(Default)]
pub(crate) struct InjectedRows {
    /// The uncommitted changes, shown above every commit.
    uncommitted: Option<Arc<InitialGraphCommitData>>,
    /// Stashes, each shown right above the commit it was made on.
    stashes_by_base: HashMap<Oid, Vec<Arc<InitialGraphCommitData>>>,
}

impl GraphData {
    pub(crate) fn new(accent_colors_count: usize) -> Self {
        GraphData {
            lane_states: SmallVec::default(),
            lane_colors: HashMap::default(),
            parent_to_lanes: HashMap::default(),
            next_color: BranchColor(0),
            accent_colors_count,
            commits: Vec::default(),
            max_commit_count: AllCommitCount::NotLoaded,
            max_lanes: 0,
            lines: Vec::default(),
            active_commit_lines: HashMap::default(),
            active_commit_lines_by_parent: HashMap::default(),
            row_by_oid: HashMap::default(),
            child_rows: HashMap::default(),
            generation: 0,
            source_commit_count: 0,
            injected_rows: InjectedRows::default(),
            injected_oids: HashSet::default(),
        }
    }

    fn clear(&mut self) {
        self.lane_states.clear();
        self.lane_colors.clear();
        self.parent_to_lanes.clear();
        self.commits.clear();
        self.lines.clear();
        self.active_commit_lines.clear();
        self.active_commit_lines_by_parent.clear();
        self.row_by_oid.clear();
        self.child_rows.clear();
        self.generation += 1;
        self.source_commit_count = 0;
        self.injected_rows = InjectedRows::default();
        self.injected_oids.clear();
        self.next_color = BranchColor(0);
        self.max_commit_count = AllCommitCount::NotLoaded;
        self.max_lanes = 0;
    }

    fn first_empty_lane_idx(&mut self) -> ActiveLaneIdx {
        self.lane_states
            .iter()
            .position(LaneState::is_empty)
            .unwrap_or_else(|| {
                self.lane_states.push(LaneState::Empty);
                self.lane_states.len() - 1
            })
    }

    fn get_lane_color(&mut self, lane_idx: ActiveLaneIdx) -> BranchColor {
        let accent_colors_count = self.accent_colors_count;
        *self.lane_colors.entry(lane_idx).or_insert_with(|| {
            let color_idx = self.next_color;
            self.next_color = BranchColor((self.next_color.0 + 1) % accent_colors_count as u8);
            color_idx
        })
    }

    pub(crate) fn add_commits(&mut self, commits: &[Arc<InitialGraphCommitData>]) {
        self.commits.reserve(commits.len());
        self.lines.reserve(commits.len() / 2);

        self.generation += 1;
        self.source_commit_count += commits.len();

        for commit in commits.iter() {
            if let Some(uncommitted) = self.injected_rows.uncommitted.take() {
                self.injected_oids.insert(uncommitted.sha);
                self.add_commit(&uncommitted);
            }
            if let Some(stashes) = self.injected_rows.stashes_by_base.remove(&commit.sha) {
                for stash in &stashes {
                    self.injected_oids.insert(stash.sha);
                    self.add_commit(stash);
                }
            }
            self.add_commit(commit);
        }

        self.max_commit_count = AllCommitCount::Loading(self.commits.len());
    }

    fn add_commit(&mut self, commit: &Arc<InitialGraphCommitData>) {
        let commit_row = self.commits.len();
        self.row_by_oid.insert(commit.sha, commit_row);
        for parent in &commit.parents {
            self.child_rows.entry(*parent).or_default().push(commit_row);
        }

        let commit_lane = self
            .parent_to_lanes
            .get(&commit.sha)
            .and_then(|lanes| lanes.iter().min().copied());

        let commit_lane = commit_lane.unwrap_or_else(|| self.first_empty_lane_idx());

        let commit_color = self.get_lane_color(commit_lane);

        if let Some(lanes) = self.parent_to_lanes.remove(&commit.sha) {
            for lane_column in lanes {
                let state = &mut self.lane_states[lane_column];

                if let LaneState::Active {
                    starting_row,
                    segments,
                    ..
                } = state
                {
                    if let Some(CommitLineSegment::Curve {
                        to_column,
                        curve_kind: CurveKind::Merge,
                        ..
                    }) = segments.first_mut()
                    {
                        let curve_row = *starting_row + 1;
                        let would_overlap = if lane_column != commit_lane && curve_row < commit_row
                        {
                            self.commits[curve_row..commit_row]
                                .iter()
                                .any(|c| c.lane == commit_lane)
                        } else {
                            false
                        };

                        if would_overlap {
                            *to_column = lane_column;
                        }
                    }
                }

                if let Some(commit_line) =
                    state.to_commit_lines(commit_row, lane_column, commit_lane, commit_color)
                {
                    self.lines.push(Rc::new(commit_line));
                }
            }
        }

        commit
            .parents
            .iter()
            .enumerate()
            .for_each(|(parent_idx, parent)| {
                if parent_idx == 0 {
                    self.lane_states[commit_lane] = LaneState::Active {
                        parent: *parent,
                        child: commit.sha,
                        color: Some(commit_color),
                        starting_col: commit_lane,
                        starting_row: commit_row,
                        destination_column: None,
                        segments: smallvec![CommitLineSegment::Straight { to_row: usize::MAX }],
                    };

                    self.parent_to_lanes
                        .entry(*parent)
                        .or_default()
                        .push(commit_lane);
                } else {
                    let new_lane = self.first_empty_lane_idx();

                    self.lane_states[new_lane] = LaneState::Active {
                        parent: *parent,
                        child: commit.sha,
                        color: None,
                        starting_col: commit_lane,
                        starting_row: commit_row,
                        destination_column: None,
                        segments: smallvec![CommitLineSegment::Curve {
                            to_column: usize::MAX,
                            on_row: usize::MAX,
                            curve_kind: CurveKind::Merge,
                        },],
                    };

                    self.parent_to_lanes
                        .entry(*parent)
                        .or_default()
                        .push(new_lane);
                }
            });

        self.max_lanes = self.max_lanes.max(self.lane_states.len());

        self.commits.push(Rc::new(CommitEntry {
            data: commit.clone(),
            lane: commit_lane,
            color_idx: commit_color.0 as usize,
        }));
    }

    fn row_for(&self, oid: Oid) -> Option<usize> {
        self.row_by_oid.get(&oid).copied()
    }

    fn first_parent_row(&self, row: usize) -> Option<usize> {
        let parent = self.commits.get(row)?.data.parents.first()?;
        self.row_for(*parent)
    }

    /// The child that continues the lane of the commit at `row`, i.e. the child drawn on the
    /// same branch of the graph.
    fn lane_child_row(&self, row: usize) -> Option<usize> {
        let commit = self.commits.get(row)?;
        self.child_rows
            .get(&commit.data.sha)?
            .iter()
            .copied()
            .find(|&child_row| {
                self.commits.get(child_row).is_some_and(|child| {
                    child.lane == commit.lane
                        && child.data.parents.first() == Some(&commit.data.sha)
                })
            })
    }

    /// The first parent of the commit at `row`, when it continues the same lane.
    fn lane_parent_row(&self, row: usize) -> Option<usize> {
        let commit = self.commits.get(row)?;
        let parent_row = self.first_parent_row(row)?;
        (self.commits.get(parent_row)?.lane == commit.lane).then_some(parent_row)
    }

    /// The commit that Go to Newer Commit moves to: the child on the same branch, or else the
    /// child closest to the commit.
    fn newer_row_on_branch(&self, row: usize) -> Option<usize> {
        self.lane_child_row(row).or_else(|| {
            let commit = self.commits.get(row)?;
            self.child_rows.get(&commit.data.sha)?.iter().copied().max()
        })
    }

    /// Maps every commit drawn on the same lane as the commit at `row` to its first parent, so the
    /// lane's circles and its lines (including the curve into the commit it forked from) can be
    /// emphasized.
    fn lane_first_parents(&self, row: usize) -> HashMap<Oid, Option<Oid>> {
        let mut first_parents = HashMap::default();
        let insert = |row: usize, first_parents: &mut HashMap<Oid, Option<Oid>>| {
            self.commits
                .get(row)
                .map(|commit| {
                    first_parents
                        .insert(commit.data.sha, commit.data.parents.first().copied())
                        .is_none()
                })
                .unwrap_or(false)
        };

        insert(row, &mut first_parents);
        let mut current = row;
        while let Some(child_row) = self.lane_child_row(current) {
            if !insert(child_row, &mut first_parents) {
                break;
            }
            current = child_row;
        }
        let mut current = row;
        while let Some(parent_row) = self.lane_parent_row(current) {
            if !insert(parent_row, &mut first_parents) {
                break;
            }
            current = parent_row;
        }
        first_parents
    }

    /// The fork points in the first-parent history of `head`, ordered from the closest to `head`
    /// to the oldest, each with its distance from `head` in that history. A fork point is a commit
    /// in that history with a child (from any branch, merged or not) other than the next commit
    /// of the history.
    fn fork_points(&self, head: Oid) -> Vec<(Oid, usize)> {
        let mut chain_index: HashMap<Oid, usize> = HashMap::default();
        let mut chain: Vec<Oid> = Vec::new();
        let mut current = self.row_for(head);
        while let Some(row) = current {
            let Some(commit) = self.commits.get(row) else {
                break;
            };
            if chain_index.insert(commit.data.sha, chain.len()).is_some() {
                break;
            }
            chain.push(commit.data.sha);
            current = self.first_parent_row(row);
        }

        let mut is_fork_point = vec![false; chain.len()];
        // A stash or the uncommitted changes don't branch off the history.
        for commit in self
            .commits
            .iter()
            .filter(|commit| !self.injected_oids.contains(&commit.data.sha))
        {
            let child_index = chain_index.get(&commit.data.sha).copied();
            for (parent_position, parent) in commit.data.parents.iter().enumerate() {
                let Some(&parent_index) = chain_index.get(parent) else {
                    continue;
                };
                let is_next_in_chain = parent_position == 0
                    && child_index.map(|index| index + 1) == Some(parent_index);
                if !is_next_in_chain {
                    if let Some(flag) = is_fork_point.get_mut(parent_index) {
                        *flag = true;
                    }
                }
            }
        }

        chain
            .into_iter()
            .enumerate()
            .skip(1)
            .filter(|(index, _)| is_fork_point.get(*index).copied().unwrap_or(false))
            .map(|(index, oid)| (oid, index))
            .collect()
    }
}

pub fn init(cx: &mut App) {
    workspace::register_serializable_item::<GitGraph>(cx);

    cx.observe_new(|workspace: &mut workspace::Workspace, _, _| {
        workspace.register_action_renderer(|div, workspace, window, cx| {
            div.when_some(
                resolve_file_history_target(workspace, window, cx),
                |div, (repo_id, log_source)| {
                    let git_store = workspace.project().read(cx).git_store().clone();
                    let workspace = workspace.weak_handle();

                    div.on_action(move |_: &git::FileHistory, window, cx| {
                        let git_store = git_store.clone();
                        workspace
                            .update(cx, |workspace, cx| {
                                open_or_reuse_graph(
                                    workspace,
                                    repo_id,
                                    git_store,
                                    log_source.clone(),
                                    None,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    })
                },
            )
            .when(
                workspace.project().read(cx).active_repository(cx).is_some(),
                |div| {
                    let workspace = workspace.weak_handle();

                    div.on_action({
                        let workspace = workspace.clone();
                        move |_: &Open, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    let Some(repo) =
                                        workspace.project().read(cx).active_repository(cx)
                                    else {
                                        return;
                                    };
                                    let selected_repo_id = repo.read(cx).id;

                                    let git_store =
                                        workspace.project().read(cx).git_store().clone();
                                    open_or_reuse_graph(
                                        workspace,
                                        selected_repo_id,
                                        git_store,
                                        LogSource::All,
                                        None,
                                        window,
                                        cx,
                                    );
                                })
                                .ok();
                        }
                    })
                    .on_action(move |action: &OpenAtCommit, window, cx| {
                        let sha = action.sha.clone();
                        workspace
                            .update(cx, |workspace, cx| {
                                let Some(repo) = workspace.project().read(cx).active_repository(cx)
                                else {
                                    return;
                                };
                                let selected_repo_id = repo.read(cx).id;

                                let git_store = workspace.project().read(cx).git_store().clone();
                                open_or_reuse_graph(
                                    workspace,
                                    selected_repo_id,
                                    git_store,
                                    LogSource::All,
                                    Some(sha),
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    })
                },
            )
        });
    })
    .detach();
}

/// Resolves a `git::FileHistory` target from a known project path (used by
/// callers like `project_panel` that own a focused selection but cannot be
/// referenced from this module due to dependency direction).
pub fn resolve_file_history_target_from_project_path(
    workspace: &Workspace,
    project_path: &ProjectPath,
    cx: &App,
) -> Option<(RepositoryId, LogSource)> {
    let git_store = workspace.project().read(cx).git_store();
    let (repo, repo_path) = git_store
        .read(cx)
        .repository_and_path_for_project_path(project_path, cx)?;
    let log_source = if repo_path.is_empty() {
        LogSource::All
    } else {
        LogSource::Path(repo_path)
    };
    Some((repo.read(cx).id, log_source))
}

fn resolve_file_history_target(
    workspace: &Workspace,
    window: &Window,
    cx: &App,
) -> Option<(RepositoryId, LogSource)> {
    if let Some(panel) = workspace.panel::<crate::git_panel::GitPanel>(cx)
        && panel.read(cx).focus_handle(cx).contains_focused(window, cx)
        && let Some((repository, repo_path)) = panel.read(cx).selected_file_history_target()
    {
        return Some((repository.read(cx).id, LogSource::Path(repo_path)));
    }

    let editor = workspace.active_item_as::<Editor>(cx)?;

    let file = editor
        .read(cx)
        .file_at(editor.read(cx).selections.newest_anchor().head(), cx)?;
    let project_path = ProjectPath {
        worktree_id: file.worktree_id(cx),
        path: file.path().clone(),
    };

    let git_store = workspace.project().read(cx).git_store();
    let (repo, repo_path) = git_store
        .read(cx)
        .repository_and_path_for_project_path(&project_path, cx)?;
    Some((repo.read(cx).id, LogSource::Path(repo_path)))
}

/// Status bar button that opens the active repository's Git Graph.
pub struct GitGraphStatusButton {
    project: Entity<project::Project>,
    _subscription: Subscription,
}

impl GitGraphStatusButton {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let git_store = project.read(cx).git_store().clone();
        Self {
            _subscription: cx.subscribe(&git_store, |_, _, _: &GitStoreEvent, cx| cx.notify()),
            project,
        }
    }
}

impl Render for GitGraphStatusButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !workspace::StatusBarSettings::get_global(cx).git_graph_button
            || self.project.read(cx).active_repository(cx).is_none()
        {
            return div().into_any_element();
        }
        IconButton::new("status-bar-git-graph", IconName::GitGraph)
            .icon_size(IconSize::Small)
            .tooltip(|_window, cx| Tooltip::for_action(t!("Open Git Graph"), &Open, cx))
            .on_click(|_, window, cx| window.dispatch_action(Open.boxed_clone(), cx))
            .into_any_element()
    }
}

impl workspace::StatusItemView for GitGraphStatusButton {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn workspace::item::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.status_bar.get_or_insert_default().git_graph_button = Some(false);
        }))
    }
}

/// Opens the whole history of one repository, whichever repository is active.
pub fn open_for_repository(
    workspace: &mut Workspace,
    repo_id: RepositoryId,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let git_store = workspace.project().read(cx).git_store().clone();
    open_or_reuse_graph(
        workspace,
        repo_id,
        git_store,
        LogSource::All,
        None,
        window,
        cx,
    );
}

pub fn open_or_reuse_graph(
    workspace: &mut Workspace,
    repo_id: RepositoryId,
    git_store: Entity<GitStore>,
    log_source: LogSource,
    sha: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace.items_of_type::<GitGraph>(cx).find(|graph| {
        let graph = graph.read(cx);
        graph.repo_id == repo_id && graph.log_source == log_source
    });

    let git_graph = if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        existing
    } else {
        let workspace_handle = workspace.weak_handle();
        let git_graph = cx.new(|cx| {
            GitGraph::new(
                repo_id,
                git_store,
                workspace_handle,
                Some(log_source),
                window,
                cx,
            )
        });
        workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        git_graph
    };

    if let Some(sha) = sha {
        cx.defer(move |cx| {
            git_graph.update(cx, |graph, cx| {
                graph.select_commit_by_sha(sha.as_str(), cx);
            });
        });
    }
}

fn lane_center_x(bounds: Bounds<Pixels>, lane: f32) -> Pixels {
    bounds.origin.x + LEFT_PADDING + lane * LANE_WIDTH + LANE_WIDTH / 2.0
}

fn to_row_center(
    to_row: usize,
    row_height: Pixels,
    scroll_offset: Pixels,
    bounds: Bounds<Pixels>,
) -> Pixels {
    bounds.origin.y + to_row as f32 * row_height + row_height / 2.0 - scroll_offset
}

fn draw_commit_circle(
    center_x: Pixels,
    center_y: Pixels,
    radius: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    let mut builder = PathBuilder::fill();

    // Start at the rightmost point of the circle
    builder.move_to(point(center_x + radius, center_y));

    // Draw the circle using two arc_to calls (top half, then bottom half)
    builder.arc_to(
        point(radius, radius),
        px(0.),
        false,
        true,
        point(center_x - radius, center_y),
    );
    builder.arc_to(
        point(radius, radius),
        px(0.),
        false,
        true,
        point(center_x + radius, center_y),
    );
    builder.close();

    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// A hollow circle: the uncommitted changes, which aren't a commit yet, and the ring around the
/// checked out commit.
fn draw_commit_ring(
    center_x: Pixels,
    center_y: Pixels,
    radius: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    let mut builder = PathBuilder::stroke(COMMIT_CIRCLE_STROKE_WIDTH);
    builder.move_to(point(center_x + radius, center_y));
    builder.arc_to(
        point(radius, radius),
        px(0.),
        false,
        true,
        point(center_x - radius, center_y),
    );
    builder.arc_to(
        point(radius, radius),
        px(0.),
        false,
        true,
        point(center_x + radius, center_y),
    );
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// Marks a stash with a square, to tell it apart from the commits around it.
fn draw_stash_marker(
    center_x: Pixels,
    center_y: Pixels,
    radius: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    window.paint_quad(gpui::fill(
        Bounds::new(
            point(center_x - radius, center_y - radius),
            gpui::size(radius * 2., radius * 2.),
        ),
        color,
    ));
}

/// Lines sharing a `key` are painted on one layer, in ascending key order, in that key's color.
pub(crate) fn paint_commit_lines<'a>(
    bounds: Bounds<Pixels>,
    lines: impl IntoIterator<Item = (&'a CommitLine, usize, Hsla, Pixels)>,
    first_visible_row: usize,
    row_height: Pixels,
    vertical_scroll_offset: Pixels,
    lane_width: Pixels,
    window: &mut Window,
) {
    let lane_center_x = |bounds: Bounds<Pixels>, lane: f32| {
        bounds.origin.x + LEFT_PADDING + lane * lane_width + lane_width / 2.0
    };
    let mut layers: BTreeMap<usize, (Hsla, Vec<PathBuilder>)> = BTreeMap::new();

    for (line, key, color, line_width) in lines {
        let Some((start_segment_idx, start_column)) =
            line.get_first_visible_segment_idx(first_visible_row)
        else {
            continue;
        };

        let line_x = lane_center_x(bounds, start_column as f32);

        let start_row = line.full_interval.start as i32 - first_visible_row as i32;

        let from_y = bounds.origin.y + start_row as f32 * row_height + row_height / 2.0
            - vertical_scroll_offset
            + COMMIT_CIRCLE_RADIUS;

        let mut current_row = from_y;
        let mut current_column = line_x;

        let mut builder = PathBuilder::stroke(line_width);
        builder.move_to(point(line_x, from_y));

        let segments = &line.segments[start_segment_idx..];
        let desired_curve_height = row_height / 3.0;
        let desired_curve_width = lane_width / 3.0;

        for (segment_idx, segment) in segments.iter().enumerate() {
            let is_last = segment_idx + 1 == segments.len();

            match segment {
                CommitLineSegment::Straight { to_row } => {
                    let mut dest_row = to_row_center(
                        to_row - first_visible_row,
                        row_height,
                        vertical_scroll_offset,
                        bounds,
                    );
                    if is_last {
                        dest_row -= COMMIT_CIRCLE_RADIUS;
                    }

                    let dest_point = point(current_column, dest_row);

                    current_row = dest_point.y;
                    builder.line_to(dest_point);
                    builder.move_to(dest_point);
                }
                CommitLineSegment::Curve {
                    to_column,
                    on_row,
                    curve_kind,
                } => {
                    let mut to_column = lane_center_x(bounds, *to_column as f32);

                    let mut to_row = to_row_center(
                        *on_row - first_visible_row,
                        row_height,
                        vertical_scroll_offset,
                        bounds,
                    );

                    // This means that this branch was a checkout
                    let going_right = to_column > current_column;
                    let column_shift = if going_right {
                        COMMIT_CIRCLE_RADIUS + COMMIT_CIRCLE_STROKE_WIDTH
                    } else {
                        -COMMIT_CIRCLE_RADIUS - COMMIT_CIRCLE_STROKE_WIDTH
                    };

                    match curve_kind {
                        CurveKind::Checkout => {
                            if is_last {
                                to_column -= column_shift;
                            }

                            let available_curve_width = (to_column - current_column).abs();
                            let available_curve_height = (to_row - current_row).abs();
                            let curve_width = desired_curve_width.min(available_curve_width);
                            let curve_height = desired_curve_height.min(available_curve_height);
                            let signed_curve_width = if going_right {
                                curve_width
                            } else {
                                -curve_width
                            };
                            let curve_start = point(current_column, to_row - curve_height);
                            let curve_end = point(current_column + signed_curve_width, to_row);
                            let curve_control = point(current_column, to_row);

                            builder.move_to(point(current_column, current_row));
                            builder.line_to(curve_start);
                            builder.move_to(curve_start);
                            builder.curve_to(curve_end, curve_control);
                            builder.move_to(curve_end);
                            builder.line_to(point(to_column, to_row));
                        }
                        CurveKind::Merge => {
                            if is_last {
                                to_row -= COMMIT_CIRCLE_RADIUS;
                            }

                            let merge_start = point(
                                current_column + column_shift,
                                current_row - COMMIT_CIRCLE_RADIUS,
                            );
                            let available_curve_width = (to_column - merge_start.x).abs();
                            let available_curve_height = (to_row - merge_start.y).abs();
                            let curve_width = desired_curve_width.min(available_curve_width);
                            let curve_height = desired_curve_height.min(available_curve_height);
                            let signed_curve_width = if going_right {
                                curve_width
                            } else {
                                -curve_width
                            };
                            let curve_start = point(to_column - signed_curve_width, merge_start.y);
                            let curve_end = point(to_column, merge_start.y + curve_height);
                            let curve_control = point(to_column, merge_start.y);

                            builder.move_to(merge_start);
                            builder.line_to(curve_start);
                            builder.move_to(curve_start);
                            builder.curve_to(curve_end, curve_control);
                            builder.move_to(curve_end);
                            builder.line_to(point(to_column, to_row));
                        }
                    }
                    current_row = to_row;
                    current_column = to_column;
                    builder.move_to(point(current_column, current_row));
                }
            }
        }

        builder.close();
        layers
            .entry(key)
            .or_insert_with(|| (color, Vec::new()))
            .1
            .push(builder);
    }

    for (line_color, builders) in layers.into_values() {
        for builder in builders {
            if let Ok(path) = builder.build() {
                // we paint each color on it's own layer to stop overlapping lines
                // of different colors changing the color of a line
                window.paint_layer(bounds, |window| {
                    window.paint_path(path, line_color);
                });
            }
        }
    }
}

/// Lines added and removed in each text file of a commit.
fn compute_file_line_counts(diff: &CommitDiff) -> HashMap<RepoPath, (usize, usize)> {
    diff.files
        .iter()
        .filter(|file| !file.is_binary)
        .map(|file| {
            let old_text = file.old_text.as_deref().unwrap_or("");
            let new_text = file.new_text.as_deref().unwrap_or("");
            let counts = line_diff(old_text, new_text).iter().fold(
                (0, 0),
                |(added, removed), (old_range, new_range)| {
                    (
                        added + (new_range.end - new_range.start) as usize,
                        removed + (old_range.end - old_range.start) as usize,
                    )
                },
            );
            (file.path.clone(), counts)
        })
        .collect()
}

struct GitGraphContextMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    target_entry_index: Option<usize>,
    _subscription: Subscription,
}

struct DetailPanelCommitMessage {
    sha: Oid,
    message: Entity<Markdown>,
    scroll_handle: ScrollHandle,
}

pub struct GitGraph {
    focus_handle: FocusHandle,
    search_state: SearchState,
    graph_data: GraphData,
    git_store: Entity<GitStore>,
    workspace: WeakEntity<Workspace>,
    context_menu: Option<GitGraphContextMenu>,
    table_interaction_state: Entity<TableInteractionState>,
    column_widths: Entity<RedistributableColumnsState>,
    /// Per-column visibility mask owned by the view (not the resize state) so columns can be
    /// hidden regardless of whether the table is resizable. `true` means the column is hidden.
    column_visibility: TableRow<bool>,
    selected_entry_idx: Option<usize>,
    hovered_entry_idx: Option<usize>,
    graph_canvas_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    log_source: LogSource,
    log_order: LogOrder,
    selected_commit_diff: Option<CommitDiff>,
    selected_commit_diff_stats: Option<(usize, usize)>,
    selected_commit_line_counts: Rc<HashMap<RepoPath, (usize, usize)>>,
    _commit_diff_task: Option<Task<()>>,
    selected_commit_message: Option<DetailPanelCommitMessage>,
    _selected_commit_message_task: Option<Task<()>>,
    commit_details_split_state: Entity<SplitState>,
    repo_id: RepositoryId,
    changed_files_scroll_handle: UniformListScrollHandle,
    changed_files_view_mode: ChangedFilesViewMode,
    changed_files_expanded_dirs: HashMap<RepoPath, bool>,
    pending_select_sha: Option<Oid>,
    nav_history: Option<ItemNavHistory>,
    /// The commit that Go to Newer / Older Commit steps from, and whose branch is emphasized.
    focused_commit: Option<Oid>,
    focused_branch: Option<FocusedBranch>,
    /// Maps a commit reached by Go to Older Commit to the commit it was reached from, so that
    /// Go to Newer Commit retraces the same path through merges.
    branch_trail: HashMap<Oid, Oid>,
    /// The current commit and the fork point that Go to Fork Point last moved to.
    last_fork_point: Option<(Oid, Oid)>,
    flashed_commit: Option<(Oid, Instant)>,
    copied_commit: Option<Oid>,
    _copied_commit_task: Option<Task<()>>,
    filter: GraphFilter,
    view_options: GraphViewOptions,
    /// The commits only reflogs mention, loaded while they are shown.
    reflog_commits: Option<Vec<Arc<InitialGraphCommitData>>>,
    _reflog_task: Option<Task<()>>,
    /// Every commit's author, loaded the first time the author filter is needed.
    commit_authors: Option<Rc<HashMap<Oid, SharedString>>>,
    author_names: Vec<SharedString>,
    authors_error: Option<SharedString>,
    _authors_task: Option<Task<()>>,
    stashes: Vec<GraphStash>,
    _stashes_task: Option<Task<()>>,
    has_uncommitted_changes: bool,
}

impl GitGraph {
    fn invalidate_state(&mut self, cx: &mut Context<Self>) {
        self.graph_data.clear();
        self.search_state.matches.clear();
        self.search_state.selected_index = None;
        self.search_state.state.next_state();
        self.context_menu = None;
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    /// Computes the height of a single commit row in the git graph.
    ///
    /// The returned value is snapped to the nearest physical pixel. This is
    /// required so that the canvas's float math and the `uniform_list` layout
    /// (which snaps to device pixels) agree on row positions; otherwise rows
    /// drift apart as the user scrolls when `ui_font_size` is fractional.
    fn row_height(window: &Window, _cx: &App) -> Pixels {
        let rem_size = window.rem_size();
        let line_height = window.text_style().line_height_in_pixels(rem_size);
        let raw = line_height + ROW_VERTICAL_PADDING;
        let scale = window.scale_factor();

        (raw * scale).round() / scale
    }

    fn visible_row_count(&self, window: &Window, cx: &App) -> usize {
        let row_height = Self::row_height(window, cx);
        let viewport_height = self
            .table_interaction_state
            .read(cx)
            .scroll_handle
            .0
            .borrow()
            .last_item_size
            .map_or(window.viewport_size().height, |size| size.item.height);

        ((viewport_height / row_height).ceil() as usize).min(self.graph_data.commits.len())
    }

    fn graph_canvas_content_width(&self) -> Pixels {
        (LANE_WIDTH * self.graph_data.max_lanes.max(6) as f32) + LEFT_PADDING * 2.0
    }

    fn preview_column_fractions(&self, window: &Window, cx: &App) -> [f32; 5] {
        let raw = self
            .column_widths
            .read(cx)
            .preview_fractions(window.rem_size());
        let fractions = redistribute_hidden_fractions(&raw, Some(&self.column_visibility));

        // Hidden columns occupy no space in the layout, so report them as zero here even though
        // the shared redistribution helper preserves their stored width for when they return.
        let value = |idx: usize| {
            if self.column_visibility.get(idx).copied().unwrap_or(false) {
                0.0
            } else {
                fractions[idx]
            }
        };

        let is_path_history = matches!(self.log_source, LogSource::Path(_));
        let graph_fraction = if is_path_history { 0.0 } else { value(0) };
        let offset = if is_path_history { 0 } else { 1 };

        [
            graph_fraction,
            value(offset),
            value(offset + 1),
            value(offset + 2),
            value(offset + 3),
        ]
    }

    fn table_column_width_config(&self, window: &Window, cx: &App) -> ColumnWidthConfig {
        let [_, description, date, author, commit] = self.preview_column_fractions(window, cx);
        let table_total = description + date + author + commit;

        let widths = if table_total > 0.0 {
            vec![
                DefiniteLength::Fraction(description / table_total),
                DefiniteLength::Fraction(date / table_total),
                DefiniteLength::Fraction(author / table_total),
                DefiniteLength::Fraction(commit / table_total),
            ]
        } else {
            vec![
                DefiniteLength::Fraction(0.25),
                DefiniteLength::Fraction(0.25),
                DefiniteLength::Fraction(0.25),
                DefiniteLength::Fraction(0.25),
            ]
        };

        ColumnWidthConfig::explicit(widths)
    }

    fn graph_viewport_width(&self, window: &Window, cx: &App) -> Pixels {
        let container = self.column_widths.read(cx).cached_container_width();
        let graph_fraction = self.preview_column_fractions(window, cx)[0];
        if container > px(0.) && graph_fraction > 0.0 {
            container * graph_fraction
        } else {
            self.graph_canvas_content_width()
        }
    }

    pub fn new(
        repo_id: RepositoryId,
        git_store: Entity<GitStore>,
        workspace: WeakEntity<Workspace>,
        log_source: Option<LogSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus(&focus_handle, window, |_, _, cx| cx.notify())
            .detach();

        let accent_colors = cx.theme().accents();
        let graph = GraphData::new(accent_colors_count(accent_colors));
        let log_source = log_source.unwrap_or_default();
        let log_order = LogOrder::default();

        cx.subscribe(&git_store, |this, _, event, cx| match event {
            GitStoreEvent::RepositoryUpdated(updated_repo_id, repo_event, _) => {
                if this.repo_id == *updated_repo_id {
                    if let Some(repository) = this.get_repository(cx) {
                        this.on_repository_event(repository, repo_event, cx);
                    }
                }
            }
            _ => {}
        })
        .detach();

        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(&t!("Search commits…"), window, cx);
            editor
        });

        let table_interaction_state = cx.new(|cx| {
            let mut state = TableInteractionState::new(cx);
            state.focus_handle = state.focus_handle.tab_index(1).tab_stop(true);
            state
        });

        let column_widths = if matches!(log_source, LogSource::Path(_)) {
            cx.new(|_cx| {
                RedistributableColumnsState::new(
                    4,
                    vec![
                        DefiniteLength::Fraction(0.72),
                        DefiniteLength::Fraction(0.12),
                        DefiniteLength::Fraction(0.1),
                        DefiniteLength::Fraction(0.06),
                    ],
                    vec![
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                    ],
                )
            })
        } else {
            cx.new(|_cx| {
                RedistributableColumnsState::new(
                    5,
                    vec![
                        DefiniteLength::Fraction(0.14),
                        DefiniteLength::Fraction(0.6192),
                        DefiniteLength::Fraction(0.1032),
                        DefiniteLength::Fraction(0.086),
                        DefiniteLength::Fraction(0.0516),
                    ],
                    vec![
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                    ],
                )
            })
        };
        let column_visibility = TableRow::from_element(
            false,
            if matches!(log_source, LogSource::Path(_)) {
                TABLE_COLUMN_COUNT
            } else {
                TABLE_COLUMN_COUNT + 1
            },
        );
        let mut row_height = Self::row_height(window, cx);
        let mut date_format = ProjectSettings::get_global(cx).git.graph_date_format;

        cx.observe_global_in::<settings::SettingsStore>(window, move |this, window, cx| {
            let new_date_format = ProjectSettings::get_global(cx).git.graph_date_format;
            if new_date_format != date_format {
                date_format = new_date_format;
                cx.notify();
            }
            let new_row_height = Self::row_height(window, cx);
            if new_row_height != row_height {
                // The `uniform_list` powering the table caches the item size
                // from its last layout; invalidate it so it re-measures with
                // the new row height on the next frame.
                this.table_interaction_state.update(cx, |state, _cx| {
                    state.scroll_handle.0.borrow_mut().last_item_size = None;
                });
                row_height = new_row_height;
                cx.notify();
            }
        })
        .detach();

        let mut this = GitGraph {
            focus_handle,
            git_store,
            search_state: SearchState {
                case_sensitive: false,
                editor: search_editor,
                matches: IndexSet::default(),
                selected_index: None,
                state: QueryState::Empty,
            },
            workspace,
            graph_data: graph,
            _commit_diff_task: None,
            context_menu: None,
            table_interaction_state,
            column_widths,
            column_visibility,
            selected_entry_idx: None,
            hovered_entry_idx: None,
            graph_canvas_bounds: Rc::new(Cell::new(None)),
            selected_commit_diff: None,
            selected_commit_diff_stats: None,
            selected_commit_line_counts: Rc::default(),
            selected_commit_message: None,
            _selected_commit_message_task: None,
            log_source,
            log_order,
            commit_details_split_state: cx.new(|_cx| SplitState::new()),
            repo_id,
            changed_files_scroll_handle: UniformListScrollHandle::new(),
            changed_files_view_mode: ChangedFilesViewMode::default(),
            changed_files_expanded_dirs: HashMap::default(),
            pending_select_sha: None,
            nav_history: None,
            focused_commit: None,
            focused_branch: None,
            branch_trail: HashMap::default(),
            last_fork_point: None,
            flashed_commit: None,
            copied_commit: None,
            _copied_commit_task: None,
            filter: GraphFilter::default(),
            view_options: GraphViewOptions::default(),
            reflog_commits: None,
            _reflog_task: None,
            commit_authors: None,
            author_names: Vec::new(),
            authors_error: None,
            _authors_task: None,
            stashes: Vec::new(),
            _stashes_task: None,
            has_uncommitted_changes: false,
        };

        this.load_view_options(cx);
        this.fetch_initial_graph_data(cx);
        this.resolve_stashes(cx);
        this
    }

    fn on_repository_event(
        &mut self,
        repository: Entity<Repository>,
        event: &RepositoryEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            RepositoryEvent::GraphEvent((source, order), event)
                if source == &self.log_source && order == &self.log_order =>
            {
                match event {
                    GitGraphEvent::FullyLoaded => {
                        if self.needs_whole_history() {
                            self.rebuild_graph(cx);
                        }
                        if let Some(pending_row) = self
                            .pending_select_sha
                            .take()
                            .and_then(|oid| self.graph_data.row_for(oid))
                        {
                            self.select_entry(pending_row, ScrollStrategy::Nearest, cx);
                        }
                        let count = match self.graph_data.max_commit_count {
                            AllCommitCount::FullyLoaded(count) | AllCommitCount::Loading(count) => {
                                count
                            }
                            AllCommitCount::NotLoaded => 0,
                        };
                        self.graph_data.max_commit_count = AllCommitCount::FullyLoaded(count);
                        cx.notify();
                    }
                    GitGraphEvent::LoadingError => {
                        cx.notify();
                    }
                    GitGraphEvent::CountUpdated(commit_count) => {
                        // Filters look at whole histories, so they need every commit loaded so far.
                        let is_loading = if self.needs_whole_history() {
                            self.rebuild_graph(cx).1
                        } else {
                            let old_count = self.graph_data.source_commit_count;
                            repository.update(cx, |repository, cx| {
                                let GraphDataResponse {
                                    commits,
                                    is_loading,
                                    error: _,
                                } = repository.graph_data(
                                    source.clone(),
                                    *order,
                                    old_count..*commit_count,
                                    cx,
                                );
                                self.graph_data.add_commits(commits);
                                is_loading
                            })
                        };

                        let pending_row = self
                            .pending_select_sha
                            .and_then(|oid| self.graph_data.row_for(oid));
                        if let Some(pending_row) = pending_row {
                            self.pending_select_sha = None;
                            self.select_entry(pending_row, ScrollStrategy::Nearest, cx);
                        } else if !is_loading {
                            self.pending_select_sha = None;
                        }

                        cx.notify();
                    }
                }
            }
            RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged => {
                // Only invalidate if we scanned atleast once,
                // meaning we are not inside the initial repo loading state
                // NOTE: this fixes an loading performance regression
                if repository.read(cx).scan_id > 1 {
                    self.pending_select_sha = None;
                    self.invalidate_state(cx);
                    // Moving HEAD or a branch leaves commits behind in the reflogs.
                    if self.view_options.include_reflog_commits {
                        self.load_reflog_commits(cx);
                    }
                }
            }
            RepositoryEvent::StashEntriesChanged if self.log_source == LogSource::All => {
                // Stash entries initial's scan id is 2, so we don't want to invalidate the graph before that
                if repository.read(cx).scan_id > 2 {
                    self.pending_select_sha = None;
                    self.invalidate_state(cx);
                }
                self.resolve_stashes(cx);
            }
            RepositoryEvent::StatusesChanged if self.log_source == LogSource::All => {
                let has_uncommitted_changes = repository.read(cx).status_summary().count > 0;
                if has_uncommitted_changes != self.has_uncommitted_changes {
                    self.rebuild_graph(cx);
                }
                // The uncommitted changes row shows how many files changed.
                cx.notify();
            }
            RepositoryEvent::GraphEvent(_, _) => {}
            _ => {}
        }
    }

    fn fetch_initial_graph_data(&mut self, cx: &mut App) {
        self.rebuild_graph(cx);
    }

    /// Lays the graph out again from every commit loaded so far, applying the filters and placing
    /// the stash and uncommitted changes rows. Returns the row count and whether commits are still
    /// loading.
    fn rebuild_graph(&mut self, cx: &mut App) -> (usize, bool) {
        let selected_sha = self
            .selected_entry_idx
            .and_then(|row| self.graph_data.commits.get(row))
            .map(|commit| commit.data.sha);
        self.graph_data.clear();
        self.hovered_entry_idx = None;
        let Some(repository) = self.get_repository(cx) else {
            return (0, false);
        };
        let log_source = self.log_source.clone();
        let log_order = self.log_order;
        let (commits, is_loading) = repository.update(cx, |repository, cx| {
            let response = repository.graph_data(log_source, log_order, 0..usize::MAX, cx);
            (response.commits.to_vec(), response.is_loading)
        });
        let source_commit_count = commits.len();
        let repository = repository.read(cx);
        self.has_uncommitted_changes = repository.status_summary().count > 0;
        let commits = self.filtered_commits(commits, repository);
        self.graph_data.injected_rows = self.injected_rows(&commits);
        self.graph_data.add_commits(&commits);
        self.graph_data.source_commit_count = source_commit_count;
        if !is_loading {
            self.graph_data.max_commit_count =
                AllCommitCount::FullyLoaded(self.graph_data.commits.len());
        }
        if let Some(sha) = selected_sha {
            self.selected_entry_idx = self.graph_data.row_for(sha);
        }
        (self.graph_data.commits.len(), is_loading)
    }

    /// Keeps the commits the filters show. Without the history of every branch, the branch filters
    /// keep whole histories, so parents stay as they are; the author filter skips commits, so each
    /// kept commit's parents become its closest kept ancestors.
    fn filtered_commits(
        &self,
        commits: Vec<Arc<InitialGraphCommitData>>,
        repository: &Repository,
    ) -> Vec<Arc<InitialGraphCommitData>> {
        if self.log_source != LogSource::All {
            return commits;
        }
        let (commits, reflog_shas) = self.with_reflog_commits(commits);
        if !self.needs_whole_history() {
            return commits;
        }
        let options = self.view_options;
        let remote_names = repository
            .branch_list
            .iter()
            .filter_map(|branch| branch.remote_name())
            .map(|remote| remote.to_string())
            .collect::<HashSet<_>>();
        let row_of = commits
            .iter()
            .enumerate()
            .map(|(row, commit)| (commit.sha, row))
            .collect::<HashMap<_, _>>();

        let is_hidden_decoration = |decoration: &str| {
            (options.hide_remote_branches && is_remote_decoration(decoration, &remote_names))
                || (!options.show_tags && decoration.starts_with("tag: "))
        };
        // `--first-parent` only follows a merge's first parent.
        let followed_parents = |commit: &InitialGraphCommitData| -> SmallVec<[Oid; 1]> {
            if options.first_parent_only {
                commit.parents.iter().take(1).copied().collect()
            } else {
                commit.parents.clone()
            }
        };

        let mut visible = vec![true; commits.len()];
        if !self.filter.branches.is_empty()
            || options.hide_remote_branches
            || !options.show_tags
            || options.first_parent_only
        {
            visible = vec![false; commits.len()];
            let mut pending = commits
                .iter()
                .enumerate()
                .filter(|(_, commit)| {
                    if self.filter.branches.is_empty() {
                        reflog_shas.contains(&commit.sha)
                            || commit
                                .ref_names
                                .iter()
                                .any(|decoration| !is_hidden_decoration(decoration))
                    } else {
                        commit.ref_names.iter().any(|decoration| {
                            Self::ref_name_from_decoration(decoration)
                                .is_some_and(|name| self.filter.branches.contains(&name))
                        })
                    }
                })
                .map(|(row, _)| row)
                .collect::<Vec<_>>();
            while let Some(row) = pending.pop() {
                let Some(is_visible) = visible.get_mut(row) else {
                    continue;
                };
                if *is_visible {
                    continue;
                }
                *is_visible = true;
                if let Some(commit) = commits.get(row) {
                    pending.extend(
                        followed_parents(commit)
                            .iter()
                            .filter_map(|parent| row_of.get(parent).copied()),
                    );
                }
            }
        }

        // While the authors are loading, the author filter shows everything.
        let authors = self
            .commit_authors
            .as_ref()
            .filter(|_| !self.filter.authors.is_empty());
        let kept = commits
            .iter()
            .zip(&visible)
            .map(|(commit, is_visible)| {
                *is_visible
                    && authors.is_none_or(|authors| {
                        authors
                            .get(&commit.sha)
                            .is_some_and(|author| self.filter.authors.contains(author))
                    })
            })
            .collect::<Vec<_>>();

        let mut closest_kept_ancestors: Vec<SmallVec<[Oid; 1]>> =
            vec![SmallVec::new(); commits.len()];
        if authors.is_some() {
            // Parents always come after their children in the log, so walking it backwards
            // visits each parent before its children.
            for row in (0..commits.len()).rev() {
                let mut ancestors: SmallVec<[Oid; 1]> = SmallVec::new();
                let parents = commits
                    .get(row)
                    .map(|commit| followed_parents(commit))
                    .unwrap_or_default();
                for parent in &parents {
                    let Some(&parent_row) = row_of.get(parent) else {
                        continue;
                    };
                    let reached = if kept.get(parent_row).copied().unwrap_or(false) {
                        SmallVec::from_slice(&[*parent])
                    } else {
                        closest_kept_ancestors
                            .get(parent_row)
                            .cloned()
                            .unwrap_or_default()
                    };
                    for oid in reached {
                        if !ancestors.contains(&oid) {
                            ancestors.push(oid);
                        }
                    }
                }
                if let Some(slot) = closest_kept_ancestors.get_mut(row) {
                    *slot = ancestors;
                }
            }
        }

        commits
            .iter()
            .enumerate()
            .filter(|(row, _)| kept.get(*row).copied().unwrap_or(false))
            .map(|(row, commit)| {
                let parents = if authors.is_some() {
                    closest_kept_ancestors.get(row).cloned().unwrap_or_default()
                } else {
                    followed_parents(commit)
                };
                let ref_names = commit
                    .ref_names
                    .iter()
                    .filter(|decoration| !is_hidden_decoration(decoration))
                    .cloned()
                    .collect::<Vec<_>>();
                if parents == commit.parents && ref_names.len() == commit.ref_names.len() {
                    commit.clone()
                } else {
                    Arc::new(InitialGraphCommitData {
                        sha: commit.sha,
                        parents,
                        ref_names,
                    })
                }
            })
            .collect()
    }

    /// The stash and uncommitted changes rows, for the history of every branch.
    fn injected_rows(&self, commits: &[Arc<InitialGraphCommitData>]) -> InjectedRows {
        let mut rows = InjectedRows::default();
        // Placed among the commits of one author, they would look like that author's work.
        if self.log_source != LogSource::All || !self.filter.authors.is_empty() {
            return rows;
        }
        let shown = commits
            .iter()
            .map(|commit| commit.sha)
            .collect::<HashSet<_>>();
        if self.has_uncommitted_changes
            && let Some(head) = self.head_oid_from(commits)
            && let Some(oid) = uncommitted_changes_oid()
        {
            rows.uncommitted = Some(Arc::new(InitialGraphCommitData {
                sha: oid,
                parents: smallvec![head],
                ref_names: Vec::new(),
            }));
        }
        let stashes = if self.view_options.show_stashes {
            &self.stashes[..]
        } else {
            &[]
        };
        for stash in stashes {
            if shown.contains(&stash.base) {
                rows.stashes_by_base
                    .entry(stash.base)
                    .or_default()
                    .push(Arc::new(InitialGraphCommitData {
                        sha: stash.oid,
                        parents: smallvec![stash.base],
                        ref_names: vec![stash_name(stash.index).into()],
                    }));
            }
        }
        rows
    }

    /// The checked out commit, as decorated in the log.
    fn head_oid_from(&self, commits: &[Arc<InitialGraphCommitData>]) -> Option<Oid> {
        commits
            .iter()
            .find(|commit| {
                commit.ref_names.iter().any(|decoration| {
                    decoration.as_ref() == "HEAD" || decoration.starts_with("HEAD -> ")
                })
            })
            .map(|commit| commit.sha)
    }

    fn row_kind(&self, row: usize) -> RowKind {
        let Some(commit) = self.graph_data.commits.get(row) else {
            return RowKind::Commit;
        };
        if commit.data.sha.is_zero() {
            return RowKind::UncommittedChanges;
        }
        match self
            .stashes
            .iter()
            .find(|stash| stash.oid == commit.data.sha)
        {
            Some(stash) => RowKind::Stash { index: stash.index },
            None => RowKind::Commit,
        }
    }

    /// Finds the commit each stash was made on, so its row can go right above that commit.
    fn resolve_stashes(&mut self, cx: &mut Context<Self>) {
        let Some(repository) = self.get_repository(cx) else {
            return;
        };
        let entries = repository.read(cx).cached_stash().entries;
        let states = repository.update(cx, |repository, cx| {
            entries
                .iter()
                .map(|entry| {
                    (
                        entry.index,
                        entry.oid,
                        repository.fetch_commit_data(entry.oid, true, cx).clone(),
                    )
                })
                .collect::<Vec<_>>()
        });
        self._stashes_task = Some(cx.spawn(async move |this, cx| {
            let mut stashes = Vec::with_capacity(states.len());
            for (index, oid, state) in states {
                let data = match state {
                    CommitDataState::Loaded(data) => Some(data),
                    CommitDataState::Loading(Some(receiver)) => receiver.await.ok(),
                    CommitDataState::Loading(None) => None,
                };
                if let Some(base) = data.and_then(|data| data.parents.first().copied()) {
                    stashes.push(GraphStash { index, oid, base });
                }
            }
            this.update(cx, |this, cx| {
                if this.stashes != stashes {
                    this.stashes = stashes;
                    if this.log_source == LogSource::All {
                        this.rebuild_graph(cx);
                    }
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    fn ensure_authors_loaded(&mut self, cx: &mut Context<Self>) {
        if self.commit_authors.is_none() && self._authors_task.is_none() {
            self.load_authors(cx);
        }
    }

    fn load_authors(&mut self, cx: &mut Context<Self>) {
        let runner = match self.git_runner(cx) {
            Ok(runner) => runner,
            Err(message) => {
                self.authors_error = Some(message);
                return;
            }
        };
        let task = load_commit_authors(&runner, cx);
        self._authors_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this._authors_task = None;
                match result {
                    Ok(authors) => {
                        this.author_names = authors
                            .iter()
                            .map(|(_, author)| author.clone())
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect();
                        this.commit_authors = Some(Rc::new(authors.into_iter().collect()));
                        this.authors_error = None;
                        if !this.filter.authors.is_empty() {
                            this.rebuild_graph(cx);
                        }
                    }
                    Err(error) => {
                        this.authors_error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn git_runner(&self, cx: &App) -> Result<GitRunner, SharedString> {
        let repository = self
            .get_repository(cx)
            .ok_or_else(|| t!("The repository is no longer open"))?;
        let workspace = self
            .workspace
            .upgrade()
            .ok_or_else(|| t!("The repository is no longer open"))?;
        GitRunner::new(
            repository.read(cx),
            workspace.read(cx).project().read(cx),
            cx,
        )
    }

    fn graph_actions(&self, cx: &Context<Self>) -> Option<GraphActions> {
        let repository = self.get_repository(cx)?;
        Some(GraphActions {
            repository: repository.downgrade(),
            workspace: self.workspace.clone(),
            graph: cx.weak_entity(),
            runner: self.git_runner(cx),
        })
    }

    /// Reads the graph from git again, after an operation that changes refs Wu doesn't watch,
    /// such as tags and remotes.
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        if let Some(repository) = self.get_repository(cx) {
            repository.update(cx, |repository, _| repository.reload_graph_data());
        }
        if self.filter.authors.is_empty() {
            self.commit_authors = None;
            self.author_names.clear();
        } else {
            self.load_authors(cx);
        }
        if self.view_options.include_reflog_commits {
            self.load_reflog_commits(cx);
        }
        self.resolve_stashes(cx);
        self.invalidate_state(cx);
    }

    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.rebuild_graph(cx);
        self.search_state.state.next_state();
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    pub(crate) fn show_only_branch(&mut self, branch: SharedString, cx: &mut Context<Self>) {
        self.filter.branches = BTreeSet::from([branch]);
        self.apply_filter(cx);
    }

    fn toggle_branch_filter(&mut self, branch: SharedString, cx: &mut Context<Self>) {
        if !self.filter.branches.remove(&branch) {
            self.filter.branches.insert(branch);
        }
        self.apply_filter(cx);
    }

    fn show_all_branches(&mut self, cx: &mut Context<Self>) {
        self.filter.branches.clear();
        self.apply_filter(cx);
    }

    fn toggle_author_filter(&mut self, author: SharedString, cx: &mut Context<Self>) {
        if !self.filter.authors.remove(&author) {
            self.filter.authors.insert(author);
        }
        self.apply_filter(cx);
    }

    fn show_all_authors(&mut self, cx: &mut Context<Self>) {
        self.filter.authors.clear();
        self.apply_filter(cx);
    }

    fn set_hide_remote_branches(&mut self, hide: bool, cx: &mut Context<Self>) {
        let mut options = self.view_options;
        options.hide_remote_branches = hide;
        self.set_view_options(options, cx);
    }

    fn needs_whole_history(&self) -> bool {
        self.filter.is_active() || self.view_options.needs_whole_history()
    }

    pub(crate) fn view_options(&self) -> GraphViewOptions {
        self.view_options
    }

    pub(crate) fn set_view_options(&mut self, options: GraphViewOptions, cx: &mut Context<Self>) {
        if options == self.view_options {
            return;
        }
        let shows_reflog_commits =
            options.include_reflog_commits && !self.view_options.include_reflog_commits;
        self.view_options = options;
        self.save_view_options(cx);
        if shows_reflog_commits {
            self.load_reflog_commits(cx);
        }
        self.apply_filter(cx);
    }

    /// View options are remembered by the repository's folder.
    fn view_options_key(&self, cx: &App) -> Option<String> {
        let repository = self.get_repository(cx)?;
        Some(
            repository
                .read(cx)
                .work_directory_abs_path
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn load_view_options(&mut self, cx: &mut Context<Self>) {
        self.view_options = self
            .view_options_key(cx)
            .and_then(|key| {
                KeyValueStore::global(cx)
                    .scoped(VIEW_OPTIONS_NAMESPACE)
                    .read(&key)
                    .log_err()
                    .flatten()
            })
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        self.reflog_commits = None;
        if self.view_options.include_reflog_commits {
            self.load_reflog_commits(cx);
        }
    }

    fn save_view_options(&self, cx: &App) {
        let Some(key) = self.view_options_key(cx) else {
            return;
        };
        let Some(value) = serde_json::to_string(&self.view_options).log_err() else {
            return;
        };
        let db = KeyValueStore::global(cx);
        db::write_and_log(cx, move || async move {
            db.scoped(VIEW_OPTIONS_NAMESPACE).write(key, value).await
        });
    }

    fn load_reflog_commits(&mut self, cx: &mut Context<Self>) {
        let runner = match self.git_runner(cx) {
            Ok(runner) => runner,
            Err(message) => {
                log::error!("couldn't list the commits only reflogs mention: {message}");
                return;
            }
        };
        let task = load_reflog_commits(&runner, cx);
        self._reflog_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(commits) => {
                        this.reflog_commits = Some(commits);
                        if this.view_options.include_reflog_commits {
                            this.rebuild_graph(cx);
                        }
                    }
                    Err(error) => {
                        log::error!("couldn't list the commits only reflogs mention: {error:#}")
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Adds the commits only reflogs mention. They go right before the first logged commit that
    /// is a parent of one of them: logged commits never descend from them, so every commit still
    /// comes before its parents. Returns the added commits too.
    fn with_reflog_commits(
        &self,
        commits: Vec<Arc<InitialGraphCommitData>>,
    ) -> (Vec<Arc<InitialGraphCommitData>>, HashSet<Oid>) {
        let Some(reflog_commits) = self
            .reflog_commits
            .as_ref()
            .filter(|_| self.view_options.include_reflog_commits)
        else {
            return (commits, HashSet::default());
        };
        let logged = commits
            .iter()
            .map(|commit| commit.sha)
            .collect::<HashSet<_>>();
        // The stash's reflog lists each stash with the commits holding its index and untracked
        // files, which the stash rows already stand for.
        let stash_shas = self
            .stashes
            .iter()
            .map(|stash| stash.oid)
            .collect::<HashSet<_>>();
        let mut stash_parts = HashSet::default();
        for commit in reflog_commits {
            if stash_shas.contains(&commit.sha) {
                stash_parts.insert(commit.sha);
                stash_parts.extend(commit.parents.iter().skip(1).copied());
            }
        }
        let added = reflog_commits
            .iter()
            .filter(|commit| !logged.contains(&commit.sha) && !stash_parts.contains(&commit.sha))
            .cloned()
            .collect::<Vec<_>>();
        if added.is_empty() {
            return (commits, HashSet::default());
        }
        let added_parents = added
            .iter()
            .flat_map(|commit| commit.parents.iter().copied())
            .collect::<HashSet<_>>();
        let position = commits
            .iter()
            .position(|commit| added_parents.contains(&commit.sha))
            .unwrap_or(commits.len());
        let added_shas = added.iter().map(|commit| commit.sha).collect();
        let mut merged = Vec::with_capacity(commits.len() + added.len());
        merged.extend(commits.iter().take(position).cloned());
        merged.extend(added);
        merged.extend(commits.iter().skip(position).cloned());
        (merged, added_shas)
    }

    /// The local and remote branch names, for the branch filter.
    fn branch_names(&self, cx: &App) -> (Vec<SharedString>, Vec<SharedString>) {
        let Some(repository) = self.get_repository(cx) else {
            return (Vec::new(), Vec::new());
        };
        let mut local = Vec::new();
        let mut remote = Vec::new();
        for branch in repository.read(cx).branch_list.iter() {
            let name = SharedString::from(branch.name().to_string());
            if branch.is_remote() {
                if !name.ends_with("/HEAD") {
                    remote.push(name);
                }
            } else {
                local.push(name);
            }
        }
        local.sort();
        remote.sort();
        (local, remote)
    }

    fn get_repository(&self, cx: &App) -> Option<Entity<Repository>> {
        let git_store = self.git_store.read(cx);
        git_store.repositories().get(&self.repo_id).cloned()
    }

    /// Checks whether a ref name from git's `%D` decoration
    ///  format refers to the currently checked-out branch.
    fn is_head_ref(ref_name: &str, head_branch_name: &Option<SharedString>) -> bool {
        ref_name == "HEAD"
            || head_branch_name.as_ref().is_some_and(|head| {
                ref_name == head.as_ref()
                    || ref_name.strip_prefix("HEAD -> ") == Some(head.as_ref())
            })
    }

    /// Whether the commit is the checked out one, as decorated in the log.
    fn is_head_commit(commit: &InitialGraphCommitData) -> bool {
        commit
            .ref_names
            .iter()
            .any(|decoration| decoration.as_str() == "HEAD" || decoration.starts_with("HEAD -> "))
    }

    /// Extracts a ref name (branch, remote ref, or tag) from a decoration in
    /// git's `%D` format, returning `None` for a detached `HEAD`.
    pub(crate) fn ref_name_from_decoration(decoration: &str) -> Option<SharedString> {
        let name = decoration
            .strip_prefix("tag: ")
            .or_else(|| decoration.strip_prefix("HEAD -> "))
            .unwrap_or(decoration);
        if name.is_empty() || name == "HEAD" {
            return None;
        }
        Some(SharedString::from(name.to_string()))
    }

    fn render_chip(
        &self,
        name: &SharedString,
        accent_color: gpui::Hsla,
        is_head: bool,
    ) -> impl IntoElement {
        Chip::new(name.clone())
            .label_size(LabelSize::Small)
            .truncate()
            .tooltip({
                let name = name.clone();
                move |_, cx| Tooltip::simple(name.clone(), cx)
            })
            .map(|chip| {
                if is_head {
                    chip.icon(IconName::Check)
                        .icon_color(Color::Custom(gpui::white()))
                        .label_color(Color::Custom(gpui::white()))
                        .bg_color(accent_color)
                        .border_color(accent_color)
                } else {
                    chip.bg_color(accent_color.opacity(0.08))
                        .border_color(accent_color.opacity(0.25))
                }
            })
    }

    /// Renders a ref chip for the commit at `commit_idx`. Chips that name a ref
    /// (branch, remote ref, or tag) get a right-click handler that opens a
    /// ref-specific context menu, so that custom commands can be resolved
    /// against the clicked ref.
    fn render_ref_chip(
        &self,
        name: &SharedString,
        accent_color: gpui::Hsla,
        is_head: bool,
        commit_idx: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chip = self.render_chip(name, accent_color, is_head);
        if Self::ref_name_from_decoration(name).is_none() {
            return chip.into_any_element();
        }
        let decoration = name.clone();
        div()
            .min_w_0()
            .child(chip)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.deploy_entry_context_menu(
                        event.position,
                        commit_idx,
                        Some(decoration.clone()),
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                }),
            )
            .into_any_element()
    }

    fn render_table_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Vec<AnyElement>> {
        let repository = self.get_repository(cx);

        let head_branch_name: Option<SharedString> = repository.as_ref().and_then(|repo| {
            repo.read(cx)
                .snapshot()
                .branch
                .as_ref()
                .map(|branch| SharedString::from(branch.name().to_string()))
        });

        let row_height = Self::row_height(window, cx);

        // We fetch data outside the visible viewport to avoid loading entries when
        // users scroll through the git graph
        if let Some(repository) = repository.as_ref() {
            const FETCH_RANGE: usize = 100;
            repository.update(cx, |repository, cx| {
                self.graph_data.commits[range.start.saturating_sub(FETCH_RANGE)
                    ..(range.end + FETCH_RANGE)
                        .min(self.graph_data.commits.len().saturating_sub(1))]
                    .iter()
                    .filter(|commit| !commit.data.sha.is_zero())
                    .for_each(|commit| {
                        repository.fetch_commit_data(commit.data.sha, false, cx);
                    });
            });
        }

        let date_format = ProjectSettings::get_global(cx).git.graph_date_format;
        range
            .map(|idx| {
                let Some((commit, repository)) =
                    self.graph_data.commits.get(idx).zip(repository.as_ref())
                else {
                    return vec![
                        div().h(row_height).into_any_element(),
                        div().h(row_height).into_any_element(),
                        div().h(row_height).into_any_element(),
                        div().h(row_height).into_any_element(),
                    ];
                };

                if commit.data.sha.is_zero() {
                    let changed_files = repository.read(cx).status_summary().count;
                    return vec![
                        Label::new(t!("Uncommitted Changes ({count})", count = changed_files))
                            .italic()
                            .truncate()
                            .into_any_element(),
                        div().into_any_element(),
                        div().into_any_element(),
                        Label::new("*").color(Color::Muted).into_any_element(),
                    ];
                }

                let data = repository.update(cx, |repository, cx| {
                    repository
                        .fetch_commit_data(commit.data.sha, false, cx)
                        .clone()
                });

                let short_sha = commit.data.sha.display_short();
                let mut formatted_time = String::new();
                let subject: SharedString;
                let author_name: SharedString;

                if let CommitDataState::Loaded(ref data) = data {
                    subject = data.subject.clone();
                    author_name = data.author_name.clone();
                    formatted_time = format_timestamp(data.commit_timestamp, date_format);
                } else {
                    subject = t!("Loading…");
                    author_name = "".into();
                }

                let accent_colors = cx.theme().accents();
                let accent_color = accent_colors
                    .0
                    .get(commit.color_idx)
                    .copied()
                    .unwrap_or_else(|| accent_colors.0.first().copied().unwrap_or_default());

                let is_selected = self.selected_entry_idx == Some(idx);
                let is_head_commit = Self::is_head_commit(&commit.data);
                let is_matched = self.search_state.matches.contains(&commit.data.sha);
                let column_label = |label: SharedString| {
                    Label::new(label)
                        .when(!is_selected, |c| c.color(Color::Muted))
                        .truncate()
                        .into_any_element()
                };

                let subject_label = if is_matched {
                    let query = match &self.search_state.state {
                        QueryState::Confirmed((query, _)) => Some(query.clone()),
                        _ => None,
                    };
                    let highlight_ranges = query
                        .and_then(|q| {
                            let ranges = if self.search_state.case_sensitive {
                                subject
                                    .match_indices(q.as_str())
                                    .map(|(start, matched)| start..start + matched.len())
                                    .collect::<Vec<_>>()
                            } else {
                                let q = q.to_lowercase();
                                let subject_lower = subject.to_lowercase();

                                subject_lower
                                    .match_indices(&q)
                                    .filter_map(|(start, matched)| {
                                        let end = start + matched.len();
                                        subject.is_char_boundary(start).then_some(()).and_then(
                                            |_| subject.is_char_boundary(end).then_some(start..end),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            };

                            (!ranges.is_empty()).then_some(ranges)
                        })
                        .unwrap_or_default();
                    HighlightedLabel::from_ranges(subject, highlight_ranges)
                        .when(!is_selected && !is_head_commit, |c| c.color(Color::Muted))
                        .when(is_head_commit, |c| c.weight(FontWeight::BOLD))
                        .truncate()
                        .into_any_element()
                } else if is_head_commit {
                    Label::new(subject)
                        .weight(FontWeight::BOLD)
                        .truncate()
                        .into_any_element()
                } else {
                    column_label(subject)
                };

                vec![
                    div()
                        .id(ElementId::NamedInteger("commit-subject".into(), idx as u64))
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .gap_2()
                                .overflow_hidden()
                                .children((!commit.data.ref_names.is_empty()).then(|| {
                                    h_flex().gap_1().children(commit.data.ref_names.iter().map(
                                        |name| {
                                            let is_head =
                                                Self::is_head_ref(name.as_ref(), &head_branch_name);
                                            self.render_ref_chip(
                                                name,
                                                accent_color,
                                                is_head,
                                                idx,
                                                cx,
                                            )
                                        },
                                    ))
                                }))
                                .child(subject_label),
                        )
                        .into_any_element(),
                    column_label(formatted_time.into()),
                    column_label(author_name),
                    {
                        let sha = commit.data.sha;
                        let sha_label = if self.copied_commit == Some(sha) {
                            Label::new(t!("Copied!"))
                                .color(Color::Success)
                                .truncate()
                                .into_any_element()
                        } else {
                            column_label(short_sha.into())
                        };
                        div()
                            .id(ElementId::NamedInteger("commit-sha".into(), idx as u64))
                            .overflow_hidden()
                            .cursor_pointer()
                            .child(sha_label)
                            .tooltip(Tooltip::text(t!("Copy Commit SHA")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.copy_commit_sha_from_table(sha, cx);
                            }))
                            .into_any_element()
                    },
                ]
            })
            .collect()
    }

    fn cancel(&mut self, _: &Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected_entry_idx = None;
        self.selected_commit_diff = None;
        self.selected_commit_diff_stats = None;
        self.selected_commit_line_counts = Rc::default();
        self.changed_files_expanded_dirs.clear();
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    fn select_first(&mut self, _: &SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_entry(0, ScrollStrategy::Nearest, cx);
    }

    fn select_prev(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected_entry_idx) = &self.selected_entry_idx {
            self.select_entry(
                selected_entry_idx.saturating_sub(1),
                ScrollStrategy::Nearest,
                cx,
            );
        } else {
            self.select_first(&SelectFirst, window, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected_entry_idx) = &self.selected_entry_idx {
            self.select_entry(
                selected_entry_idx
                    .saturating_add(1)
                    .min(self.graph_data.commits.len().saturating_sub(1)),
                ScrollStrategy::Nearest,
                cx,
            );
        } else {
            self.select_prev(&SelectPrevious, window, cx);
        }
    }

    fn select_last(&mut self, _: &SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_entry(
            self.graph_data.commits.len().saturating_sub(1),
            ScrollStrategy::Nearest,
            cx,
        );
    }

    fn scroll_up(&mut self, _: &ScrollUp, window: &mut Window, cx: &mut Context<Self>) {
        let step = (self.visible_row_count(window, cx) / 2).max(1);
        let target_idx = self.selected_entry_idx.unwrap_or(0).saturating_sub(step);

        self.select_entry(target_idx, ScrollStrategy::Nearest, cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, window: &mut Window, cx: &mut Context<Self>) {
        let Some(last_entry_idx) = self.graph_data.commits.len().checked_sub(1) else {
            return;
        };

        let step = (self.visible_row_count(window, cx) / 2).max(1);
        let target_idx = self
            .selected_entry_idx
            .unwrap_or(0)
            .saturating_add(step)
            .min(last_entry_idx);

        self.select_entry(target_idx, ScrollStrategy::Nearest, cx);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.open_selected_commit_view(window, cx);
    }

    fn toggle_changed_files_view(
        &mut self,
        _: &ToggleChangedFilesView,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.changed_files_view_mode = self.changed_files_view_mode.toggled();
        self.changed_files_scroll_handle
            .scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn search(&mut self, query: SharedString, cx: &mut Context<Self>) {
        let Some(repo) = self.get_repository(cx) else {
            return;
        };

        self.search_state.matches.clear();
        self.search_state.selected_index = None;
        self.search_state.editor.update(cx, |editor, _cx| {
            editor.set_text_style_refinement(Default::default());
        });

        if query.as_str().is_empty() {
            self.search_state.state = QueryState::Empty;
            cx.notify();
            return;
        }

        let (request_tx, request_rx) = async_channel::unbounded::<Oid>();

        repo.update(cx, |repo, cx| {
            repo.search_commits(
                self.log_source.clone(),
                SearchCommitArgs {
                    query: query.clone(),
                    case_sensitive: self.search_state.case_sensitive,
                },
                request_tx,
                cx,
            );
        });

        let search_task = cx.spawn(async move |this, cx| {
            while let Ok(first_oid) = request_rx.recv().await {
                let mut pending_oids = vec![first_oid];
                while let Ok(oid) = request_rx.try_recv() {
                    pending_oids.push(oid);
                }

                this.update(cx, |this, cx| {
                    if this.search_state.selected_index.is_none() {
                        this.search_state.selected_index = Some(0);
                        this.select_commit_by_sha(first_oid, cx);
                    }

                    this.search_state.matches.extend(pending_oids);
                    cx.notify();
                })
                .ok();
            }

            this.update(cx, |this, cx| {
                if this.search_state.matches.is_empty() {
                    this.search_state.editor.update(cx, |editor, cx| {
                        editor.set_text_style_refinement(TextStyleRefinement {
                            color: Some(Color::Error.color(cx)),
                            ..Default::default()
                        });
                    });
                }
            })
            .ok();
        });

        self.search_state.state = QueryState::Confirmed((query, search_task));
        cx.emit(ItemEvent::Edit);
    }

    fn confirm_search(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_state.editor.read(cx).text(cx).into();
        self.search(query, cx);
    }

    fn activate_search_editor_if_focused(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_state.editor.update(cx, |editor, cx| {
            if editor.is_focused(window) {
                editor.select_all(&Default::default(), window, cx);
                editor.show_cursor(cx);
            }
        });
    }

    fn focus_next_tab_stop(
        &mut self,
        _: &FocusNextTabStop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus_next(cx);
        self.activate_search_editor_if_focused(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn focus_previous_tab_stop(
        &mut self,
        _: &FocusPreviousTabStop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus_prev(cx);
        self.activate_search_editor_if_focused(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn select_entry(
        &mut self,
        idx: usize,
        scroll_strategy: ScrollStrategy,
        cx: &mut Context<Self>,
    ) {
        if let Some(commit) = self.graph_data.commits.get(idx)
            && self.focused_commit != Some(commit.data.sha)
        {
            self.focused_commit = Some(commit.data.sha);
            cx.notify();
        }

        if self.selected_entry_idx == Some(idx) || idx >= self.graph_data.commits.len() {
            debug_assert!(
                idx < self.graph_data.commits.len(),
                "attempted to select out of bounds index: {idx}, commits.len: {}",
                self.graph_data.commits.len()
            );
            return;
        }

        self.selected_entry_idx = Some(idx);
        self.selected_commit_diff = None;
        self.selected_commit_diff_stats = None;
        self.selected_commit_line_counts = Rc::default();
        self.changed_files_expanded_dirs.clear();
        self.changed_files_scroll_handle
            .scroll_to_item(0, ScrollStrategy::Top);
        self.table_interaction_state.update(cx, |state, cx| {
            state.scroll_handle.scroll_to_item(idx, scroll_strategy);
            cx.notify();
        });

        let Some(commit) = self.graph_data.commits.get(idx) else {
            return;
        };

        // The uncommitted changes aren't a commit, so they have no message or diff to load.
        if commit.data.sha.is_zero() {
            cx.emit(ItemEvent::Edit);
            cx.notify();
            return;
        }

        let Some(repository) = self.get_repository(cx) else {
            return;
        };

        let commit_message_handle = commit.data.sha;
        let diff_handle = commit.data.sha.to_string();

        self.load_selected_commit_message(cx, &commit_message_handle, &repository);

        let diff_receiver =
            repository.update(cx, |repo, _| repo.load_commit_diff(diff_handle, false));

        self._commit_diff_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(diff)) = diff_receiver.await {
                this.update(cx, |this, cx| {
                    let line_counts = compute_file_line_counts(&diff);
                    let stats = line_counts.values().fold(
                        (0, 0),
                        |(added, removed), (file_added, file_removed)| {
                            (added + file_added, removed + file_removed)
                        },
                    );
                    this.selected_commit_diff = Some(diff);
                    this.selected_commit_diff_stats = Some(stats);
                    this.selected_commit_line_counts = Rc::new(line_counts);
                    cx.notify();
                })
                .ok();
            }
        }));

        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    fn load_selected_commit_message(
        &mut self,
        cx: &mut Context<'_, Self>,
        sha: &Oid,
        repository: &Entity<Repository>,
    ) {
        if self
            .selected_commit_message
            .as_ref()
            .is_some_and(|old| old.sha == *sha)
        {
            return;
        }

        self._selected_commit_message_task = None;
        match repository.update(cx, |repo, cx| {
            repo.fetch_commit_data(*sha, true, cx).clone()
        }) {
            CommitDataState::Loaded(commit_data) => {
                self.set_selected_commit_message(cx, commit_data.sha, commit_data.message.clone());
            }
            CommitDataState::Loading(Some(receiver)) => {
                self._selected_commit_message_task = Some(cx.spawn(async move |this, cx| {
                    if let Ok(commit_data) = receiver.await {
                        this.update(cx, |this, cx| {
                            this.set_selected_commit_message(
                                cx,
                                commit_data.sha,
                                commit_data.message.clone(),
                            );
                        })
                        .log_err();
                    }
                }))
            }
            _ => {
                debug_panic!(
                    "Fetched commit data asynchronously, but was not given a listener or cached commit data."
                );
            }
        };
    }

    fn set_selected_commit_message(
        &mut self,
        cx: &mut Context<'_, GitGraph>,
        sha: Oid,
        message: SharedString,
    ) {
        let languages = self
            .workspace
            .read_with(cx, |workspace, cx| {
                workspace.project().read(cx).languages().clone()
            })
            .log_err();
        self.selected_commit_message = Some(DetailPanelCommitMessage {
            sha,
            message: cx.new(|cx| Markdown::new(message, languages, None, cx)),
            scroll_handle: ScrollHandle::new(),
        });
        self._selected_commit_message_task = None;
        cx.notify();
    }

    fn select_previous_match(&mut self, cx: &mut Context<Self>) {
        if self.search_state.matches.is_empty() {
            return;
        }

        let mut prev_selection = self.search_state.selected_index.unwrap_or_default();

        if prev_selection == 0 {
            prev_selection = self.search_state.matches.len() - 1;
        } else {
            prev_selection -= 1;
        }

        let Some(&oid) = self.search_state.matches.get_index(prev_selection) else {
            return;
        };

        self.search_state.selected_index = Some(prev_selection);
        self.select_commit_by_sha(oid, cx);
    }

    fn select_next_match(&mut self, cx: &mut Context<Self>) {
        if self.search_state.matches.is_empty() {
            return;
        }

        let mut next_selection = self
            .search_state
            .selected_index
            .map(|index| index + 1)
            .unwrap_or_default();

        if next_selection >= self.search_state.matches.len() {
            next_selection = 0;
        }

        let Some(&oid) = self.search_state.matches.get_index(next_selection) else {
            return;
        };

        self.search_state.selected_index = Some(next_selection);
        self.select_commit_by_sha(oid, cx);
    }

    pub fn set_repo_id(&mut self, repo_id: RepositoryId, cx: &mut Context<Self>) {
        if repo_id != self.repo_id
            && self
                .git_store
                .read(cx)
                .repositories()
                .contains_key(&repo_id)
        {
            self.repo_id = repo_id;
            // Branches, authors and stashes belong to the previous repository.
            self.filter = GraphFilter::default();
            self.load_view_options(cx);
            self.commit_authors = None;
            self.author_names.clear();
            self._authors_task = None;
            self.stashes.clear();
            self.focused_commit = None;
            self.branch_trail.clear();
            self.last_fork_point = None;
            self.invalidate_state(cx);
            self.resolve_stashes(cx);
            cx.emit(ItemEvent::UpdateTab);
        }
    }

    pub fn select_commit_by_sha(&mut self, sha: impl TryInto<Oid>, cx: &mut Context<Self>) {
        fn inner(this: &mut GitGraph, oid: Oid, cx: &mut Context<GitGraph>) {
            let Some(index) = this.graph_data.row_for(oid) else {
                this.pending_select_sha = Some(oid);
                return;
            };

            this.pending_select_sha = None;
            this.select_entry(index, ScrollStrategy::Center, cx);
        }

        if let Ok(oid) = sha.try_into() {
            inner(self, oid, cx);
        }
    }

    fn head_oid(&self, cx: &App) -> Option<Oid> {
        let repository = self.get_repository(cx)?;
        let head_commit = repository.read(cx).head_commit.as_ref()?;
        head_commit.sha.parse::<Oid>().ok()
    }

    /// Scrolls to the commit at `row`, focuses it and flashes its row, without opening its details.
    fn reveal_commit(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(commit) = self.graph_data.commits.get(row) else {
            return;
        };
        let sha = commit.data.sha;
        self.focused_commit = Some(sha);
        self.flashed_commit = Some((sha, Instant::now()));
        self.table_interaction_state.update(cx, |state, cx| {
            state
                .scroll_handle
                .scroll_to_item(row, ScrollStrategy::Center);
            cx.notify();
        });
        cx.notify();
    }

    fn show_navigation_message(&self, message: SharedString, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_toast(
                    workspace::Toast::new(
                        NotificationId::unique::<GitGraphNavigationMessage>(),
                        message.to_string(),
                    )
                    .autohide(),
                    cx,
                );
            })
            .log_err();
    }

    fn go_to_current_commit(
        &mut self,
        _: &GoToCurrentCommit,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(head) = self.head_oid(cx) else {
            return;
        };
        match self.graph_data.row_for(head) {
            Some(row) => self.reveal_commit(row, cx),
            None => self.show_navigation_message(
                t!("The current commit is not shown in the Git Graph."),
                cx,
            ),
        }
    }

    fn go_to_newer_commit(&mut self, _: &GoToNewerCommit, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_branch_commit(false, cx);
    }

    fn go_to_older_commit(&mut self, _: &GoToOlderCommit, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_branch_commit(true, cx);
    }

    /// Steps to the parent (older) or child (newer) of the focused commit on its branch, so any
    /// branch can be walked through without checking it out. Without a focused commit, the walk
    /// starts at the current commit: Newer goes to it, and Older goes to its parent.
    fn go_to_branch_commit(&mut self, older: bool, cx: &mut Context<Self>) {
        let focused_row = self
            .focused_commit
            .and_then(|focused_commit| self.graph_data.row_for(focused_commit));
        let Some(mut row) = focused_row.or_else(|| {
            self.head_oid(cx)
                .and_then(|head| self.graph_data.row_for(head))
        }) else {
            return;
        };
        if focused_row.is_none() && !older {
            self.reveal_commit(row, cx);
            return;
        }
        let Some(sha) = self
            .graph_data
            .commits
            .get(row)
            .map(|commit| commit.data.sha)
        else {
            return;
        };

        let next_row = if older {
            self.graph_data.first_parent_row(row)
        } else {
            self.branch_trail
                .get(&sha)
                .and_then(|child| self.graph_data.row_for(*child))
                .or_else(|| self.graph_data.newer_row_on_branch(row))
        };
        if let Some(next_row) = next_row {
            if older && let Some(parent) = self.graph_data.commits.get(next_row) {
                self.branch_trail.insert(parent.data.sha, sha);
            }
            row = next_row;
        }
        // Stays on the commit when there is nothing further in that direction.
        self.reveal_commit(row, cx);
    }

    fn go_to_newer_fork_point(
        &mut self,
        _: &GoToNewerForkPoint,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_to_fork_point(false, cx);
    }

    fn go_to_older_fork_point(
        &mut self,
        _: &GoToOlderForkPoint,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_to_fork_point(true, cx);
    }

    /// The first press goes to the fork point closest to the current commit; after that, each
    /// press moves to the next older or newer one, staying on the last one in that direction.
    fn go_to_fork_point(&mut self, older: bool, cx: &mut Context<Self>) {
        let Some(head) = self.head_oid(cx) else {
            return;
        };
        let fork_points = self.graph_data.fork_points(head);
        let (Some(closest), Some(oldest)) = (fork_points.first(), fork_points.last()) else {
            self.show_navigation_message(
                t!("The current branch has no fork points in the Git Graph."),
                cx,
            );
            return;
        };

        let after = self
            .last_fork_point
            .filter(|(last_head, _)| *last_head == head)
            .and_then(|(_, last_fork_point)| {
                fork_points
                    .iter()
                    .find(|(oid, _)| *oid == last_fork_point)
                    .map(|(_, index)| *index)
            });
        let target = match after {
            None => closest,
            Some(after) if older => fork_points
                .iter()
                .find(|(_, index)| *index > after)
                .unwrap_or(oldest),
            Some(after) => fork_points
                .iter()
                .rev()
                .find(|(_, index)| *index < after)
                .unwrap_or(closest),
        }
        .0;

        self.last_fork_point = Some((head, target));
        if let Some(row) = self.graph_data.row_for(target) {
            self.reveal_commit(row, cx);
        }
    }

    /// Recomputes the emphasized branch when the focused commit or the loaded commits change.
    fn update_focused_branch(&mut self) {
        let Some(focused_commit) = self.focused_commit else {
            self.focused_branch = None;
            return;
        };
        let generation = self.graph_data.generation;
        if self.focused_branch.as_ref().is_some_and(|branch| {
            branch.commit == focused_commit && branch.graph_generation == generation
        }) {
            return;
        }
        self.focused_branch = self
            .graph_data
            .row_for(focused_commit)
            .map(|row| FocusedBranch {
                commit: focused_commit,
                graph_generation: generation,
                first_parents: Rc::new(self.graph_data.lane_first_parents(row)),
            });
    }

    /// How strongly the flashed commit's row is highlighted, fading from 1 to 0.
    fn flash_strength(&self) -> Option<(Oid, f32)> {
        let (sha, flashed_at) = self.flashed_commit?;
        let progress = flashed_at.elapsed().as_secs_f32() / FLASH_DURATION.as_secs_f32();
        (progress < 1.).then(|| (sha, 1. - progress))
    }

    fn copy_commit_sha_from_table(&mut self, sha: Oid, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(sha.to_string()));
        self.copied_commit = Some(sha);
        self._copied_commit_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_STATE_DURATION).await;
            this.update(cx, |this, cx| {
                this.copied_commit = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn open_selected_commit_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selected_entry_index) = self.selected_entry_idx else {
            return;
        };

        self.open_commit_view(selected_entry_index, window, cx);
    }

    fn open_commit_view(
        &mut self,
        entry_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(commit_entry) = self.graph_data.commits.get(entry_index) else {
            return;
        };

        let Some(repository) = self.get_repository(cx) else {
            return;
        };

        CommitView::open(
            commit_entry.data.sha.to_string(),
            repository.downgrade(),
            self.workspace.clone(),
            None,
            None,
            window,
            cx,
        );
    }

    fn copy_commit_sha(&mut self, entry_index: usize, cx: &mut Context<Self>) {
        let Some(commit) = self.graph_data.commits.get(entry_index) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(commit.data.sha.to_string()));
    }

    fn copy_selected_commit_sha(
        &mut self,
        _: &CopyCommitSha,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected_entry_index) = self.selected_entry_idx else {
            return;
        };
        self.copy_commit_sha(selected_entry_index, cx);
    }

    fn copy_commit_tag(&mut self, entry_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(commit) = self.graph_data.commits.get(entry_index) else {
            return;
        };

        let tag_names = commit
            .data
            .tag_names()
            .into_iter()
            .map(|tag_name| SharedString::from(tag_name.to_string()))
            .collect::<Vec<_>>();

        match tag_names.as_slice() {
            [] => {}
            [tag_name] => cx.write_to_clipboard(ClipboardItem::new_string(tag_name.to_string())),
            _ => {
                self.workspace
                    .update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |window, cx| {
                            CommitTagPicker::new(tag_names, window, cx)
                        });
                    })
                    .ok();
            }
        }
    }

    fn copy_selected_commit_tag(
        &mut self,
        _: &CopyCommitTag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected_entry_index) = self.selected_entry_idx else {
            return;
        };
        self.copy_commit_tag(selected_entry_index, window, cx);
    }

    /// `decoration` is the clicked ref chip's text in git's `%D` format, such as `tag: v1.0`.
    fn deploy_entry_context_menu(
        &mut self,
        position: Point<Pixels>,
        index: usize,
        decoration: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(commit) = self.graph_data.commits.get(index).cloned() else {
            return;
        };
        let actions = self.graph_actions(cx);
        match (self.row_kind(index), actions.clone()) {
            (RowKind::UncommittedChanges, Some(actions)) => {
                let menu = uncommitted_changes_context_menu(
                    actions,
                    self.focus_handle.clone(),
                    window,
                    cx,
                );
                self.set_context_menu(menu, position, Some(index), window, cx);
                return;
            }
            (RowKind::Stash { index: stash_index }, Some(actions)) => {
                let menu = stash_context_menu(
                    actions,
                    stash_index,
                    commit.data.sha,
                    self.focus_handle.clone(),
                    window,
                    cx,
                );
                self.set_context_menu(menu, position, Some(index), window, cx);
                return;
            }
            (RowKind::UncommittedChanges | RowKind::Stash { .. }, None) => return,
            (RowKind::Commit, _) => {}
        }

        let ref_name = decoration
            .as_deref()
            .and_then(Self::ref_name_from_decoration);
        let repository_entity = self.get_repository(cx);
        let graph_ref = decoration
            .as_deref()
            .zip(repository_entity.as_ref())
            .and_then(|(decoration, repository)| classify_ref(decoration, repository.read(cx)));
        let current_branch = repository_entity.as_ref().and_then(|repository| {
            repository
                .read(cx)
                .branch
                .as_ref()
                .map(|branch| SharedString::from(branch.name().to_string()))
        });
        let subject = repository_entity.as_ref().and_then(|repository| {
            match repository.update(cx, |repository, cx| {
                repository
                    .fetch_commit_data(commit.data.sha, false, cx)
                    .clone()
            }) {
                CommitDataState::Loaded(data) => Some(data.subject.clone()),
                CommitDataState::Loading(_) => None,
            }
        });
        let graph_actions = actions.map(|actions| -> Box<dyn FnOnce(ContextMenu) -> ContextMenu> {
            match graph_ref {
                Some(graph_ref) => {
                    Box::new(move |menu| add_ref_actions(menu, actions, graph_ref, current_branch))
                }
                None => {
                    let target = CommitMenuTarget {
                        sha: commit.data.sha,
                        subject,
                        parents: commit.data.parents.clone(),
                    };
                    Box::new(move |menu| add_commit_actions(menu, actions, target))
                }
            }
        });
        let repository = repository_entity.map(|repository| repository.downgrade());
        let context_menu = commit_context_menu(
            CommitContextMenuData {
                sha: commit.data.sha,
                tag_names: commit
                    .data
                    .tag_names()
                    .into_iter()
                    .map(|tag_name| SharedString::from(tag_name.to_string()))
                    .collect(),
            },
            CommitContextMenuSource::GitGraph,
            ref_name,
            self.focus_handle.clone(),
            repository,
            self.workspace.clone(),
            graph_actions,
            window,
            cx,
        );
        self.set_context_menu(context_menu, position, Some(index), window, cx);
    }

    fn set_context_menu(
        &mut self,
        context_menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        target_entry_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&context_menu.focus_handle(cx), cx);

        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu
                        .menu
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                }) {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );
        self.context_menu = Some(GitGraphContextMenu {
            menu: context_menu,
            position,
            target_entry_index,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn toggle_column_visibility(&mut self, col_idx: usize, cx: &mut Context<Self>) {
        if let Some(slot) = self.column_visibility.as_mut_slice().get_mut(col_idx) {
            *slot = !*slot;
            // Column visibility is persisted per item, so schedule a workspace serialization.
            cx.emit(ItemEvent::Edit);
        }
    }

    fn deploy_header_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_path_history = matches!(self.log_source, LogSource::Path(_));
        let columns: &[&str] = if is_path_history {
            &[n!("Description"), n!("Date"), n!("Author"), n!("Commit")]
        } else {
            &[
                n!("Graph"),
                n!("Description"),
                n!("Date"),
                n!("Author"),
                n!("Commit"),
            ]
        };

        let filter = self.column_visibility.clone();
        let visible_count = filter
            .as_slice()
            .iter()
            .filter(|filtered| !**filtered)
            .count();

        let focus_handle = self.focus_handle.clone();
        let git_graph = cx.entity();
        let context_menu = ContextMenu::build(window, cx, |mut context_menu, _window, _cx| {
            context_menu = context_menu.context(focus_handle).header(t!("Columns"));
            for (col_idx, label) in columns.iter().enumerate() {
                let is_visible = !filter.get(col_idx).copied().unwrap_or(false);
                // Disable hiding the last remaining visible column.
                let can_toggle = !is_visible || visible_count > 1;
                let git_graph = git_graph.clone();
                context_menu = context_menu.toggleable_entry_disabled_when(
                    i18n::translate(label),
                    is_visible,
                    !can_toggle,
                    IconPosition::End,
                    None,
                    move |_window, cx| {
                        git_graph.update(cx, |this, cx| {
                            this.toggle_column_visibility(col_idx, cx);
                            cx.notify();
                        });
                    },
                );
            }
            context_menu
        });

        self.set_context_menu(context_menu, position, None, window, cx);
    }

    fn render_search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let color = cx.theme().colors();
        let query_focus_handle = self
            .search_state
            .editor
            .focus_handle(cx)
            .tab_index(1)
            .tab_stop(true);

        h_flex()
            .key_context("GitGraphSearchBar")
            .tab_index(1)
            .tab_group()
            .tab_stop(false)
            .w_full()
            .p_1p5()
            .gap_1p5()
            .border_b_1()
            .border_color(color.border_variant)
            .child(
                h_flex()
                    .h_8()
                    .flex_1()
                    .min_w_0()
                    .px_1p5()
                    .gap_1()
                    .track_focus(&query_focus_handle)
                    .border_1()
                    .border_color(color.border_variant)
                    .rounded_md()
                    .bg(color.toolbar_background)
                    .on_action(cx.listener(Self::confirm_search))
                    .child(self.search_state.editor.clone())
                    .child({
                        let focus_handle = query_focus_handle.clone();
                        IconButton::new("git-graph-search-case-sensitive", IconName::CaseSensitive)
                            .shape(ui::IconButtonShape::Square)
                            .toggle_state(self.search_state.case_sensitive)
                            .on_click({
                                let focus_handle = query_focus_handle.clone();
                                move |_, window, cx| {
                                    if !focus_handle.is_focused(window) {
                                        window.focus(&focus_handle, cx);
                                    }
                                    window.dispatch_action(ToggleCaseSensitive.boxed_clone(), cx);
                                }
                            })
                            .tooltip(move |_window, cx| {
                                Tooltip::for_action_in(
                                    t!("Match Case Sensitivity"),
                                    &ToggleCaseSensitive,
                                    &focus_handle,
                                    cx,
                                )
                            })
                    }),
            )
            .child(
                h_flex()
                    .min_w_64()
                    .gap_1()
                    .child({
                        let focus_handle = self.focus_handle.clone();
                        IconButton::new("git-graph-search-prev", IconName::ChevronLeft)
                            .shape(ui::IconButtonShape::Square)
                            .icon_size(IconSize::Small)
                            .tooltip(move |_, cx| {
                                Tooltip::for_action_in(
                                    t!("Select Previous Match"),
                                    &SelectPreviousMatch,
                                    &focus_handle,
                                    cx,
                                )
                            })
                            .map(|this| {
                                if self.search_state.matches.is_empty() {
                                    this.disabled(true)
                                } else {
                                    this.disabled(false).on_click(cx.listener(|this, _, _, cx| {
                                        this.select_previous_match(cx);
                                    }))
                                }
                            })
                    })
                    .child({
                        let focus_handle = self.focus_handle.clone();
                        IconButton::new("git-graph-search-next", IconName::ChevronRight)
                            .shape(ui::IconButtonShape::Square)
                            .icon_size(IconSize::Small)
                            .tooltip(move |_, cx| {
                                Tooltip::for_action_in(
                                    t!("Select Next Match"),
                                    &SelectNextMatch,
                                    &focus_handle,
                                    cx,
                                )
                            })
                            .map(|this| {
                                if self.search_state.matches.is_empty() {
                                    this.disabled(true)
                                } else {
                                    this.disabled(false).on_click(cx.listener(|this, _, _, cx| {
                                        this.select_next_match(cx);
                                    }))
                                }
                            })
                    })
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Label::new(format!(
                                    "{}/{}",
                                    self.search_state
                                        .selected_index
                                        .map(|index| index + 1)
                                        .unwrap_or(0),
                                    self.search_state.matches.len()
                                ))
                                .size(LabelSize::Small)
                                .when(self.search_state.matches.is_empty(), |this| {
                                    this.color(Color::Disabled)
                                }),
                            )
                            .when(
                                matches!(
                                    &self.search_state.state,
                                    QueryState::Confirmed((_, task)) if !task.is_ready()
                                ),
                                |this| {
                                    this.child(
                                        Icon::new(IconName::ArrowCircle)
                                            .color(Color::Accent)
                                            .size(IconSize::Small)
                                            .with_rotate_animation(2)
                                            .into_any_element(),
                                    )
                                },
                            ),
                    ),
            )
            .when(!matches!(self.log_source, LogSource::Path(_)), |this| {
                this.child(self.render_navigation_buttons())
            })
    }

    fn render_navigation_buttons(&self) -> impl IntoElement {
        let focus_handle = self.focus_handle.clone();
        let navigation_button = |id: &'static str,
                                 icon: IconName,
                                 direction: Option<IconName>,
                                 title: SharedString,
                                 description: SharedString,
                                 action: Box<dyn Action>| {
            ButtonLike::new(id)
                .child(
                    h_flex()
                        .gap_0p5()
                        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                        .when_some(direction, |this, direction| {
                            this.child(
                                Icon::new(direction)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        }),
                )
                .tooltip({
                    let action = action.boxed_clone();
                    let focus_handle = focus_handle.clone();
                    move |_, cx| {
                        Tooltip::with_meta_in(
                            title.clone(),
                            Some(action.as_ref()),
                            description.clone(),
                            &focus_handle,
                            cx,
                        )
                    }
                })
                .on_click({
                    let focus_handle = focus_handle.clone();
                    move |_, window, cx| {
                        // Dispatched on the graph itself, since clicking a button doesn't move focus into it.
                        focus_handle.dispatch_action(action.as_ref(), window, cx);
                    }
                })
        };

        h_flex()
            .gap_1()
            .child(Divider::vertical())
            .child(navigation_button(
                "git-graph-go-to-current-commit",
                IconName::Crosshair,
                None,
                t!("Go to Current Commit"),
                t!("Scroll to the checked out commit"),
                GoToCurrentCommit.boxed_clone(),
            ))
            .child(Divider::vertical())
            .child(navigation_button(
                "git-graph-go-to-newer-commit",
                IconName::GitCommit,
                Some(IconName::ArrowUp),
                t!("Go to Newer Commit"),
                t!("On the branch of the selected commit, or of the current commit if none is selected"),
                GoToNewerCommit.boxed_clone(),
            ))
            .child(navigation_button(
                "git-graph-go-to-older-commit",
                IconName::GitCommit,
                Some(IconName::ArrowDown),
                t!("Go to Older Commit"),
                t!("The parent, on the branch of the selected commit, or of the current commit if none is selected"),
                GoToOlderCommit.boxed_clone(),
            ))
            .child(Divider::vertical())
            .child(navigation_button(
                "git-graph-go-to-newer-fork-point",
                IconName::GitBranch,
                Some(IconName::ArrowUp),
                t!("Go to Newer Fork Point"),
                t!("The next fork point of the current branch that is closer to the current commit"),
                GoToNewerForkPoint.boxed_clone(),
            ))
            .child(navigation_button(
                "git-graph-go-to-older-fork-point",
                IconName::GitBranch,
                Some(IconName::ArrowDown),
                t!("Go to Older Fork Point"),
                t!("The next older fork point of the current branch. The first press goes to the fork point closest to the current commit"),
                GoToOlderForkPoint.boxed_clone(),
            ))
    }

    fn open_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.get_repository(cx) else {
            return;
        };
        let working_directory = repository.read(cx).work_directory_abs_path.to_path_buf();
        self.focus_handle.dispatch_action(
            &workspace::OpenTerminal {
                working_directory,
                local: false,
            },
            window,
            cx,
        );
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let graph = cx.weak_entity();
        let repository_name = self
            .get_repository(cx)
            .map(|repository| repository.read(cx).display_name())
            .unwrap_or_default();
        let selection_label = |selected: &BTreeSet<SharedString>| match selected.len() {
            0 => t!("All"),
            1 => selected.iter().next().cloned().unwrap_or_default(),
            count => t!("{count} selected", count = count),
        };
        let dropdown_trigger = |id: &'static str, label: SharedString| {
            Button::new(id, label)
                .label_size(LabelSize::Small)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
        };
        let icon_button = |id: &'static str, icon: IconName, tooltip: SharedString| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(tooltip))
        };

        let repository_menu = PopoverMenu::new("git-graph-repository-menu")
            .trigger(dropdown_trigger(
                "git-graph-repository-trigger",
                t!("Repository: {name}", name = repository_name),
            ))
            .menu({
                let graph = graph.clone();
                move |window, cx| {
                    let graph = graph.upgrade()?;
                    let (mut repositories, current) = graph.read_with(cx, |graph, cx| {
                        let repositories = graph
                            .git_store
                            .read(cx)
                            .repositories()
                            .iter()
                            .map(|(id, repository)| (*id, repository.read(cx).display_name()))
                            .collect::<Vec<_>>();
                        (repositories, graph.repo_id)
                    });
                    repositories.sort_by(|(_, left), (_, right)| left.cmp(right));
                    let graph = graph.downgrade();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        for (id, name) in repositories {
                            let graph = graph.clone();
                            menu = menu.toggleable_entry(
                                name,
                                id == current,
                                IconPosition::Start,
                                None,
                                move |_, cx| {
                                    graph
                                        .update(cx, |graph, cx| graph.set_repo_id(id, cx))
                                        .log_err();
                                },
                            );
                        }
                        menu
                    }))
                }
            })
            .anchor(Anchor::TopLeft);

        let branches_menu = PopoverMenu::new("git-graph-branches-menu")
            .trigger(dropdown_trigger(
                "git-graph-branches-trigger",
                t!(
                    "Branches: {branches}",
                    branches = selection_label(&self.filter.branches)
                ),
            ))
            .menu({
                let graph = graph.clone();
                move |window, cx| {
                    let graph = graph.clone();
                    // Stays open, so several branches can be picked in a row.
                    Some(ContextMenu::build_persistent(
                        window,
                        cx,
                        move |mut menu, _, cx| {
                            let Some(graph_entity) = graph.upgrade() else {
                                return menu;
                            };
                            let (selected, (local, remote), hide_remote) = {
                                let graph = graph_entity.read(cx);
                                (
                                    graph.filter.branches.clone(),
                                    graph.branch_names(cx),
                                    graph.view_options.hide_remote_branches,
                                )
                            };
                            menu = menu.toggleable_entry(
                                t!("Show All"),
                                selected.is_empty(),
                                IconPosition::Start,
                                None,
                                {
                                    let graph = graph.clone();
                                    move |_, cx| {
                                        graph
                                            .update(cx, |graph, cx| graph.show_all_branches(cx))
                                            .log_err();
                                    }
                                },
                            );
                            let remote = if hide_remote { Vec::new() } else { remote };
                            for (title, names) in [(t!("Local"), local), (t!("Remote"), remote)] {
                                if names.is_empty() {
                                    continue;
                                }
                                menu = menu.separator().header(title);
                                for name in names {
                                    let is_selected = selected.contains(&name);
                                    let graph = graph.clone();
                                    menu = menu.toggleable_entry(
                                        name.clone(),
                                        is_selected,
                                        IconPosition::Start,
                                        None,
                                        move |_, cx| {
                                            graph
                                                .update(cx, |graph, cx| {
                                                    graph.toggle_branch_filter(name.clone(), cx)
                                                })
                                                .log_err();
                                        },
                                    );
                                }
                            }
                            menu
                        },
                    ))
                }
            })
            .anchor(Anchor::TopLeft);

        let authors_menu = PopoverMenu::new("git-graph-authors-menu")
            .trigger(dropdown_trigger(
                "git-graph-authors-trigger",
                t!(
                    "Authors: {authors}",
                    authors = selection_label(&self.filter.authors)
                ),
            ))
            .menu({
                let graph = graph.clone();
                move |window, cx| {
                    let graph_entity = graph.upgrade()?;
                    graph_entity.update(cx, |graph, cx| graph.ensure_authors_loaded(cx));
                    let graph = graph.clone();
                    Some(ContextMenu::build_persistent(
                        window,
                        cx,
                        move |mut menu, _, cx| {
                            let Some(graph_entity) = graph.upgrade() else {
                                return menu;
                            };
                            let (selected, names, is_loaded, error) = {
                                let graph = graph_entity.read(cx);
                                (
                                    graph.filter.authors.clone(),
                                    graph.author_names.clone(),
                                    graph.commit_authors.is_some(),
                                    graph.authors_error.clone(),
                                )
                            };
                            menu = menu.toggleable_entry(
                                t!("Show All"),
                                selected.is_empty(),
                                IconPosition::Start,
                                None,
                                {
                                    let graph = graph.clone();
                                    move |_, cx| {
                                        graph
                                            .update(cx, |graph, cx| graph.show_all_authors(cx))
                                            .log_err();
                                    }
                                },
                            );
                            menu = menu.separator();
                            if let Some(error) = error {
                                return menu.label(error);
                            }
                            if !is_loaded {
                                return menu.label(t!(
                                    "Loading the authors… Open this menu again in a moment."
                                ));
                            }
                            for name in names {
                                let is_selected = selected.contains(&name);
                                let graph = graph.clone();
                                menu = menu.toggleable_entry(
                                    name.clone(),
                                    is_selected,
                                    IconPosition::Start,
                                    None,
                                    move |_, cx| {
                                        graph
                                            .update(cx, |graph, cx| {
                                                graph.toggle_author_filter(name.clone(), cx)
                                            })
                                            .log_err();
                                    },
                                );
                            }
                            menu
                        },
                    ))
                }
            })
            .anchor(Anchor::TopLeft);

        h_flex()
            .w_full()
            .px_1p5()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(repository_menu)
            .child(branches_menu)
            .child(authors_menu)
            .child(
                Checkbox::new(
                    "git-graph-show-remote-branches",
                    ToggleState::from(!self.view_options.hide_remote_branches),
                )
                .label(t!("Show Remote Branches"))
                .label_size(LabelSize::Small)
                .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                    this.set_hide_remote_branches(!state.selected(), cx);
                })),
            )
            .child(div().flex_1())
            .child(
                h_flex()
                    .gap_0p5()
                    .child(
                        icon_button(
                            "git-graph-open-terminal",
                            IconName::Terminal,
                            t!("Open a Terminal in This Repository"),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_terminal(window, cx);
                        })),
                    )
                    .child(
                        icon_button(
                            "git-graph-fetch",
                            IconName::CloudDownload,
                            t!("Fetch from All Remotes"),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(actions) = this.graph_actions(cx) {
                                actions.fetch_all(window, cx);
                            }
                        })),
                    )
                    .child(
                        icon_button("git-graph-refresh", IconName::RotateCw, t!("Refresh"))
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    )
                    .child(
                        icon_button(
                            "git-graph-repository-settings",
                            IconName::Settings,
                            t!("Repository Settings"),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(actions) = this.graph_actions(cx) {
                                open_repository_settings(actions, window, cx);
                            }
                        })),
                    ),
            )
    }

    fn render_loading_spinner(&self, cx: &App) -> AnyElement {
        let rems = TextSize::Large.rems(cx);
        Icon::new(IconName::LoadCircle)
            .size(IconSize::Custom(rems))
            .color(Color::Accent)
            .with_rotate_animation(3)
            .into_any_element()
    }

    fn render_commit_detail_panel(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(selected_idx) = self.selected_entry_idx else {
            return Empty.into_any_element();
        };

        let Some(commit_entry) = self.graph_data.commits.get(selected_idx) else {
            return Empty.into_any_element();
        };

        let Some(repository) = self.get_repository(cx) else {
            return Empty.into_any_element();
        };

        let data = repository.update(cx, |repository, cx| {
            repository
                .fetch_commit_data(commit_entry.data.sha, false, cx)
                .clone()
        });

        let full_sha: SharedString = commit_entry.data.sha.to_string().into();
        let ref_names = commit_entry.data.ref_names.clone();

        let head_branch_name: Option<SharedString> = repository
            .read(cx)
            .snapshot()
            .branch
            .as_ref()
            .map(|branch| SharedString::from(branch.name().to_string()));

        let accent_colors = cx.theme().accents();
        let accent_color = accent_colors
            .0
            .get(commit_entry.color_idx)
            .copied()
            .unwrap_or_else(|| accent_colors.0.first().copied().unwrap_or_default());

        let (author_name, author_email, commit_timestamp) = match &data {
            CommitDataState::Loaded(data) => (
                data.author_name.clone(),
                data.author_email.clone(),
                Some(data.commit_timestamp),
            ),
            CommitDataState::Loading(_) => (t!("Loading…"), "".into(), None),
        };

        let date_format = ProjectSettings::get_global(cx).git.graph_date_format;
        let date_string = commit_timestamp
            .map(|timestamp| format_timestamp(timestamp, date_format))
            .unwrap_or_default();

        let remote = repository.update(cx, |repo, cx| {
            let remote_url = repo.default_remote_url()?;
            let provider_registry = GitHostingProviderRegistry::default_global(cx);
            let (provider, parsed) = parse_git_remote_url(provider_registry, &remote_url)?;
            Some(GitRemote {
                host: provider,
                owner: parsed.owner.into(),
                repo: parsed.repo.into(),
            })
        });

        let avatar = {
            let author_email_for_avatar = if author_email.is_empty() {
                None
            } else {
                Some(author_email.clone())
            };

            CommitAvatar::new(&full_sha, author_email_for_avatar, remote.as_ref())
                .size(px(32.))
                .render(window, cx)
        };

        let changed_files_count = self
            .selected_commit_diff
            .as_ref()
            .map(|diff| diff.files.len())
            .unwrap_or(0);

        let (total_lines_added, total_lines_removed) =
            self.selected_commit_diff_stats.unwrap_or((0, 0));

        let changed_file_entries: Vec<ChangedFileEntry> = self
            .selected_commit_diff
            .as_ref()
            .map(|diff| {
                let mut files = diff.files.iter().collect::<Vec<_>>();
                if !self.changed_files_view_mode.is_tree() {
                    files.sort_by_key(|file| file.status());
                }
                files
                    .into_iter()
                    .map(|file| {
                        ChangedFileEntry::from_commit_file(
                            file,
                            &self.selected_commit_line_counts,
                            cx,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let changed_file_entries = Rc::new(changed_file_entries);
        let tree_entries: Rc<Vec<ChangedFileTreeEntry>> = if self.changed_files_view_mode.is_tree()
        {
            Rc::new(build_changed_file_tree_entries(
                changed_file_entries.as_ref().clone(),
                &self.changed_files_expanded_dirs,
            ))
        } else {
            Rc::default()
        };

        let is_tree_view = self.changed_files_view_mode.is_tree();
        let view_toggle = IconButton::new("toggle-changed-files-view", IconName::ListTree)
            .icon_size(IconSize::Small)
            .toggle_state(self.changed_files_view_mode.is_tree())
            .tooltip({
                let tooltip = if is_tree_view {
                    t!("Show Flat View")
                } else {
                    t!("Show Tree View")
                };
                move |_, cx| Tooltip::for_action(tooltip.clone(), &ToggleChangedFilesView, cx)
            })
            .on_click(cx.listener(|this, _, _window, cx| {
                this.changed_files_view_mode = this.changed_files_view_mode.toggled();
                this.changed_files_scroll_handle
                    .scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }));

        v_flex()
            .min_w(px(300.))
            .h_full()
            .bg(cx.theme().colors().editor_background)
            .flex_basis(DefiniteLength::Fraction(
                self.commit_details_split_state.read(cx).right_ratio(),
            ))
            .child(
                v_flex()
                    .relative()
                    .w_full()
                    .p_2()
                    .gap_2()
                    .child(
                        div().absolute().top_2().right_2().child(
                            IconButton::new("close-detail", IconName::Close)
                                .icon_size(IconSize::Small)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.selected_entry_idx = None;
                                    this.selected_commit_diff = None;
                                    this.selected_commit_diff_stats = None;
                                    this.selected_commit_line_counts = Rc::default();
                                    this.selected_commit_message = None;
                                    this._selected_commit_message_task = None;
                                    this.changed_files_expanded_dirs.clear();
                                    this._commit_diff_task = None;
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(
                        v_flex()
                            .py_1()
                            .w_full()
                            .items_center()
                            .child(avatar)
                            .child(Label::new(author_name).mt_1p5())
                            .child(
                                Label::new(date_string)
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                            ),
                    )
                    .children((!ref_names.is_empty()).then(|| {
                        h_flex().gap_1().flex_wrap().justify_center().children(
                            ref_names.iter().map(|name| {
                                let is_head = Self::is_head_ref(name.as_ref(), &head_branch_name);
                                self.render_ref_chip(name, accent_color, is_head, selected_idx, cx)
                            }),
                        )
                    }))
                    .child(
                        v_flex()
                            .ml_neg_1()
                            .gap_1p5()
                            .when(!author_email.is_empty(), |this| {
                                let copied_state: Entity<CopiedState> = window.use_keyed_state(
                                    "author-email-copy",
                                    cx,
                                    CopiedState::new,
                                );
                                let is_copied = copied_state.read(cx).is_copied();

                                let (icon, icon_color, tooltip_label) = if is_copied {
                                    (IconName::Check, Color::Success, t!("Email Copied!"))
                                } else {
                                    (IconName::Envelope, Color::Muted, t!("Copy Email"))
                                };

                                let copy_email = author_email.clone();
                                let author_email_for_tooltip = author_email.clone();

                                this.child(
                                    Button::new("author-email-copy", author_email.clone())
                                        .start_icon(
                                            Icon::new(icon).size(IconSize::Small).color(icon_color),
                                        )
                                        .label_size(LabelSize::Small)
                                        .truncate(true)
                                        .color(Color::Muted)
                                        .tooltip(move |_, cx| {
                                            Tooltip::with_meta(
                                                tooltip_label.clone(),
                                                None,
                                                author_email_for_tooltip.clone(),
                                                cx,
                                            )
                                        })
                                        .on_click(move |_, _, cx| {
                                            copied_state.update(cx, |state, _cx| {
                                                state.mark_copied();
                                            });
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_email.to_string(),
                                            ));
                                            let state_id = copied_state.entity_id();
                                            cx.spawn(async move |cx| {
                                                cx.background_executor()
                                                    .timer(COPIED_STATE_DURATION)
                                                    .await;
                                                cx.update(|cx| {
                                                    cx.notify(state_id);
                                                })
                                            })
                                            .detach();
                                        }),
                                )
                            })
                            .child({
                                let copy_sha = full_sha.clone();
                                let copied_state: Entity<CopiedState> =
                                    window.use_keyed_state("sha-copy", cx, CopiedState::new);
                                let is_copied = copied_state.read(cx).is_copied();

                                let (icon, icon_color, tooltip_label) = if is_copied {
                                    (IconName::Check, Color::Success, t!("Commit SHA Copied!"))
                                } else {
                                    (IconName::Hash, Color::Muted, t!("Copy Commit SHA"))
                                };

                                Button::new("sha-button", &full_sha)
                                    .start_icon(
                                        Icon::new(icon).size(IconSize::Small).color(icon_color),
                                    )
                                    .label_size(LabelSize::Small)
                                    .truncate(true)
                                    .color(Color::Muted)
                                    .tooltip({
                                        let full_sha = full_sha.clone();
                                        move |_, cx| {
                                            Tooltip::with_meta(
                                                tooltip_label.clone(),
                                                None,
                                                full_sha.clone(),
                                                cx,
                                            )
                                        }
                                    })
                                    .on_click(move |_, _, cx| {
                                        copied_state.update(cx, |state, _cx| {
                                            state.mark_copied();
                                        });
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_sha.to_string(),
                                        ));
                                        let state_id = copied_state.entity_id();
                                        cx.spawn(async move |cx| {
                                            cx.background_executor()
                                                .timer(COPIED_STATE_DURATION)
                                                .await;
                                            cx.update(|cx| {
                                                cx.notify(state_id);
                                            })
                                        })
                                        .detach();
                                    })
                            })
                            .when_some(remote.clone(), |this, remote| {
                                let provider_name = remote.host.name();
                                let icon = ui::git_hosting_provider_icon(provider_name.as_str());
                                let parsed_remote = ParsedGitRemote {
                                    owner: remote.owner.as_ref().into(),
                                    repo: remote.repo.as_ref().into(),
                                };
                                let params = BuildCommitPermalinkParams {
                                    sha: full_sha.as_ref(),
                                };
                                let url = remote
                                    .host
                                    .build_commit_permalink(&parsed_remote, params)
                                    .to_string();

                                this.child(
                                    Button::new(
                                        "view-on-provider",
                                        t!("View on {provider}", provider = provider_name),
                                    )
                                    .start_icon(
                                        Icon::new(icon).size(IconSize::Small).color(Color::Muted),
                                    )
                                    .label_size(LabelSize::Small)
                                    .truncate(true)
                                    .color(Color::Muted)
                                    .on_click(
                                        move |_, _, cx| {
                                            cx.open_url(&url);
                                        },
                                    ),
                                )
                            }),
                    ),
            )
            .child(Divider::horizontal())
            .child(self.render_commit_message(window, cx))
            .child(Divider::horizontal())
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .p_2()
                            .pr_3()
                            .pb_1()
                            .gap_1()
                            .w_full()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Label::new(if changed_files_count == 1 {
                                            t!("1 Changed File")
                                        } else {
                                            t!("{count} Changed Files", count = changed_files_count)
                                        })
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                    )
                                    .child(Divider::vertical())
                                    .child(view_toggle),
                            )
                            .child(DiffStat::new(
                                "commit-diff-stat",
                                total_lines_added,
                                total_lines_removed,
                            )),
                    )
                    .child(
                        div()
                            .id("changed-files-container")
                            .flex_1()
                            .min_h_0()
                            .child({
                                let flat_entries = changed_file_entries;

                                let entry_count = if is_tree_view {
                                    tree_entries.len()
                                } else {
                                    flat_entries.len()
                                };
                                let commit_sha = full_sha.clone();
                                let repository = repository.downgrade();
                                let workspace = self.workspace.clone();
                                let git_graph = cx.weak_entity();
                                let indent_tree_entries = tree_entries.clone();

                                uniform_list(
                                    "changed-files-list",
                                    entry_count,
                                    move |range, _window, cx| {
                                        range
                                            .map(|ix| {
                                                if is_tree_view {
                                                    match &tree_entries[ix] {
                                                        ChangedFileTreeEntry::Directory(entry) => {
                                                            entry.render(ix, git_graph.clone(), cx)
                                                        }
                                                        ChangedFileTreeEntry::File(entry) => {
                                                            entry.entry.render(
                                                                ix,
                                                                entry.depth,
                                                                None,
                                                                commit_sha.clone(),
                                                                repository.clone(),
                                                                workspace.clone(),
                                                                cx,
                                                            )
                                                        }
                                                    }
                                                } else {
                                                    let directory_label = (!flat_entries[ix]
                                                        .dir_path
                                                        .is_empty())
                                                    .then(|| flat_entries[ix].dir_path.clone());
                                                    flat_entries[ix].render(
                                                        ix,
                                                        0,
                                                        directory_label,
                                                        commit_sha.clone(),
                                                        repository.clone(),
                                                        workspace.clone(),
                                                        cx,
                                                    )
                                                }
                                            })
                                            .collect()
                                    },
                                )
                                .when(is_tree_view, |list| {
                                    list.with_decoration(
                                        ui::indent_guides(
                                            px(TREE_INDENT),
                                            IndentGuideColors::panel(cx),
                                        )
                                        .with_left_offset(
                                            ui::LIST_ITEM_INDENT_GUIDE_LEFT_OFFSET - px(2.),
                                        )
                                        .with_compute_indents_fn(
                                            cx.entity(),
                                            move |_, range, _window, _cx| {
                                                range
                                                    .map(|ix| match indent_tree_entries.get(ix) {
                                                        Some(ChangedFileTreeEntry::Directory(
                                                            entry,
                                                        )) => entry.depth,
                                                        Some(ChangedFileTreeEntry::File(entry)) => {
                                                            entry.depth
                                                        }
                                                        None => 0,
                                                    })
                                                    .collect()
                                            },
                                        ),
                                    )
                                })
                                .size_full()
                                .track_scroll(&self.changed_files_scroll_handle)
                            })
                            .vertical_scrollbar_for(&self.changed_files_scroll_handle, window, cx),
                    ),
            )
            .child(Divider::horizontal())
            .child(
                h_flex().p_1p5().w_full().child(
                    Button::new("view-commit", t!("View Commit"))
                        .full_width()
                        .start_icon(
                            Icon::new(IconName::GitCommit)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .style(ButtonStyle::OutlinedGhost)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_selected_commit_view(window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_graph_canvas(&self, window: &Window, cx: &mut Context<GitGraph>) -> impl IntoElement {
        let row_height = Self::row_height(window, cx);
        let visible_row_count = self.visible_row_count(window, cx);
        let table_state = self.table_interaction_state.read(cx);
        let viewport_height = table_state
            .scroll_handle
            .0
            .borrow()
            .last_item_size
            .map(|size| size.item.height)
            .unwrap_or(window.viewport_size().height);
        let loaded_commit_count = self.graph_data.commits.len();

        let content_height = row_height * loaded_commit_count;
        let max_scroll = (content_height - viewport_height).max(px(0.));
        let scroll_offset_y = (-table_state.scroll_offset().y).clamp(px(0.), max_scroll);

        let first_visible_row = (scroll_offset_y / row_height).floor() as usize;
        let vertical_scroll_offset = scroll_offset_y - (first_visible_row as f32 * row_height);

        let graph_viewport_width = self.graph_viewport_width(window, cx);
        let graph_width = if self.graph_canvas_content_width() > graph_viewport_width {
            self.graph_canvas_content_width()
        } else {
            graph_viewport_width
        };
        let last_visible_row = first_visible_row + visible_row_count + 1;

        let viewport_range = first_visible_row.min(loaded_commit_count.saturating_sub(1))
            ..(last_visible_row).min(loaded_commit_count);
        let rows = self.graph_data.commits[viewport_range.clone()].to_vec();
        let commit_lines: Vec<_> = self
            .graph_data
            .lines
            .iter()
            .filter(|line| {
                line.full_interval.start <= viewport_range.end
                    && line.full_interval.end >= viewport_range.start
            })
            .cloned()
            .collect();

        let hovered_entry_idx = self.hovered_entry_idx;
        let selected_entry_idx = self.selected_entry_idx;
        let context_menu_target_index = self
            .context_menu
            .as_ref()
            .and_then(|menu| menu.target_entry_index);
        let is_focused = self.focus_handle.is_focused(window);
        let graph_canvas_bounds = self.graph_canvas_bounds.clone();
        let focused_branch = self
            .focused_branch
            .as_ref()
            .map(|branch| branch.first_parents.clone());
        let focused_commit = self.focused_commit;
        let flash = self.flash_strength();
        let stash_oids = self
            .stashes
            .iter()
            .map(|stash| stash.oid)
            .collect::<HashSet<_>>();

        gpui::canvas(
            move |_bounds, _window, _cx| {},
            move |bounds: Bounds<Pixels>, _: (), window: &mut Window, cx: &mut App| {
                graph_canvas_bounds.set(Some(bounds));

                window.paint_layer(bounds, |window| {
                    let accent_colors = cx.theme().accents();

                    let hover_bg = cx.theme().colors().element_hover.opacity(0.6);
                    let selected_bg = if is_focused {
                        cx.theme().colors().element_selected
                    } else {
                        cx.theme().colors().element_hover
                    };

                    for visible_row_idx in 0..rows.len() {
                        let absolute_row_idx = first_visible_row + visible_row_idx;
                        let is_hovered = hovered_entry_idx == Some(absolute_row_idx);
                        let is_selected = selected_entry_idx == Some(absolute_row_idx);
                        let is_context_menu_target =
                            context_menu_target_index == Some(absolute_row_idx);

                        if is_hovered || is_selected || is_context_menu_target {
                            let row_y = bounds.origin.y + visible_row_idx as f32 * row_height
                                - vertical_scroll_offset;

                            let row_bounds = Bounds::new(
                                point(bounds.origin.x, row_y),
                                gpui::Size {
                                    width: bounds.size.width,
                                    height: row_height,
                                },
                            );

                            let bg_color = if is_selected || is_context_menu_target {
                                selected_bg
                            } else {
                                hover_bg
                            };
                            window.paint_quad(gpui::fill(row_bounds, bg_color));
                        }
                    }

                    let flash_color = cx.theme().colors().text_accent;
                    let focus_border_color = cx.theme().colors().border_focused;
                    for (row_idx, row) in rows.iter().enumerate() {
                        let flash_strength = flash
                            .filter(|(sha, _)| *sha == row.data.sha)
                            .map(|(_, strength)| strength);
                        let is_focused_commit = focused_commit == Some(row.data.sha);
                        if flash_strength.is_none() && !is_focused_commit {
                            continue;
                        }
                        let row_y =
                            bounds.origin.y + row_idx as f32 * row_height - vertical_scroll_offset;
                        if let Some(strength) = flash_strength {
                            window.paint_quad(gpui::fill(
                                Bounds::new(
                                    point(bounds.origin.x, row_y),
                                    gpui::size(bounds.size.width, row_height),
                                ),
                                flash_color.opacity(0.35 * strength),
                            ));
                        }
                        if is_focused_commit {
                            // The table draws the rest of the outline, so the whole row reads as one box.
                            let border = px(1.);
                            for edge in [
                                Bounds::new(
                                    point(bounds.origin.x, row_y),
                                    gpui::size(bounds.size.width, border),
                                ),
                                Bounds::new(
                                    point(bounds.origin.x, row_y + row_height - border),
                                    gpui::size(bounds.size.width, border),
                                ),
                                Bounds::new(
                                    point(bounds.origin.x, row_y),
                                    gpui::size(border, row_height),
                                ),
                            ] {
                                window.paint_quad(gpui::fill(edge, focus_border_color));
                            }
                        }
                    }

                    for (row_idx, row) in rows.into_iter().enumerate() {
                        let row_color = accent_colors.color_for_index(row.color_idx as u32);
                        let row_y_center =
                            bounds.origin.y + row_idx as f32 * row_height + row_height / 2.0
                                - vertical_scroll_offset;

                        let commit_x = lane_center_x(bounds, row.lane as f32);
                        let radius = if focused_branch
                            .as_ref()
                            .is_some_and(|branch| branch.contains_key(&row.data.sha))
                        {
                            FOCUSED_BRANCH_COMMIT_CIRCLE_RADIUS
                        } else {
                            COMMIT_CIRCLE_RADIUS
                        };

                        if row.data.sha.is_zero() {
                            draw_commit_ring(commit_x, row_y_center, radius, row_color, window);
                        } else if stash_oids.contains(&row.data.sha) {
                            draw_stash_marker(commit_x, row_y_center, radius, row_color, window);
                        } else {
                            draw_commit_circle(commit_x, row_y_center, radius, row_color, window);
                            if Self::is_head_commit(&row.data) {
                                draw_commit_ring(
                                    commit_x,
                                    row_y_center,
                                    radius + HEAD_RING_GAP,
                                    row_color,
                                    window,
                                );
                            }
                        }
                    }

                    paint_commit_lines(
                        bounds,
                        commit_lines.iter().map(|line| {
                            let color = accent_colors.color_for_index(line.color_idx as u32);
                            let on_focused_branch = focused_branch.as_ref().is_some_and(|branch| {
                                branch.get(&line.child) == Some(&Some(line.parent))
                            });
                            if on_focused_branch {
                                (
                                    line.as_ref(),
                                    FOCUSED_BRANCH_LINE_LAYER + line.color_idx,
                                    color,
                                    FOCUSED_BRANCH_LINE_WIDTH,
                                )
                            } else {
                                (line.as_ref(), line.color_idx, color, LINE_WIDTH)
                            }
                        }),
                        first_visible_row,
                        row_height,
                        vertical_scroll_offset,
                        LANE_WIDTH,
                        window,
                    );
                })
            },
        )
        .w(graph_width)
        .h_full()
    }

    fn row_at_position(
        &self,
        position_y: Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<usize> {
        let canvas_bounds = self.graph_canvas_bounds.get()?;
        let table_state = self.table_interaction_state.read(cx);
        let scroll_offset_y = -table_state.scroll_offset().y;

        let local_y = position_y - canvas_bounds.origin.y;

        if local_y >= px(0.) && local_y < canvas_bounds.size.height {
            let absolute_y = local_y + scroll_offset_y;
            let row_height = Self::row_height(window, cx);
            let absolute_row = (absolute_y / row_height).floor() as usize;

            if absolute_row < self.graph_data.commits.len() {
                return Some(absolute_row);
            }
        }

        None
    }

    fn handle_graph_mouse_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_at_position(event.position.y, window, cx) {
            if self.hovered_entry_idx != Some(row) {
                self.hovered_entry_idx = Some(row);
                cx.notify();
            }
        } else if self.hovered_entry_idx.is_some() {
            self.hovered_entry_idx = None;
            cx.notify();
        }
    }

    fn handle_entry_click(
        &mut self,
        entry_idx: usize,
        event: &ClickEvent,
        scroll_strategy: ScrollStrategy,
        focus_handle: Option<&FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Right-clicks open the context menu, not the details panel.
        if event.is_right_click() {
            return;
        }

        if let Some(focus_handle) = focus_handle {
            focus_handle.focus(window, cx);
        }

        if matches!(self.row_kind(entry_idx), RowKind::UncommittedChanges) {
            self.focus_handle
                .dispatch_action(&wu_actions::git::ViewUncommittedChanges, window, cx);
            return;
        }

        self.select_entry(entry_idx, scroll_strategy, cx);

        if event.click_count() >= 2 {
            self.open_commit_view(entry_idx, window, cx);
        }
    }

    fn handle_graph_click(
        &mut self,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_at_position(event.position().y, window, cx) {
            self.handle_entry_click(row, event, ScrollStrategy::Nearest, None, window, cx);
        }
    }

    fn handle_entry_secondary_mouse_down(
        &mut self,
        entry_idx: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.deploy_entry_context_menu(event.position, entry_idx, None, window, cx);
        cx.stop_propagation();
    }

    fn handle_graph_secondary_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.row_at_position(event.position.y, window, cx) else {
            return;
        };

        self.handle_entry_secondary_mouse_down(row, event, window, cx);
    }

    fn handle_graph_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line_height = window.line_height();
        let delta = event.delta.pixel_delta(line_height);

        let table_state = self.table_interaction_state.read(cx);
        let current_offset = table_state.scroll_offset();

        let viewport_height = table_state.scroll_handle.viewport().size.height;

        let commit_count = match self.graph_data.max_commit_count {
            AllCommitCount::Loading(count) => count,
            AllCommitCount::FullyLoaded(count) => count,
            AllCommitCount::NotLoaded => self.graph_data.commits.len(),
        };
        let content_height = Self::row_height(window, cx) * commit_count;
        let max_vertical_scroll = (viewport_height - content_height).min(px(0.));

        let new_y = (current_offset.y + delta.y).clamp(max_vertical_scroll, px(0.));
        let new_offset = Point::new(current_offset.x, new_y);

        if new_offset != current_offset {
            table_state.set_scroll_offset(new_offset);
            cx.notify();
        }
    }

    fn commit_count_and_loading_state(&mut self, cx: &mut Context<Self>) -> (usize, bool) {
        match self.graph_data.max_commit_count {
            AllCommitCount::FullyLoaded(count) => (count, false),
            AllCommitCount::Loading(count) => {
                let is_loading = self
                    .get_repository(cx)
                    .map(|repository| {
                        repository.update(cx, |repository, cx| {
                            repository
                                .graph_data(self.log_source.clone(), self.log_order, 0..0, cx)
                                .is_loading
                        })
                    })
                    .unwrap_or(false);

                (count, is_loading)
            }
            // Starts loading the graph data if it hasn't started already.
            AllCommitCount::NotLoaded => self.rebuild_graph(cx),
        }
    }

    fn render_commit_view_resize_handle(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id("commit-view-split-resize-container")
            .relative()
            .h_full()
            .flex_shrink_0()
            .w(px(1.))
            .bg(cx.theme().colors().border_variant)
            .child(
                div()
                    .id("commit-view-split-resize-handle")
                    .absolute()
                    .left(px(-RESIZE_HANDLE_WIDTH / 2.0))
                    .w(px(RESIZE_HANDLE_WIDTH))
                    .h_full()
                    .cursor_col_resize()
                    .block_mouse_except_scroll()
                    .on_click(cx.listener(|this, event: &ClickEvent, _window, cx| {
                        if event.click_count() >= 2 {
                            this.commit_details_split_state.update(cx, |state, _| {
                                state.on_double_click();
                            });
                        }
                        cx.stop_propagation();
                    }))
                    .on_drag(DraggedSplitHandle, |_, _, _, cx| cx.new(|_| gpui::Empty)),
            )
            .into_any_element()
    }

    fn render_commit_message(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(DetailPanelCommitMessage {
            message,
            scroll_handle,
            ..
        }) = self.selected_commit_message.as_ref()
        else {
            return Empty.into_any_element();
        };

        let message_style = editor::hover_markdown_style(window, cx);
        let rem_size = window.rem_size();
        let line_height = message_style
            .base_text_style
            .line_height_in_pixels(rem_size);

        div()
            // Using grid over flexbox because the structure of this side
            // panel prvents taffy from calculating a concrete width correctly,
            // which causes problems with text reflow when using flexbox.
            // grid, on the other hand, doesn't appear to give taffy the same
            // problems.
            .w_full()
            .py_2()
            .pl_2()
            .grid()
            .grid_cols(1)
            .gap_1()
            .child(
                div()
                    .relative()
                    .w_full()
                    .child(
                        div()
                            .id("commit-message")
                            .text_sm()
                            .w_full()
                            .max_h(line_height * 12.)
                            .overflow_y_scroll()
                            .track_scroll(scroll_handle)
                            .child(MarkdownElement::new(message.clone(), message_style)),
                    )
                    .vertical_scrollbar_for(scroll_handle, window, cx),
            )
            .into_any_element()
    }
}

impl Render for GitGraph {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_focused_branch();
        if self.flash_strength().is_some() {
            window.request_animation_frame();
        } else {
            self.flashed_commit = None;
        }
        // This happens when we changed branches, we should refresh our search as well
        if let QueryState::Pending(query) = &mut self.search_state.state {
            let query = std::mem::take(query);
            self.search_state.state = QueryState::Empty;
            self.search(query, cx);
        }
        let (commit_count, is_loading) = self.commit_count_and_loading_state(cx);

        let error = self.get_repository(cx).and_then(|repo| {
            repo.read(cx)
                .get_graph_data(self.log_source.clone(), self.log_order)
                .and_then(|data| data.error.clone())
        });

        let content = if commit_count == 0 {
            let message = if let Some(error) = &error {
                t!("Error loading: {error}", error = error)
            } else if is_loading {
                t!("Loading")
            } else {
                t!("No commits found")
            };
            let label = Label::new(message)
                .color(Color::Muted)
                .size(LabelSize::Large);

            h_flex()
                .size_full()
                .gap_1()
                .justify_center()
                .child(label)
                .when(is_loading && error.is_none(), |this| {
                    this.child(self.render_loading_spinner(cx))
                })
        } else {
            let is_path_history = matches!(self.log_source, LogSource::Path(_));
            let header_resize_info =
                HeaderResizeInfo::from_redistributable(&self.column_widths, cx);

            let column_filter = self.column_visibility.clone();

            // The graph column (index 0) only exists in the non-path-history layout and is
            // rendered as a separate canvas outside the table.
            let graph_visible =
                is_path_history || !column_filter.get(0usize).copied().unwrap_or(false);

            let table_offset = if is_path_history { 0 } else { 1 };
            let table_filter = column_filter
                .as_slice()
                .get(table_offset..table_offset + TABLE_COLUMN_COUNT)
                .map(|slice| TableRow::from_vec(slice.to_vec(), TABLE_COLUMN_COUNT))
                .unwrap_or_else(|| TableRow::from_element(false, TABLE_COLUMN_COUNT));
            let header_widths = redistribute_hidden_widths(
                &self.column_widths.read(cx).widths_to_render(),
                Some(&column_filter),
            );
            let header_context = TableRenderContext::for_column_widths(Some(header_widths), true)
                .with_column_filter(Some(column_filter));

            let [
                graph_fraction,
                description_fraction,
                date_fraction,
                author_fraction,
                commit_fraction,
            ] = self.preview_column_fractions(window, cx);
            let table_fraction =
                description_fraction + date_fraction + author_fraction + commit_fraction;
            let table_width_config = self.table_column_width_config(window, cx);

            let table_collapsed = table_fraction <= f32::EPSILON;
            let graph_content_width = self.graph_canvas_content_width();

            h_flex()
                .size_full()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                        this.deploy_header_context_menu(event.position, window, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(render_table_header(
                                    if !is_path_history {
                                        TableRow::from_vec(
                                            vec![
                                                Label::new(t!("Graph"))
                                                    .color(Color::Muted)
                                                    .truncate()
                                                    .into_any_element(),
                                                Label::new(t!("Description"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new(t!("Date"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new(t!("Author"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new(t!("Commit"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                            ],
                                            5,
                                        )
                                    } else {
                                        TableRow::from_vec(
                                            vec![
                                                Label::new(t!("Description"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new(t!("Date"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new(t!("Author"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new(t!("Commit"))
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                            ],
                                            4,
                                        )
                                    },
                                    header_context,
                                    Some(header_resize_info),
                                    Some(self.column_widths.entity_id()),
                                    cx,
                                )),
                        )
                        .child({
                            let row_height = Self::row_height(window, cx);
                            let selected_entry_idx = self.selected_entry_idx;
                            let hovered_entry_idx = self.hovered_entry_idx;
                            let context_menu_target_index = self
                                .context_menu
                                .as_ref()
                                .and_then(|menu| menu.target_entry_index);
                            let focused_commit_row = self
                                .focused_commit
                                .and_then(|focused_commit| self.graph_data.row_for(focused_commit));
                            let flashed_row = self.flash_strength().and_then(|(sha, strength)| {
                                self.graph_data.row_for(sha).map(|row| (row, strength))
                            });
                            let flash_color = cx.theme().colors().text_accent;
                            let focus_border_color = cx.theme().colors().border_focused;
                            let graph_canvas_shown = !is_path_history && graph_visible;
                            let weak_self = cx.weak_entity();
                            let focus_handle = self.focus_handle.clone();
                            let table_focus_handle =
                                self.table_interaction_state.read(cx).focus_handle.clone();

                            let graph_canvas = div()
                                .id("graph-canvas")
                                .size_full()
                                .overflow_hidden()
                                .cursor_pointer()
                                .child(
                                    div()
                                        .size_full()
                                        .child(self.render_graph_canvas(window, cx)),
                                )
                                .on_scroll_wheel(cx.listener(Self::handle_graph_scroll))
                                .on_mouse_move(cx.listener(Self::handle_graph_mouse_move))
                                .on_click(cx.listener(Self::handle_graph_click))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(Self::handle_graph_secondary_mouse_down),
                                )
                                .on_hover(cx.listener(|this, &is_hovered: &bool, _, cx| {
                                    if !is_hovered && this.hovered_entry_idx.is_some() {
                                        this.hovered_entry_idx = None;
                                        cx.notify();
                                    }
                                }));

                            let commits_table = Table::new(4)
                                .interactable(&self.table_interaction_state)
                                .hide_row_borders()
                                .hide_row_hover()
                                .width_config(table_width_config)
                                .column_filter(table_filter)
                                .map_row(move |(index, row), window, cx| {
                                    let is_selected = selected_entry_idx == Some(index);
                                    let is_hovered = hovered_entry_idx == Some(index);
                                    let is_context_menu_target =
                                        context_menu_target_index == Some(index);
                                    let table_focus_handle = table_focus_handle.clone();
                                    let is_focused = focus_handle.is_focused(window)
                                        || table_focus_handle.is_focused(window);
                                    let weak = weak_self.clone();
                                    let weak_for_hover = weak.clone();
                                    let weak_for_context_menu = weak.clone();

                                    let hover_bg = cx.theme().colors().element_hover.opacity(0.6);
                                    let selected_bg = if is_focused {
                                        cx.theme().colors().element_selected
                                    } else {
                                        cx.theme().colors().element_hover
                                    };

                                    row.h(row_height)
                                        .cursor_pointer()
                                        .when(is_selected || is_context_menu_target, |row| {
                                            row.bg(selected_bg)
                                        })
                                        .when(
                                            is_hovered && !is_selected && !is_context_menu_target,
                                            |row| row.bg(hover_bg),
                                        )
                                        .when_some(
                                            flashed_row
                                                .filter(|(flashed_row, _)| *flashed_row == index),
                                            |row, (_, strength)| {
                                                row.bg(flash_color.opacity(0.35 * strength))
                                            },
                                        )
                                        .when(focused_commit_row == Some(index), |row| {
                                            row.border_t_1()
                                                .border_b_1()
                                                .border_r_1()
                                                .when(!graph_canvas_shown, |row| row.border_l_1())
                                                .border_color(focus_border_color)
                                        })
                                        .on_hover(move |&is_hovered, _, cx| {
                                            weak_for_hover
                                                .update(cx, |this, cx| {
                                                    if is_hovered {
                                                        if this.hovered_entry_idx != Some(index) {
                                                            this.hovered_entry_idx = Some(index);
                                                            cx.notify();
                                                        }
                                                    } else if this.hovered_entry_idx == Some(index)
                                                    {
                                                        this.hovered_entry_idx = None;
                                                        cx.notify();
                                                    }
                                                })
                                                .ok();
                                        })
                                        .on_click(move |event, window, cx| {
                                            weak.update(cx, |this, cx| {
                                                this.handle_entry_click(
                                                    index,
                                                    event,
                                                    ScrollStrategy::Center,
                                                    Some(&table_focus_handle),
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                        })
                                        .on_mouse_down(
                                            MouseButton::Right,
                                            move |event: &MouseDownEvent, window, cx| {
                                                weak_for_context_menu
                                                    .update(cx, |this, cx| {
                                                        this.handle_entry_secondary_mouse_down(
                                                            index, event, window, cx,
                                                        );
                                                    })
                                                    .ok();
                                            },
                                        )
                                        .into_any_element()
                                })
                                .uniform_list(
                                    "git-graph-commits",
                                    commit_count,
                                    cx.processor(Self::render_table_rows),
                                );

                            bind_redistributable_columns(
                                div()
                                    .relative()
                                    .flex_1()
                                    .w_full()
                                    .overflow_hidden()
                                    .child(
                                        h_flex()
                                            .size_full()
                                            .when(!is_path_history && graph_visible, |this| {
                                                this.child(
                                                    div()
                                                        .map(|this| {
                                                            if table_collapsed {
                                                                this.w(graph_content_width)
                                                            } else {
                                                                this.w(DefiniteLength::Fraction(
                                                                    graph_fraction,
                                                                ))
                                                            }
                                                        })
                                                        .h_full()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .child(graph_canvas),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .tab_index(2)
                                                    .tab_group()
                                                    .tab_stop(false)
                                                    .map(|this| {
                                                        if table_collapsed {
                                                            this.flex_1()
                                                        } else {
                                                            this.w(DefiniteLength::Fraction(
                                                                table_fraction,
                                                            ))
                                                        }
                                                    })
                                                    .h_full()
                                                    .min_w_0()
                                                    .child(commits_table),
                                            ),
                                    )
                                    .child(render_redistributable_columns_resize_handles(
                                        &self.column_widths,
                                        Some(&self.column_visibility),
                                        window,
                                        cx,
                                    )),
                                self.column_widths.clone(),
                                Some(self.column_visibility.clone()),
                            )
                        }),
                )
                .on_drag_move::<DraggedSplitHandle>(cx.listener(|this, event, window, cx| {
                    this.commit_details_split_state.update(cx, |state, cx| {
                        state.on_drag_move(event, window, cx);
                    });
                }))
                .on_drop::<DraggedSplitHandle>(cx.listener(|this, _event, _window, cx| {
                    this.commit_details_split_state.update(cx, |state, _cx| {
                        state.commit_ratio();
                    });
                }))
                .when(
                    self.selected_entry_idx.is_some_and(|row| {
                        !matches!(self.row_kind(row), RowKind::UncommittedChanges)
                    }),
                    |this| {
                        this.child(self.render_commit_view_resize_handle(window, cx))
                            .child(self.render_commit_detail_panel(window, cx))
                    },
                )
        };

        div()
            .key_context("GitGraph")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &OpenCommitView, window, cx| {
                this.open_selected_commit_view(window, cx);
            }))
            .on_action(cx.listener(Self::copy_selected_commit_sha))
            .on_action(cx.listener(Self::copy_selected_commit_tag))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.search_state
                    .editor
                    .update(cx, |editor, cx| editor.focus_handle(cx).focus(window, cx));
                this.activate_search_editor_if_focused(window, cx);
            }))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::toggle_changed_files_view))
            .on_action(cx.listener(Self::go_to_current_commit))
            .on_action(cx.listener(Self::go_to_newer_commit))
            .on_action(cx.listener(Self::go_to_older_commit))
            .on_action(cx.listener(Self::go_to_newer_fork_point))
            .on_action(cx.listener(Self::go_to_older_fork_point))
            .on_action(cx.listener(Self::focus_next_tab_stop))
            .on_action(cx.listener(Self::focus_previous_tab_stop))
            .on_action(cx.listener(|this, _: &SelectNextMatch, _window, cx| {
                this.select_next_match(cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreviousMatch, _window, cx| {
                this.select_previous_match(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCaseSensitive, _window, cx| {
                this.search_state.case_sensitive = !this.search_state.case_sensitive;
                this.search_state.state.next_state();
                cx.emit(ItemEvent::Edit);
                cx.notify();
            }))
            .child(
                v_flex()
                    .size_full()
                    .when(!matches!(self.log_source, LogSource::Path(_)), |this| {
                        this.child(self.render_toolbar(cx))
                    })
                    .child(self.render_search_bar(cx))
                    .child(div().flex_1().child(content)),
            )
            .children(self.context_menu.as_ref().map(|context_menu| {
                deferred(
                    anchored()
                        .position(context_menu.position)
                        .anchor(Anchor::TopLeft)
                        .child(context_menu.menu.clone()),
                )
                .with_priority(1)
            }))
            .on_action(cx.listener(|_, _: &buffer_search::Deploy, window, cx| {
                window.dispatch_action(Box::new(FocusSearch), cx);
                cx.stop_propagation();
            }))
    }
}

impl EventEmitter<ItemEvent> for GitGraph {}

impl Focusable for GitGraph {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search_state.editor.read(cx).focus_handle(cx)
    }
}

impl Item for GitGraph {
    type Event = ItemEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        // Icons under `icon_themes/` keep their own colors instead of taking the tab's text color.
        Some(Icon::from_path(GIT_GRAPH_TAB_ICON))
    }

    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        let repo_name = self.get_repository(cx).and_then(|repo| {
            repo.read(cx)
                .work_directory_abs_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
        });
        let path_history_path = match &self.log_source {
            LogSource::Path(path) => Some(path.as_unix_str().to_string()),
            _ => None,
        };

        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            move |_, _| {
                v_flex()
                    .child(Label::new(if path_history_path.is_some() {
                        t!("Path History")
                    } else {
                        t!("Git Graph")
                    }))
                    .when_some(path_history_path.clone(), |this, path| {
                        this.child(Label::new(path).color(Color::Muted).size(LabelSize::Small))
                    })
                    .when_some(repo_name.clone(), |this, name| {
                        this.child(Label::new(name).color(Color::Muted).size(LabelSize::Small))
                    })
                    .into_any_element()
            }
        }))))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        if let LogSource::Path(path) = &self.log_source {
            return path
                .as_ref()
                .file_name()
                .map(|name| SharedString::from(name.to_string()))
                .unwrap_or_else(|| SharedString::from(path.as_unix_str().to_string()));
        }

        self.get_repository(cx)
            .and_then(|repo| {
                repo.read(cx)
                    .work_directory_abs_path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .map_or_else(|| t!("Git Graph"), |name| SharedString::from(name))
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn deactivated(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(nav_history) = self.nav_history.as_mut() {
            nav_history.push::<()>(None, None, cx);
        }
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.nav_history = Some(nav_history);
    }
}

impl workspace::SerializableItem for GitGraph {
    fn serialized_item_kind() -> &'static str {
        "GitGraph"
    }

    fn cleanup(
        workspace_id: workspace::WorkspaceId,
        alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui::Result<()>> {
        workspace::delete_unloaded_items(
            alive_items,
            workspace_id,
            "git_graphs",
            &persistence::GitGraphsDb::global(cx),
            cx,
        )
    }

    fn deserialize(
        project: Entity<project::Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: workspace::WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui::Result<Entity<Self>>> {
        let db = persistence::GitGraphsDb::global(cx);
        let Some((
            repo_work_path,
            log_source_type,
            log_source_value,
            log_order,
            selected_sha,
            search_query,
            search_case_sensitive,
            hidden_columns,
        )) = db.get_git_graph(item_id, workspace_id).ok().flatten()
        else {
            return Task::ready(Err(anyhow::anyhow!("No git graph to deserialize")));
        };

        let state = persistence::SerializedGitGraphState {
            log_source_type,
            log_source_value,
            log_order,
            selected_sha,
            search_query,
            search_case_sensitive,
            hidden_columns,
        };

        let window_handle = window.window_handle();
        let project = project.read(cx);
        let git_store = project.git_store().clone();
        let wait = project.wait_for_initial_scan(cx);

        cx.spawn(async move |cx| {
            wait.await;

            cx.update_window(window_handle, |_, window, cx| {
                let path = repo_work_path.as_path();

                let repositories = git_store.read(cx).repositories();
                let repo_id = repositories.iter().find_map(|(&repo_id, repo)| {
                    if repo.read(cx).snapshot().work_directory_abs_path.as_ref() == path {
                        Some(repo_id)
                    } else {
                        None
                    }
                });

                let Some(repo_id) = repo_id else {
                    return Err(anyhow::anyhow!("Repository not found for path: {:?}", path));
                };

                let log_source = persistence::deserialize_log_source(&state);
                let log_order = persistence::deserialize_log_order(&state);

                let git_graph = cx.new(|cx| {
                    let mut graph =
                        GitGraph::new(repo_id, git_store, workspace, Some(log_source), window, cx);
                    graph.log_order = log_order;

                    if let Some(sha) = &state.selected_sha {
                        graph.select_commit_by_sha(sha.as_str(), cx);
                    }

                    graph
                });

                git_graph.update(cx, |graph, cx| {
                    if let Some(bits) = state.hidden_columns {
                        let cols = graph.column_visibility.cols();
                        let mask = persistence::deserialize_hidden_columns(bits, cols);
                        // Never restore an all-hidden mask (e.g. from corrupt data); the UI
                        // guarantees at least one column stays visible.
                        if mask.iter().any(|is_hidden| !is_hidden) {
                            graph.column_visibility = TableRow::from_vec(mask, cols);
                        }
                    }

                    graph.search_state.case_sensitive =
                        state.search_case_sensitive.unwrap_or(false);

                    if let Some(query) = &state.search_query
                        && !query.is_empty()
                    {
                        graph
                            .search_state
                            .editor
                            .update(cx, |editor, cx| editor.set_text(query.as_str(), window, cx));
                        graph.search(query.clone().into(), cx);
                    }
                });

                Ok(git_graph)
            })?
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<gpui::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let repo = self.get_repository(cx)?;
        let repo_working_path = repo
            .read(cx)
            .snapshot()
            .work_directory_abs_path
            .to_string_lossy()
            .to_string();

        let selected_sha = self
            .selected_entry_idx
            .and_then(|idx| self.graph_data.commits.get(idx))
            .map(|commit| commit.data.sha.to_string());

        let search_query = self.search_state.editor.read(cx).text(cx);
        let search_query = if search_query.is_empty() {
            None
        } else {
            Some(search_query)
        };

        let log_source_type = Some(persistence::serialize_log_source_type(&self.log_source));
        let log_source_value = persistence::serialize_log_source_value(&self.log_source);
        let log_order = Some(persistence::serialize_log_order(&self.log_order));
        let search_case_sensitive = Some(self.search_state.case_sensitive);
        let hidden_columns = Some(persistence::serialize_hidden_columns(
            self.column_visibility.as_slice(),
        ));

        let db = persistence::GitGraphsDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_git_graph(
                item_id,
                workspace_id,
                repo_working_path,
                log_source_type,
                log_source_value,
                log_order,
                selected_sha,
                search_query,
                search_case_sensitive,
                hidden_columns,
            )
            .await
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        match event {
            ItemEvent::UpdateTab | ItemEvent::Edit => true,
            _ => false,
        }
    }
}

mod persistence {
    use std::{path::PathBuf, str::FromStr};

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use git::{
        Oid,
        repository::{LogOrder, LogSource, RepoPath},
    };
    use workspace::WorkspaceDb;

    pub struct GitGraphsDb(ThreadSafeConnection);

    impl Domain for GitGraphsDb {
        const NAME: &str = stringify!(GitGraphsDb);

        const MIGRATIONS: &[&str] = &[
            sql!(
                CREATE TABLE git_graphs (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,
                    is_open INTEGER DEFAULT FALSE,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
            ),
            sql!(
                ALTER TABLE git_graphs ADD COLUMN repo_working_path TEXT;
            ),
            sql!(
                ALTER TABLE git_graphs ADD COLUMN log_source_type TEXT;
                ALTER TABLE git_graphs ADD COLUMN log_source_value TEXT;
                ALTER TABLE git_graphs ADD COLUMN log_order TEXT;
                ALTER TABLE git_graphs ADD COLUMN selected_sha TEXT;
                ALTER TABLE git_graphs ADD COLUMN search_query TEXT;
                ALTER TABLE git_graphs ADD COLUMN search_case_sensitive INTEGER;
            ),
            sql!(
                ALTER TABLE git_graphs ADD COLUMN hidden_columns INTEGER;
            ),
        ];
    }

    db::static_connection!(GitGraphsDb, [WorkspaceDb]);

    pub const LOG_SOURCE_ALL: i32 = 0;
    pub const LOG_SOURCE_BRANCH: i32 = 1;
    pub const LOG_SOURCE_SHA: i32 = 2;
    pub const LOG_SOURCE_PATH: i32 = 3;

    pub const LOG_ORDER_DATE: i32 = 0;
    pub const LOG_ORDER_TOPO: i32 = 1;
    pub const LOG_ORDER_AUTHOR_DATE: i32 = 2;
    pub const LOG_ORDER_REVERSE: i32 = 3;

    pub fn serialize_log_source_type(log_source: &LogSource) -> i32 {
        match log_source {
            LogSource::All => LOG_SOURCE_ALL,
            LogSource::Branch(_) => LOG_SOURCE_BRANCH,
            LogSource::Sha(_) => LOG_SOURCE_SHA,
            LogSource::Path(_) => LOG_SOURCE_PATH,
        }
    }

    pub fn serialize_log_source_value(log_source: &LogSource) -> Option<String> {
        match log_source {
            LogSource::All => None,
            LogSource::Branch(branch) => Some(branch.to_string()),
            LogSource::Sha(oid) => Some(oid.to_string()),
            LogSource::Path(path) => Some(path.as_unix_str().to_string()),
        }
    }

    pub fn serialize_log_order(log_order: &LogOrder) -> i32 {
        match log_order {
            LogOrder::DateOrder => LOG_ORDER_DATE,
            LogOrder::TopoOrder => LOG_ORDER_TOPO,
            LogOrder::AuthorDateOrder => LOG_ORDER_AUTHOR_DATE,
            LogOrder::ReverseChronological => LOG_ORDER_REVERSE,
        }
    }

    pub fn deserialize_log_source(state: &SerializedGitGraphState) -> LogSource {
        match state.log_source_type {
            Some(LOG_SOURCE_ALL) => LogSource::All,
            Some(LOG_SOURCE_BRANCH) => state
                .log_source_value
                .as_ref()
                .map(|v| LogSource::Branch(v.clone().into()))
                .unwrap_or_default(),
            Some(LOG_SOURCE_SHA) => state
                .log_source_value
                .as_ref()
                .and_then(|v| Oid::from_str(v).ok())
                .map(LogSource::Sha)
                .unwrap_or_default(),
            Some(LOG_SOURCE_PATH) => state
                .log_source_value
                .as_ref()
                .and_then(|v| RepoPath::new(v).ok())
                .map(LogSource::Path)
                .unwrap_or_default(),
            None | Some(_) => LogSource::default(),
        }
    }

    pub fn deserialize_log_order(state: &SerializedGitGraphState) -> LogOrder {
        match state.log_order {
            Some(LOG_ORDER_DATE) => LogOrder::DateOrder,
            Some(LOG_ORDER_TOPO) => LogOrder::TopoOrder,
            Some(LOG_ORDER_AUTHOR_DATE) => LogOrder::AuthorDateOrder,
            Some(LOG_ORDER_REVERSE) => LogOrder::ReverseChronological,
            _ => LogOrder::default(),
        }
    }

    /// Packs the per-column visibility mask into a bitmask (bit `i` set means column `i` is
    /// hidden), so it fits in a single integer database column regardless of column count.
    pub fn serialize_hidden_columns(hidden: &[bool]) -> i32 {
        hidden.iter().enumerate().fold(
            0,
            |bits, (idx, &is_hidden)| {
                if is_hidden { bits | (1 << idx) } else { bits }
            },
        )
    }

    /// Inverse of [`serialize_hidden_columns`]. Bits beyond `cols` are ignored, and missing
    /// bits default to visible, so a mask saved with a different column count degrades safely.
    pub fn deserialize_hidden_columns(bits: i32, cols: usize) -> Vec<bool> {
        (0..cols).map(|idx| bits & (1 << idx) != 0).collect()
    }

    #[derive(Debug, Default, Clone)]
    pub struct SerializedGitGraphState {
        pub log_source_type: Option<i32>,
        pub log_source_value: Option<String>,
        pub log_order: Option<i32>,
        pub selected_sha: Option<String>,
        pub search_query: Option<String>,
        pub search_case_sensitive: Option<bool>,
        pub hidden_columns: Option<i32>,
    }

    impl GitGraphsDb {
        query! {
            pub async fn save_git_graph(
                item_id: workspace::ItemId,
                workspace_id: workspace::WorkspaceId,
                repo_working_path: String,
                log_source_type: Option<i32>,
                log_source_value: Option<String>,
                log_order: Option<i32>,
                selected_sha: Option<String>,
                search_query: Option<String>,
                search_case_sensitive: Option<bool>,
                hidden_columns: Option<i32>
            ) -> Result<()> {
                INSERT OR REPLACE INTO git_graphs(
                    item_id, workspace_id, repo_working_path,
                    log_source_type, log_source_value, log_order,
                    selected_sha, search_query, search_case_sensitive,
                    hidden_columns
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            }
        }

        query! {
            pub fn get_git_graph(
                item_id: workspace::ItemId,
                workspace_id: workspace::WorkspaceId
            ) -> Result<Option<(
                PathBuf,
                Option<i32>,
                Option<String>,
                Option<i32>,
                Option<String>,
                Option<String>,
                Option<bool>,
                Option<i32>
            )>> {
                SELECT
                    repo_working_path,
                    log_source_type,
                    log_source_value,
                    log_order,
                    selected_sha,
                    search_query,
                    search_case_sensitive,
                    hidden_columns
                FROM git_graphs
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl GitGraph {
    pub fn search_for_test(&mut self, query: SharedString, cx: &mut Context<Self>) {
        self.search(query, cx);
    }

    pub fn search_matches_for_test(&self) -> Vec<Oid> {
        self.search_state.matches.iter().copied().collect()
    }

    pub fn initial_commit_data_for_test(&self) -> Vec<Arc<InitialGraphCommitData>> {
        self.graph_data
            .commits
            .iter()
            .map(|commit| commit.data.clone())
            .collect()
    }

    pub fn commit_count_and_loading_state_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (usize, bool) {
        self.commit_count_and_loading_state(cx)
    }

    pub fn log_source_for_test(&self) -> &LogSource {
        &self.log_source
    }
}

/// Generates a random commit DAG suitable for testing git graph rendering.
///
/// The commits are ordered newest-first (like git log output), so:
/// - Index 0 = most recent commit (HEAD)
/// - Last index = oldest commit (root, has no parents)
/// - Parents of commit at index I must have index > I
///
/// When `adversarial` is true, generates complex topologies with many branches
/// and octopus merges. Otherwise generates more realistic linear histories
/// with occasional branches.
#[cfg(any(test, feature = "test-support"))]
pub fn generate_random_commit_dag(
    rng: &mut rand::rngs::StdRng,
    num_commits: usize,
    adversarial: bool,
) -> Vec<Arc<InitialGraphCommitData>> {
    use rand::Rng as _;

    if num_commits == 0 {
        return Vec::new();
    }

    let mut commits: Vec<Arc<InitialGraphCommitData>> = Vec::with_capacity(num_commits);
    let oids: Vec<Oid> = (0..num_commits).map(|_| Oid::random(rng)).collect();

    for i in 0..num_commits {
        let sha = oids[i];

        let parents = if i == num_commits - 1 {
            smallvec![]
        } else {
            generate_parents_from_oids(rng, &oids, i, num_commits, adversarial)
        };

        let ref_names = if i == 0 {
            vec!["HEAD".into(), "main".into()]
        } else if adversarial && rng.random_bool(0.1) {
            vec![format!("branch-{i}").into()]
        } else {
            Vec::new()
        };

        commits.push(Arc::new(InitialGraphCommitData {
            sha,
            parents,
            ref_names,
        }));
    }

    commits
}

#[cfg(any(test, feature = "test-support"))]
fn generate_parents_from_oids(
    rng: &mut rand::rngs::StdRng,
    oids: &[Oid],
    current_idx: usize,
    num_commits: usize,
    adversarial: bool,
) -> SmallVec<[Oid; 1]> {
    use rand::{Rng as _, seq::SliceRandom as _};

    let remaining = num_commits - current_idx - 1;
    if remaining == 0 {
        return smallvec![];
    }

    if adversarial {
        let merge_chance = 0.4;
        let octopus_chance = 0.15;

        if remaining >= 3 && rng.random_bool(octopus_chance) {
            let num_parents = rng.random_range(3..=remaining.min(5));
            let mut parent_indices: Vec<usize> = (current_idx + 1..num_commits).collect();
            parent_indices.shuffle(rng);
            parent_indices
                .into_iter()
                .take(num_parents)
                .map(|idx| oids[idx])
                .collect()
        } else if remaining >= 2 && rng.random_bool(merge_chance) {
            let mut parent_indices: Vec<usize> = (current_idx + 1..num_commits).collect();
            parent_indices.shuffle(rng);
            parent_indices
                .into_iter()
                .take(2)
                .map(|idx| oids[idx])
                .collect()
        } else {
            let parent_idx = rng.random_range(current_idx + 1..num_commits);
            smallvec![oids[parent_idx]]
        }
    } else {
        let merge_chance = 0.15;
        let skip_chance = 0.1;

        if remaining >= 2 && rng.random_bool(merge_chance) {
            let first_parent = current_idx + 1;
            let second_parent = rng.random_range(current_idx + 2..num_commits);
            smallvec![oids[first_parent], oids[second_parent]]
        } else if rng.random_bool(skip_chance) && remaining >= 2 {
            let skip = rng.random_range(1..remaining.min(3));
            smallvec![oids[current_idx + 1 + skip]]
        } else {
            smallvec![oids[current_idx + 1]]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result, bail};
    use collections::{HashMap, HashSet};
    use fs::FakeFs;
    use git::Oid;
    use git::repository::{CommitData, InitialGraphCommitData};
    use gpui::{TestAppContext, UpdateGlobal};
    use project::git_store::{GitStoreEvent, RepositoryEvent};
    use project::{
        GIT_COMMAND_TASK_TAG, Project, TaskSourceKind, task_store::TaskSettingsLocation,
    };
    use rand::prelude::*;
    use serde_json::json;
    use settings::{SettingsStore, ThemeSettingsContent};
    use smallvec::{SmallVec, smallvec};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
        });
    }

    #[test]
    fn test_graph_date_formats() {
        let timestamp = 1_793_808_840;
        let iso = format_timestamp(timestamp, GitGraphDateFormat::Iso);
        let is_digit_at = |index: usize| iso.as_bytes()[index].is_ascii_digit();
        assert_eq!(iso.len(), 19, "{iso}");
        assert!(
            [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18]
                .into_iter()
                .all(is_digit_at)
        );
        assert_eq!(
            (
                &iso[4..5],
                &iso[7..8],
                &iso[10..11],
                &iso[13..14],
                &iso[16..17]
            ),
            ("-", "-", " ", ":", ":")
        );

        let default = format_timestamp(timestamp, GitGraphDateFormat::Default);
        assert!(default.contains(" Nov 2026 "), "{default}");
    }

    fn build_oid_to_row_map(graph: &GraphData) -> HashMap<Oid, usize> {
        graph
            .commits
            .iter()
            .enumerate()
            .map(|(idx, entry)| (entry.data.sha, idx))
            .collect()
    }

    fn verify_commit_order(
        graph: &GraphData,
        commits: &[Arc<InitialGraphCommitData>],
    ) -> Result<()> {
        if graph.commits.len() != commits.len() {
            bail!(
                "Commit count mismatch: graph has {} commits, expected {}",
                graph.commits.len(),
                commits.len()
            );
        }

        for (idx, (graph_commit, expected_commit)) in
            graph.commits.iter().zip(commits.iter()).enumerate()
        {
            if graph_commit.data.sha != expected_commit.sha {
                bail!(
                    "Commit order mismatch at index {}: graph has {:?}, expected {:?}",
                    idx,
                    graph_commit.data.sha,
                    expected_commit.sha
                );
            }
        }

        Ok(())
    }

    fn verify_line_endpoints(graph: &GraphData, oid_to_row: &HashMap<Oid, usize>) -> Result<()> {
        for line in &graph.lines {
            let child_row = *oid_to_row
                .get(&line.child)
                .context("Line references non-existent child commit")?;

            let parent_row = *oid_to_row
                .get(&line.parent)
                .context("Line references non-existent parent commit")?;

            if child_row >= parent_row {
                bail!(
                    "child_row ({}) must be < parent_row ({})",
                    child_row,
                    parent_row
                );
            }

            if line.full_interval.start != child_row {
                bail!(
                    "full_interval.start ({}) != child_row ({})",
                    line.full_interval.start,
                    child_row
                );
            }

            if line.full_interval.end != parent_row {
                bail!(
                    "full_interval.end ({}) != parent_row ({})",
                    line.full_interval.end,
                    parent_row
                );
            }

            if let Some(last_segment) = line.segments.last() {
                let segment_end_row = match last_segment {
                    CommitLineSegment::Straight { to_row } => *to_row,
                    CommitLineSegment::Curve { on_row, .. } => *on_row,
                };

                if segment_end_row != line.full_interval.end {
                    bail!(
                        "last segment ends at row {} but full_interval.end is {}",
                        segment_end_row,
                        line.full_interval.end
                    );
                }
            }
        }

        Ok(())
    }

    fn verify_column_correctness(
        graph: &GraphData,
        oid_to_row: &HashMap<Oid, usize>,
    ) -> Result<()> {
        for line in &graph.lines {
            let child_row = *oid_to_row
                .get(&line.child)
                .context("Line references non-existent child commit")?;

            let parent_row = *oid_to_row
                .get(&line.parent)
                .context("Line references non-existent parent commit")?;

            let child_lane = graph.commits[child_row].lane;
            if line.child_column != child_lane {
                bail!(
                    "child_column ({}) != child's lane ({})",
                    line.child_column,
                    child_lane
                );
            }

            let mut current_column = line.child_column;
            for segment in &line.segments {
                if let CommitLineSegment::Curve { to_column, .. } = segment {
                    current_column = *to_column;
                }
            }

            let parent_lane = graph.commits[parent_row].lane;
            if current_column != parent_lane {
                bail!(
                    "ending column ({}) != parent's lane ({})",
                    current_column,
                    parent_lane
                );
            }
        }

        Ok(())
    }

    fn verify_segment_continuity(graph: &GraphData) -> Result<()> {
        for line in &graph.lines {
            if line.segments.is_empty() {
                bail!("Line has no segments");
            }

            let mut current_row = line.full_interval.start;

            for (idx, segment) in line.segments.iter().enumerate() {
                let segment_end_row = match segment {
                    CommitLineSegment::Straight { to_row } => *to_row,
                    CommitLineSegment::Curve { on_row, .. } => *on_row,
                };

                if segment_end_row < current_row {
                    bail!(
                        "segment {} ends at row {} which is before current row {}",
                        idx,
                        segment_end_row,
                        current_row
                    );
                }

                current_row = segment_end_row;
            }
        }

        Ok(())
    }

    fn verify_line_overlaps(graph: &GraphData) -> Result<()> {
        for line in &graph.lines {
            let child_row = line.full_interval.start;

            let mut current_column = line.child_column;
            let mut current_row = child_row;

            for segment in &line.segments {
                match segment {
                    CommitLineSegment::Straight { to_row } => {
                        for row in (current_row + 1)..*to_row {
                            if row < graph.commits.len() {
                                let commit_at_row = &graph.commits[row];
                                if commit_at_row.lane == current_column {
                                    bail!(
                                        "straight segment from row {} to {} in column {} passes through commit {:?} at row {}",
                                        current_row,
                                        to_row,
                                        current_column,
                                        commit_at_row.data.sha,
                                        row
                                    );
                                }
                            }
                        }
                        current_row = *to_row;
                    }
                    CommitLineSegment::Curve {
                        to_column, on_row, ..
                    } => {
                        current_column = *to_column;
                        current_row = *on_row;
                    }
                }
            }
        }

        Ok(())
    }

    fn verify_keep_shared_parents_on_leftmost_lane(graph: &GraphData) -> Result<()> {
        let mut active_lane_parents: Vec<Option<Oid>> = Vec::new();
        let mut parent_to_lanes: HashMap<Oid, SmallVec<[usize; 1]>> = HashMap::default();

        for (row, entry) in graph.commits.iter().enumerate() {
            let pending_lanes = parent_to_lanes.remove(&entry.data.sha).unwrap_or_default();

            if pending_lanes.len() > 1
                && let Some(expected_lane) = pending_lanes.iter().copied().min()
                && entry.lane != expected_lane
            {
                bail!(
                    "commit {:?} at row {} uses lane {}, but shared parent should use leftmost pending lane {} from {:?}",
                    entry.data.sha,
                    row,
                    entry.lane,
                    expected_lane,
                    pending_lanes
                );
            }

            for lane in pending_lanes {
                let Some(active_lane_parent) = active_lane_parents.get_mut(lane) else {
                    bail!(
                        "commit {:?} at row {} was pending on missing lane {}",
                        entry.data.sha,
                        row,
                        lane
                    );
                };

                if *active_lane_parent != Some(entry.data.sha) {
                    bail!(
                        "commit {:?} at row {} was pending on lane {}, but that lane points to {:?}",
                        entry.data.sha,
                        row,
                        lane,
                        active_lane_parent
                    );
                }

                *active_lane_parent = None;
            }

            for (parent_index, parent) in entry.data.parents.iter().enumerate() {
                let lane = if parent_index == 0 {
                    entry.lane
                } else if let Some(empty_lane) =
                    active_lane_parents.iter().position(Option::is_none)
                {
                    empty_lane
                } else {
                    active_lane_parents.push(None);
                    active_lane_parents.len() - 1
                };

                if lane >= active_lane_parents.len() {
                    active_lane_parents.resize(lane + 1, None);
                }

                active_lane_parents[lane] = Some(*parent);
                parent_to_lanes.entry(*parent).or_default().push(lane);
            }
        }

        Ok(())
    }

    fn verify_coverage(graph: &GraphData) -> Result<()> {
        let mut expected_edges: HashSet<(Oid, Oid)> = HashSet::default();
        for entry in &graph.commits {
            for parent in &entry.data.parents {
                expected_edges.insert((entry.data.sha, *parent));
            }
        }

        let mut found_edges: HashSet<(Oid, Oid)> = HashSet::default();
        for line in &graph.lines {
            let edge = (line.child, line.parent);

            if !found_edges.insert(edge) {
                bail!(
                    "Duplicate line found for edge {:?} -> {:?}",
                    line.child,
                    line.parent
                );
            }

            if !expected_edges.contains(&edge) {
                bail!(
                    "Orphan line found: {:?} -> {:?} is not in the commit graph",
                    line.child,
                    line.parent
                );
            }
        }

        for (child, parent) in &expected_edges {
            if !found_edges.contains(&(*child, *parent)) {
                bail!("Missing line for edge {:?} -> {:?}", child, parent);
            }
        }

        assert_eq!(
            expected_edges.symmetric_difference(&found_edges).count(),
            0,
            "The symmetric difference should be zero"
        );

        Ok(())
    }

    fn verify_merge_line_optimality(
        graph: &GraphData,
        oid_to_row: &HashMap<Oid, usize>,
    ) -> Result<()> {
        for line in &graph.lines {
            let first_segment = line.segments.first();
            let is_merge_line = matches!(
                first_segment,
                Some(CommitLineSegment::Curve {
                    curve_kind: CurveKind::Merge,
                    ..
                })
            );

            if !is_merge_line {
                continue;
            }

            let child_row = *oid_to_row
                .get(&line.child)
                .context("Line references non-existent child commit")?;

            let parent_row = *oid_to_row
                .get(&line.parent)
                .context("Line references non-existent parent commit")?;

            let parent_lane = graph.commits[parent_row].lane;

            let Some(CommitLineSegment::Curve { to_column, .. }) = first_segment else {
                continue;
            };

            let curves_directly_to_parent = *to_column == parent_lane;

            if !curves_directly_to_parent {
                continue;
            }

            let curve_row = child_row + 1;
            let has_commits_in_path = graph.commits[curve_row..parent_row]
                .iter()
                .any(|c| c.lane == parent_lane);

            if has_commits_in_path {
                bail!(
                    "Merge line from {:?} to {:?} curves directly to parent lane {} but there are commits in that lane between rows {} and {}",
                    line.child,
                    line.parent,
                    parent_lane,
                    curve_row,
                    parent_row
                );
            }

            let curve_ends_at_parent = curve_row == parent_row;

            if curve_ends_at_parent {
                if line.segments.len() != 1 {
                    bail!(
                        "Merge line from {:?} to {:?} curves directly to parent (curve_row == parent_row), but has {} segments instead of 1 [MergeCurve]",
                        line.child,
                        line.parent,
                        line.segments.len()
                    );
                }
            } else {
                if line.segments.len() != 2 {
                    bail!(
                        "Merge line from {:?} to {:?} curves directly to parent lane without overlap, but has {} segments instead of 2 [MergeCurve, Straight]",
                        line.child,
                        line.parent,
                        line.segments.len()
                    );
                }

                let is_straight_segment = matches!(
                    line.segments.get(1),
                    Some(CommitLineSegment::Straight { .. })
                );

                if !is_straight_segment {
                    bail!(
                        "Merge line from {:?} to {:?} curves directly to parent lane without overlap, but second segment is not a Straight segment",
                        line.child,
                        line.parent
                    );
                }
            }
        }

        Ok(())
    }

    fn verify_all_invariants(
        graph: &GraphData,
        commits: &[Arc<InitialGraphCommitData>],
    ) -> Result<()> {
        let oid_to_row = build_oid_to_row_map(graph);

        verify_commit_order(graph, commits).context("commit order")?;
        verify_line_endpoints(graph, &oid_to_row).context("line endpoints")?;
        verify_column_correctness(graph, &oid_to_row).context("column correctness")?;
        verify_segment_continuity(graph).context("segment continuity")?;
        verify_merge_line_optimality(graph, &oid_to_row).context("merge line optimality")?;
        verify_keep_shared_parents_on_leftmost_lane(graph)
            .context("keep shared parents on leftmost lane")?;
        verify_coverage(graph).context("coverage")?;
        verify_line_overlaps(graph).context("line overlaps")?;
        Ok(())
    }

    #[test]
    fn test_git_graph_merge_commits() {
        let mut rng = StdRng::seed_from_u64(42);

        let oid1 = Oid::random(&mut rng);
        let oid2 = Oid::random(&mut rng);
        let oid3 = Oid::random(&mut rng);
        let oid4 = Oid::random(&mut rng);

        let commits = vec![
            Arc::new(InitialGraphCommitData {
                sha: oid1,
                parents: smallvec![oid2, oid3],
                ref_names: vec!["HEAD".into()],
            }),
            Arc::new(InitialGraphCommitData {
                sha: oid2,
                parents: smallvec![oid4],
                ref_names: vec![],
            }),
            Arc::new(InitialGraphCommitData {
                sha: oid3,
                parents: smallvec![oid4],
                ref_names: vec![],
            }),
            Arc::new(InitialGraphCommitData {
                sha: oid4,
                parents: smallvec![],
                ref_names: vec![],
            }),
        ];

        let mut graph_data = GraphData::new(8);
        graph_data.add_commits(&commits);

        if let Err(error) = verify_all_invariants(&graph_data, &commits) {
            panic!("Graph invariant violation for merge commits:\n{}", error);
        }
    }

    #[test]
    fn test_git_graph_linear_commits() {
        let mut rng = StdRng::seed_from_u64(42);

        let oid1 = Oid::random(&mut rng);
        let oid2 = Oid::random(&mut rng);
        let oid3 = Oid::random(&mut rng);

        let commits = vec![
            Arc::new(InitialGraphCommitData {
                sha: oid1,
                parents: smallvec![oid2],
                ref_names: vec!["HEAD".into()],
            }),
            Arc::new(InitialGraphCommitData {
                sha: oid2,
                parents: smallvec![oid3],
                ref_names: vec![],
            }),
            Arc::new(InitialGraphCommitData {
                sha: oid3,
                parents: smallvec![],
                ref_names: vec![],
            }),
        ];

        let mut graph_data = GraphData::new(8);
        graph_data.add_commits(&commits);

        if let Err(error) = verify_all_invariants(&graph_data, &commits) {
            panic!("Graph invariant violation for linear commits:\n{}", error);
        }
    }

    #[test]
    fn test_git_graph_branch_navigation_and_fork_points() {
        let mut rng = StdRng::seed_from_u64(7);
        let [merge, feature_2, main_3, feature_1, main_2, other_1, main_1] =
            std::array::from_fn(|_| Oid::random(&mut rng));
        let commit = |sha: Oid, parents: SmallVec<[Oid; 1]>| {
            Arc::new(InitialGraphCommitData {
                sha,
                parents,
                ref_names: vec![],
            })
        };
        let commits = vec![
            commit(merge, smallvec![main_3, feature_2]),
            commit(feature_2, smallvec![feature_1]),
            commit(main_3, smallvec![main_2]),
            commit(feature_1, smallvec![main_2]),
            commit(main_2, smallvec![main_1]),
            commit(other_1, smallvec![main_1]),
            commit(main_1, smallvec![]),
        ];
        let mut graph_data = GraphData::new(8);
        graph_data.add_commits(&commits);
        let row = |oid: Oid| graph_data.row_for(oid).expect("commit is loaded");

        assert_eq!(
            graph_data.fork_points(merge),
            vec![(main_2, 2), (main_1, 3)],
            "the feature branch forks from main_2 and the other branch from main_1"
        );

        assert_eq!(graph_data.first_parent_row(row(merge)), Some(row(main_3)));
        assert_eq!(
            graph_data.newer_row_on_branch(row(main_2)),
            Some(row(main_3)),
            "newer stays on the lane of main"
        );
        assert_eq!(
            graph_data.newer_row_on_branch(row(feature_2)),
            Some(row(merge)),
            "a branch tip steps into the commit that merged it"
        );

        let feature_branch = graph_data.lane_first_parents(row(feature_2));
        assert_eq!(
            feature_branch,
            HashMap::from_iter([(feature_2, Some(feature_1)), (feature_1, Some(main_2))]),
            "the feature lane ends with its curve into the commit it forked from"
        );

        let main_branch = graph_data.lane_first_parents(row(main_2));
        let mut main_commits = main_branch.keys().copied().collect::<Vec<_>>();
        main_commits.sort_by_key(|oid| row(*oid));
        assert_eq!(main_commits, vec![merge, main_3, main_2, main_1]);
    }

    #[test]
    fn test_git_graph_random_commits() {
        for seed in 0..100 {
            let mut rng = StdRng::seed_from_u64(seed);

            let adversarial = rng.random_bool(0.2);
            let num_commits = if adversarial {
                rng.random_range(10..100)
            } else {
                rng.random_range(5..50)
            };

            let commits = generate_random_commit_dag(&mut rng, num_commits, adversarial);

            assert_eq!(
                num_commits,
                commits.len(),
                "seed={}: Generate random commit dag didn't generate the correct amount of commits",
                seed
            );

            let mut graph_data = GraphData::new(8);
            graph_data.add_commits(&commits);

            if let Err(error) = verify_all_invariants(&graph_data, &commits) {
                panic!(
                    "Graph invariant violation (seed={}, adversarial={}, num_commits={}):\n{:#}",
                    seed, adversarial, num_commits, error
                );
            }
        }
    }

    // The full integration test has less iterations because it's significantly slower
    // than the random commit test
    #[gpui::test(iterations = 10)]
    async fn test_git_graph_random_integration(mut rng: StdRng, cx: &mut TestAppContext) {
        init_test(cx);

        let adversarial = rng.random_bool(0.2);
        let num_commits = if adversarial {
            rng.random_range(10..100)
        } else {
            rng.random_range(5..50)
        };

        let commits = generate_random_commit_dag(&mut rng, num_commits, adversarial);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        fs.set_graph_commits(Path::new("/project/.git"), commits.clone());

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        repository.update(cx, |repo, cx| {
            repo.graph_data(LogSource::default(), LogOrder::default(), 0..usize::MAX, cx);
        });
        cx.run_until_parked();

        let graph_commits: Vec<Arc<InitialGraphCommitData>> = repository.update(cx, |repo, cx| {
            repo.graph_data(LogSource::default(), LogOrder::default(), 0..usize::MAX, cx)
                .commits
                .to_vec()
        });

        let mut graph_data = GraphData::new(8);
        graph_data.add_commits(&graph_commits);

        if let Err(error) = verify_all_invariants(&graph_data, &commits) {
            panic!(
                "Graph invariant violation (adversarial={}, num_commits={}):\n{:#}",
                adversarial, num_commits, error
            );
        }
    }

    #[gpui::test]
    async fn test_empty_nested_repository_graph_stops_loading(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                "repo_a": {
                    ".git": {},
                    "file_a.txt": "content",
                },
                "repo_b": {
                    ".git": {},
                    "file_b.txt": "content",
                },
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            assert_eq!(project.repositories(cx).len(), 2);
            project
                .active_repository(cx)
                .expect("should have an active repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());
        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        let (commit_count, is_loading) = git_graph.update(cx, |graph, cx| {
            graph.commit_count_and_loading_state_for_test(cx)
        });

        assert_eq!(commit_count, 0);
        assert!(!is_loading, "empty graph data should stop loading");
    }

    #[gpui::test]
    async fn test_graph_data_is_not_loading_when_fully_loaded_fires(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;
        let mut rng = StdRng::seed_from_u64(7);
        let commits = generate_random_commit_dag(&mut rng, 10, false);
        fs.set_graph_commits(Path::new("/project/.git"), commits.clone());

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let loading_when_fully_loaded = Arc::new(Mutex::new(Vec::new()));
        let subscription = cx.update(|cx| {
            let loading_when_fully_loaded = loading_when_fully_loaded.clone();
            cx.subscribe(&repository, move |repository, event, cx| {
                if let RepositoryEvent::GraphEvent(_, GitGraphEvent::FullyLoaded) = event {
                    let state = repository.update(cx, |repository, cx| {
                        let response = repository.graph_data(
                            LogSource::default(),
                            LogOrder::default(),
                            0..usize::MAX,
                            cx,
                        );
                        (response.commits.len(), response.is_loading)
                    });
                    loading_when_fully_loaded
                        .lock()
                        .expect("mutex should be available")
                        .push(state);
                }
            })
        });
        repository.update(cx, |repository, cx| {
            repository.graph_data(LogSource::default(), LogOrder::default(), 0..usize::MAX, cx);
        });
        cx.run_until_parked();
        drop(subscription);

        assert_eq!(
            *loading_when_fully_loaded
                .lock()
                .expect("mutex should be available"),
            [(commits.len(), false)]
        );
    }

    #[gpui::test]
    async fn test_initial_graph_data_not_cleared_on_initial_loading(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let mut rng = StdRng::seed_from_u64(42);
        let commits = generate_random_commit_dag(&mut rng, 10, false);
        fs.set_graph_commits(Path::new("/project/.git"), commits.clone());

        let project = Project::test(fs.clone(), [], cx).await;
        let observed_repository_events = Arc::new(Mutex::new(Vec::new()));
        project.update(cx, |project, cx| {
            let observed_repository_events = observed_repository_events.clone();
            cx.subscribe(project.git_store(), move |_, _, event, _| {
                if let GitStoreEvent::RepositoryUpdated(_, repository_event, true) = event {
                    observed_repository_events
                        .lock()
                        .expect("repository event mutex should be available")
                        .push(repository_event.clone());
                }
            })
            .detach();
        });
        project
            .update(cx, |project, cx| {
                project.create_worktree("/project", true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        repository.update(cx, |repo, cx| {
            repo.graph_data(LogSource::default(), LogOrder::default(), 0..usize::MAX, cx);
        });

        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let observed_repository_events = observed_repository_events
            .lock()
            .expect("repository event mutex should be available");
        assert!(
            observed_repository_events
                .iter()
                .any(|event| matches!(event, RepositoryEvent::HeadChanged)),
            "initial repository scan should emit HeadChanged"
        );
        let commit_count_after = repository.read_with(cx, |repo, _| {
            repo.get_graph_data(LogSource::default(), LogOrder::default())
                .map(|data| data.commit_data.len())
                .unwrap()
        });
        assert_eq!(
            commits.len(),
            commit_count_after,
            "initial_graph_data should remain populated after events emitted by initial repository scan"
        );
    }

    #[gpui::test]
    async fn test_initial_graph_data_propagates_error(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        fs.set_graph_error(
            Path::new("/project/.git"),
            Some("fatal: bad default revision 'HEAD'".to_string()),
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        repository.update(cx, |repo, cx| {
            repo.graph_data(LogSource::default(), LogOrder::default(), 0..usize::MAX, cx);
        });

        cx.run_until_parked();

        let error = repository.read_with(cx, |repo, _| {
            repo.get_graph_data(LogSource::default(), LogOrder::default())
                .and_then(|data| data.error.clone())
        });

        assert!(
            error.is_some(),
            "graph data should contain an error after initial_graph_data fails"
        );
        let error_message = error.unwrap();
        assert!(
            error_message.contains("bad default revision"),
            "error should contain the git error message, got: {}",
            error_message
        );
    }

    #[gpui::test]
    async fn test_graph_data_repopulated_from_cache_after_repo_switch(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project_a"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;
        fs.insert_tree(
            Path::new("/project_b"),
            json!({
                ".git": {},
                "other.txt": "content",
            }),
        )
        .await;

        let mut rng = StdRng::seed_from_u64(42);
        let commits = generate_random_commit_dag(&mut rng, 10, false);
        fs.set_graph_commits(Path::new("/project_a/.git"), commits.clone());

        let project = Project::test(
            fs.clone(),
            [Path::new("/project_a"), Path::new("/project_b")],
            cx,
        )
        .await;
        cx.run_until_parked();

        let (first_repository, second_repository) = project.read_with(cx, |project, cx| {
            let mut first_repository = None;
            let mut second_repository = None;

            for repository in project.repositories(cx).values() {
                let work_directory_abs_path = &repository.read(cx).work_directory_abs_path;
                if work_directory_abs_path.as_ref() == Path::new("/project_a") {
                    first_repository = Some(repository.clone());
                } else if work_directory_abs_path.as_ref() == Path::new("/project_b") {
                    second_repository = Some(repository.clone());
                }
            }

            (
                first_repository.expect("should have repository for /project_a"),
                second_repository.expect("should have repository for /project_b"),
            )
        });
        first_repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        cx.run_until_parked();

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());
        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                first_repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        // Verify initial graph data is loaded
        let initial_commit_count =
            git_graph.read_with(&*cx, |graph, _| graph.graph_data.commits.len());
        assert!(
            initial_commit_count > 0,
            "graph data should have been loaded, got 0 commits"
        );

        git_graph.update(cx, |graph, cx| {
            graph.set_repo_id(second_repository.read(cx).id, cx)
        });
        cx.run_until_parked();

        let commit_count_after_clear =
            git_graph.read_with(&*cx, |graph, _| graph.graph_data.commits.len());
        assert_eq!(
            commit_count_after_clear, 0,
            "graph_data should be cleared after switching away"
        );

        git_graph.update(cx, |graph, cx| {
            graph.set_repo_id(first_repository.read(cx).id, cx)
        });
        cx.run_until_parked();

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| git_graph.clone().into_any_element(),
        );
        cx.run_until_parked();

        // Verify graph data is reloaded from repository cache on switch back
        let reloaded_commit_count =
            git_graph.read_with(&*cx, |graph, _| graph.graph_data.commits.len());
        assert_eq!(
            reloaded_commit_count,
            commits.len(),
            "graph data should be reloaded after switching back"
        );
    }

    #[gpui::test]
    async fn test_file_history_action_uses_git_panel_and_editor_sources(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new(util::path!("/project")),
            json!({
                ".git": {},
                "tracked1.txt": "tracked 1",
                "tracked2.txt": "tracked 2",
            }),
        )
        .await;
        fs.set_status_for_repo(
            Path::new(util::path!("/project/.git")),
            &[
                ("tracked1.txt", StatusCode::Modified.worktree()),
                ("tracked2.txt", StatusCode::Modified.worktree()),
            ],
        );

        let commits = vec![Arc::new(InitialGraphCommitData {
            sha: Oid::from_bytes(&[1; 20]).unwrap(),
            parents: smallvec![],
            ref_names: vec!["HEAD".into(), "refs/heads/main".into()],
        })];
        fs.set_graph_commits(Path::new(util::path!("/project/.git")), commits);

        let project = Project::test(fs.clone(), [Path::new(util::path!("/project"))], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have active repository")
        });
        let tracked1_repo_path = RepoPath::new(&"tracked1.txt").unwrap();
        let tracked2_repo_path = RepoPath::new(&"tracked2.txt").unwrap();
        let tracked1 = repository
            .read_with(cx, |repository, cx| {
                repository.repo_path_to_project_path(&tracked1_repo_path, cx)
            })
            .expect("tracked1 should resolve to project path");
        let tracked2 = repository
            .read_with(cx, |repository, cx| {
                repository.repo_path_to_project_path(&tracked2_repo_path, cx)
            })
            .expect("tracked2 should resolve to project path");

        let workspace_window = cx.add_window(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = workspace_window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace should exist");

        let (weak_workspace, async_window_cx) = workspace_window
            .update(cx, |multi, window, cx| {
                (multi.workspace().downgrade(), window.to_async(cx))
            })
            .expect("window should be available");
        cx.background_executor.allow_parking();
        let git_panel = cx
            .foreground_executor()
            .clone()
            .block_test(crate::git_panel::GitPanel::load(
                weak_workspace,
                async_window_cx,
            ))
            .expect("git panel should load");
        cx.background_executor.forbid_parking();

        workspace_window
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace();
                workspace.update(cx, |workspace, cx| {
                    workspace.add_panel(git_panel.clone(), window, cx);
                });
            })
            .expect("workspace window should be available");
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();

        workspace_window
            .update(cx, |_, window, cx| {
                git_panel.update(cx, |panel, cx| {
                    panel.select_entry_by_path(tracked1.clone(), window, cx);
                });
                git_panel.update(cx, |panel, cx| {
                    panel.focus_handle(cx).focus(window, cx);
                });
            })
            .expect("workspace window should be available");
        cx.run_until_parked();
        workspace_window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(git::FileHistory), cx);
            })
            .expect("workspace window should be available");
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            let graphs = workspace.items_of_type::<GitGraph>(cx).collect::<Vec<_>>();
            assert_eq!(graphs.len(), 1);
            assert_eq!(
                graphs[0].read(cx).log_source,
                LogSource::Path(tracked1_repo_path.clone())
            );
        });

        workspace_window
            .update(cx, |_, window, cx| {
                git_panel.update(cx, |panel, cx| {
                    panel.select_entry_by_path(tracked1.clone(), window, cx);
                });
                git_panel.update(cx, |panel, cx| {
                    panel.focus_handle(cx).focus(window, cx);
                });
            })
            .expect("workspace window should be available");
        cx.run_until_parked();
        workspace_window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(git::FileHistory), cx);
            })
            .expect("workspace window should be available");
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            let graphs = workspace.items_of_type::<GitGraph>(cx).collect::<Vec<_>>();
            assert_eq!(graphs.len(), 1);
            assert_eq!(
                graphs[0].read(cx).log_source,
                LogSource::Path(tracked1_repo_path.clone())
            );
        });

        let tracked1_buffer = project
            .update(cx, |project, cx| project.open_buffer(tracked1.clone(), cx))
            .await
            .expect("tracked1 buffer should open");
        let tracked2_buffer = project
            .update(cx, |project, cx| project.open_buffer(tracked2.clone(), cx))
            .await
            .expect("tracked2 buffer should open");
        workspace_window
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace();
                let multibuffer = cx.new(|cx| {
                    let mut multibuffer = editor::MultiBuffer::new(language::Capability::ReadWrite);
                    multibuffer.set_excerpts_for_buffer(
                        tracked1_buffer.clone(),
                        [Default::default()..tracked1_buffer.read(cx).max_point()],
                        0,
                        cx,
                    );
                    multibuffer.set_excerpts_for_buffer(
                        tracked2_buffer.clone(),
                        [Default::default()..tracked2_buffer.read(cx).max_point()],
                        0,
                        cx,
                    );
                    multibuffer
                });
                let editor = cx.new(|cx| {
                    Editor::for_multibuffer(multibuffer, Some(project.clone()), window, cx)
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.add_item_to_active_pane(
                        Box::new(editor.clone()),
                        None,
                        true,
                        window,
                        cx,
                    );
                });
                editor.update(cx, |editor, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let second_excerpt_point = snapshot
                        .range_for_buffer(tracked2_buffer.read(cx).remote_id())
                        .expect("tracked2 excerpt should exist")
                        .start;
                    let anchor = snapshot.anchor_before(second_excerpt_point);
                    editor.change_selections(
                        editor::SelectionEffects::no_scroll(),
                        window,
                        cx,
                        |selections| {
                            selections.select_anchor_ranges([anchor..anchor]);
                        },
                    );
                    window.focus(&editor.focus_handle(cx), cx);
                });
            })
            .expect("workspace window should be available");
        cx.run_until_parked();

        workspace_window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(git::FileHistory), cx);
            })
            .expect("workspace window should be available");
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            let graphs = workspace.items_of_type::<GitGraph>(cx).collect::<Vec<_>>();
            assert_eq!(graphs.len(), 2);
            let latest = graphs
                .into_iter()
                .max_by_key(|graph| graph.entity_id())
                .expect("expected a git graph");
            assert_eq!(
                latest.read(cx).log_source,
                LogSource::Path(tracked2_repo_path)
            );
        });
    }

    #[gpui::test]
    async fn test_file_history_action_resolves_through_project_diff(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new(util::path!("/project")),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(util::path!("/project/.git")),
            &[("file.txt", "tracked".to_owned())],
        );

        let project = Project::test(fs.clone(), [Path::new(util::path!("/project"))], cx).await;
        cx.run_until_parked();

        let tracked_repo_path = RepoPath::new(&"file.txt").unwrap();

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());

        // A project diff is a `ProjectDiff` item wrapping a `SplittableEditor`, not
        // an `Editor` itself, so resolving the file-history target must go through
        // `act_as` rather than a direct downcast of the active item.
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(crate::project_diff::Diff), cx);
        });
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<crate::ProjectDiff>(cx)
                .expect("project diff should be the active item");
        });

        cx.update(|window, cx| {
            window.dispatch_action(Box::new(git::FileHistory), cx);
        });
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            let graphs = workspace.items_of_type::<GitGraph>(cx).collect::<Vec<_>>();
            assert_eq!(
                graphs.len(),
                1,
                "dispatching FileHistory from a project diff should open a git graph"
            );
            assert_eq!(
                graphs[0].read(cx).log_source,
                LogSource::Path(tracked_repo_path)
            );
        });
    }

    #[gpui::test]
    fn test_serialized_state_roundtrip(_cx: &mut TestAppContext) {
        use persistence::SerializedGitGraphState;

        let path = RepoPath::new(&"src/main.rs").unwrap();
        let sha = Oid::from_bytes(&[0xab; 20]).unwrap();

        let state = SerializedGitGraphState {
            log_source_type: Some(persistence::LOG_SOURCE_PATH),
            log_source_value: Some("src/main.rs".to_string()),
            log_order: Some(persistence::LOG_ORDER_TOPO),
            selected_sha: Some(sha.to_string()),
            search_query: Some("fix bug".to_string()),
            search_case_sensitive: Some(true),
            hidden_columns: None,
        };

        assert_eq!(
            persistence::deserialize_log_source(&state),
            LogSource::Path(path)
        );
        assert!(matches!(
            persistence::deserialize_log_order(&state),
            LogOrder::TopoOrder
        ));
        assert_eq!(
            state.selected_sha.as_deref(),
            Some(sha.to_string()).as_deref()
        );
        assert_eq!(state.search_query.as_deref(), Some("fix bug"));
        assert_eq!(state.search_case_sensitive, Some(true));

        let all_state = SerializedGitGraphState {
            log_source_type: Some(persistence::LOG_SOURCE_ALL),
            log_source_value: None,
            log_order: Some(persistence::LOG_ORDER_DATE),
            selected_sha: None,
            search_query: None,
            search_case_sensitive: None,
            hidden_columns: None,
        };
        assert_eq!(
            persistence::deserialize_log_source(&all_state),
            LogSource::All
        );
        assert!(matches!(
            persistence::deserialize_log_order(&all_state),
            LogOrder::DateOrder
        ));

        let branch_state = SerializedGitGraphState {
            log_source_type: Some(persistence::LOG_SOURCE_BRANCH),
            log_source_value: Some("refs/heads/main".to_string()),
            ..Default::default()
        };
        assert_eq!(
            persistence::deserialize_log_source(&branch_state),
            LogSource::Branch("refs/heads/main".into())
        );

        let sha_state = SerializedGitGraphState {
            log_source_type: Some(persistence::LOG_SOURCE_SHA),
            log_source_value: Some(sha.to_string()),
            ..Default::default()
        };
        assert_eq!(
            persistence::deserialize_log_source(&sha_state),
            LogSource::Sha(sha)
        );

        let empty_state = SerializedGitGraphState::default();
        assert_eq!(
            persistence::deserialize_log_source(&empty_state),
            LogSource::All
        );
        assert!(matches!(
            persistence::deserialize_log_order(&empty_state),
            LogOrder::DateOrder
        ));
    }

    #[gpui::test]
    fn test_hidden_columns_bitmask_roundtrip(_cx: &mut TestAppContext) {
        let mask = [false, true, false, true, false];
        let bits = persistence::serialize_hidden_columns(&mask);
        assert_eq!(
            persistence::deserialize_hidden_columns(bits, mask.len()),
            mask.to_vec()
        );

        assert_eq!(persistence::serialize_hidden_columns(&[false; 5]), 0);
        assert_eq!(
            persistence::deserialize_hidden_columns(0, 4),
            vec![false; 4]
        );

        // A mask saved with more columns than we restore with is truncated safely, and one
        // saved with fewer columns defaults the extra columns to visible.
        let bits = persistence::serialize_hidden_columns(&[true, false, true, false, true]);
        assert_eq!(
            persistence::deserialize_hidden_columns(bits, 4),
            vec![true, false, true, false]
        );
        assert_eq!(
            persistence::deserialize_hidden_columns(bits, 6),
            vec![true, false, true, false, true, false]
        );
    }

    #[gpui::test]
    async fn test_git_graph_state_persists_across_serialization_roundtrip(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let mut rng = StdRng::seed_from_u64(99);
        let commits = generate_random_commit_dag(&mut rng, 20, false);
        fs.set_graph_commits(Path::new("/project/.git"), commits.clone());

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak.clone(),
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| git_graph.clone().into_any_element(),
        );
        cx.run_until_parked();

        let commit_count = git_graph.read_with(&*cx, |graph, _| graph.graph_data.commits.len());
        assert!(commit_count > 0, "graph should have loaded commits, got 0");

        let target_sha = commits[5].sha;
        git_graph.update(cx, |graph, _| {
            graph.selected_entry_idx = Some(5);
        });

        let selected_sha = git_graph.read_with(&*cx, |graph, _| {
            graph
                .selected_entry_idx
                .and_then(|idx| graph.graph_data.commits.get(idx))
                .map(|c| c.data.sha.to_string())
        });
        assert_eq!(selected_sha, Some(target_sha.to_string()));

        let item_id = workspace::ItemId::from(999_u64);
        let workspace_db = cx.read(|cx| workspace::WorkspaceDb::global(cx));
        let workspace_id = workspace_db
            .next_id()
            .await
            .expect("should create workspace id");
        let db = cx.read(|cx| persistence::GitGraphsDb::global(cx));
        // Hide the "Date" column (index 2 in the non-path-history layout).
        let hidden_columns =
            persistence::serialize_hidden_columns(&[false, false, true, false, false]);
        db.save_git_graph(
            item_id,
            workspace_id,
            "/project".to_string(),
            Some(persistence::LOG_SOURCE_ALL),
            None,
            Some(persistence::LOG_ORDER_DATE),
            selected_sha.clone(),
            Some("some query".to_string()),
            Some(true),
            Some(hidden_columns),
        )
        .await
        .expect("save should succeed");

        let restored_graph = cx
            .update(|window, cx| {
                <GitGraph as workspace::SerializableItem>::deserialize(
                    project.clone(),
                    workspace_weak,
                    workspace_id,
                    item_id,
                    window,
                    cx,
                )
            })
            .await
            .expect("deserialization should succeed");
        cx.run_until_parked();

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| restored_graph.clone().into_any_element(),
        );
        cx.run_until_parked();

        let restored_commit_count =
            restored_graph.read_with(&*cx, |graph, _| graph.graph_data.commits.len());
        assert_eq!(
            restored_commit_count, commit_count,
            "restored graph should have the same number of commits"
        );

        restored_graph.read_with(&*cx, |graph, _| {
            assert_eq!(
                graph.log_source,
                LogSource::All,
                "log_source should be restored"
            );

            let restored_selected_sha = graph
                .selected_entry_idx
                .and_then(|idx| graph.graph_data.commits.get(idx))
                .map(|c| c.data.sha.to_string());
            assert_eq!(
                restored_selected_sha, selected_sha,
                "selected commit should be restored via pending_select_sha"
            );

            assert_eq!(
                graph.search_state.case_sensitive, true,
                "search case sensitivity should be restored"
            );

            assert_eq!(
                graph.column_visibility.as_slice(),
                &[false, false, true, false, false],
                "hidden columns should be restored"
            );
        });

        restored_graph.read_with(&*cx, |graph, cx| {
            let editor_text = graph.search_state.editor.read(cx).text(cx);
            assert_eq!(
                editor_text, "some query",
                "search query text should be restored in editor"
            );
        });
    }

    #[gpui::test]
    async fn test_git_graph_search_matches_commit_hash_prefix(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let first_sha = Oid::from_bytes(&[1; 20]).unwrap();
        let target_sha = Oid::from_bytes(&[2; 20]).unwrap();
        let third_sha = Oid::from_bytes(&[3; 20]).unwrap();
        let commits = vec![
            Arc::new(InitialGraphCommitData {
                sha: first_sha,
                parents: smallvec![target_sha],
                ref_names: vec!["HEAD".into(), "refs/heads/main".into()],
            }),
            Arc::new(InitialGraphCommitData {
                sha: target_sha,
                parents: smallvec![third_sha],
                ref_names: vec![],
            }),
            Arc::new(InitialGraphCommitData {
                sha: third_sha,
                parents: smallvec![],
                ref_names: vec![],
            }),
        ];
        fs.set_graph_commits(Path::new("/project/.git"), commits);
        fs.set_commit_data(
            Path::new("/project/.git"),
            [
                (
                    CommitData {
                        sha: first_sha,
                        parents: smallvec![target_sha],
                        author_name: "Author".into(),
                        author_email: "author@example.com".into(),
                        commit_timestamp: 1,
                        subject: "Add feature".into(),
                        message: "Add feature".into(),
                    },
                    false,
                ),
                (
                    CommitData {
                        sha: target_sha,
                        parents: smallvec![third_sha],
                        author_name: "Author".into(),
                        author_email: "author@example.com".into(),
                        commit_timestamp: 2,
                        subject: "Fix branch loading".into(),
                        message: "Fix branch loading".into(),
                    },
                    false,
                ),
                (
                    CommitData {
                        sha: third_sha,
                        parents: smallvec![],
                        author_name: "Author".into(),
                        author_email: "author@example.com".into(),
                        commit_timestamp: 3,
                        subject: "Update docs".into(),
                        message: "Update docs".into(),
                    },
                    false,
                ),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());
        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        git_graph.update(cx, |graph, cx| {
            graph.search_for_test("0202020".into(), cx);
        });
        cx.run_until_parked();

        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.search_matches_for_test(), vec![target_sha]);
            let selected_sha = graph
                .selected_entry_idx
                .and_then(|idx| graph.graph_data.commits.get(idx))
                .map(|commit| commit.data.sha);
            assert_eq!(selected_sha, Some(target_sha));
        });

        git_graph.update(cx, |graph, cx| {
            graph.search_for_test("docs".into(), cx);
        });
        cx.run_until_parked();

        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.search_matches_for_test(), vec![third_sha]);
        });
    }

    #[gpui::test]
    async fn test_graph_data_reloaded_after_stash_change(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let initial_head = Oid::from_bytes(&[1; 20]).unwrap();
        let initial_stash = Oid::from_bytes(&[2; 20]).unwrap();
        let updated_head = Oid::from_bytes(&[3; 20]).unwrap();
        let updated_stash = Oid::from_bytes(&[4; 20]).unwrap();

        fs.set_graph_commits(
            Path::new("/project/.git"),
            vec![
                Arc::new(InitialGraphCommitData {
                    sha: initial_head,
                    parents: smallvec![initial_stash],
                    ref_names: vec!["HEAD".into(), "refs/heads/main".into()],
                }),
                Arc::new(InitialGraphCommitData {
                    sha: initial_stash,
                    parents: smallvec![],
                    ref_names: vec!["refs/stash".into()],
                }),
            ],
        );
        fs.with_git_state(Path::new("/project/.git"), true, |state| {
            state.stash_entries = git::stash::GitStash {
                entries: vec![git::stash::StashEntry {
                    index: 0,
                    oid: initial_stash,
                    message: "initial stash".to_string(),
                    branch: Some("main".to_string()),
                    timestamp: 1,
                }]
                .into(),
            };
        })
        .unwrap();

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());
        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        let initial_shas = git_graph.read_with(&*cx, |graph, _| {
            graph
                .graph_data
                .commits
                .iter()
                .map(|commit| commit.data.sha)
                .collect::<Vec<_>>()
        });
        assert_eq!(initial_shas, vec![initial_head, initial_stash]);

        fs.set_graph_commits(
            Path::new("/project/.git"),
            vec![
                Arc::new(InitialGraphCommitData {
                    sha: updated_head,
                    parents: smallvec![updated_stash],
                    ref_names: vec!["HEAD".into(), "refs/heads/main".into()],
                }),
                Arc::new(InitialGraphCommitData {
                    sha: updated_stash,
                    parents: smallvec![],
                    ref_names: vec!["refs/stash".into()],
                }),
            ],
        );
        fs.with_git_state(Path::new("/project/.git"), true, |state| {
            state.stash_entries = git::stash::GitStash {
                entries: vec![git::stash::StashEntry {
                    index: 0,
                    oid: updated_stash,
                    message: "updated stash".to_string(),
                    branch: Some("main".to_string()),
                    timestamp: 1,
                }]
                .into(),
            };
        })
        .unwrap();

        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| git_graph.clone().into_any_element(),
        );
        cx.run_until_parked();

        let reloaded_shas = git_graph.read_with(&*cx, |graph, _| {
            graph
                .graph_data
                .commits
                .iter()
                .map(|commit| commit.data.sha)
                .collect::<Vec<_>>()
        });
        assert_eq!(reloaded_shas, vec![updated_head, updated_stash]);
    }

    #[gpui::test]
    async fn test_git_graph_row_at_position_rounding(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            serde_json::json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let mut rng = StdRng::seed_from_u64(42);
        let commits = generate_random_commit_dag(&mut rng, 10, false);
        fs.set_graph_commits(Path::new("/project/.git"), commits.clone());

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            assert!(
                graph.graph_data.commits.len() >= 10,
                "graph should load dummy commits"
            );

            let row_height = GitGraph::row_height(window, cx);
            let origin_y = px(100.0);
            graph.graph_canvas_bounds.set(Some(Bounds {
                origin: point(px(0.0), origin_y),
                size: gpui::size(px(100.0), row_height * 50.0),
            }));

            // Scroll down by half a row so the row under a position near the
            // top of the canvas is row 1 rather than row 0.
            let scroll_offset = row_height * 0.75;
            graph.table_interaction_state.update(cx, |state, _| {
                state.set_scroll_offset(point(px(0.0), -scroll_offset))
            });
            let pos_y = origin_y + row_height * 0.5;
            let absolute_calc_row = graph.row_at_position(pos_y, window, cx);

            assert_eq!(
                absolute_calc_row,
                Some(1),
                "Row calculation should yield absolute row exactly"
            );
        });
    }

    #[gpui::test]
    async fn test_focus_handle_focuses_search_editor(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            serde_json::json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            window.focus(&graph.focus_handle(cx), cx);
            assert!(
                graph
                    .search_state
                    .editor
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "focusing the git graph item should focus the search editor"
            );
        });
    }

    #[gpui::test]
    async fn test_row_height_matches_uniform_list_item_height(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    *settings.theme = ThemeSettingsContent {
                        ui_font_size: Some(12.7.into()),
                        ..Default::default()
                    }
                });
            })
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            serde_json::json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let mut rng = StdRng::seed_from_u64(99);
        let commits = generate_random_commit_dag(&mut rng, 20, false);
        fs.set_graph_commits(Path::new("/project/.git"), commits);

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| git_graph.clone().into_any_element(),
        );
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            let commit_count = graph.graph_data.commits.len();
            assert!(
                commit_count > 0,
                "need at least one commit to measure item height"
            );

            let table_state = graph.table_interaction_state.read(cx);
            let item_size = table_state.scroll_handle.0.borrow().last_item_size.expect(
                "uniform_list should have populated last_item_size after draw(); \
                     the table has not been laid out",
            );

            let measured_item_height = item_size.contents.height / commit_count as f32;
            let computed_row_height = GitGraph::row_height(window, cx);

            assert_eq!(
                computed_row_height, measured_item_height,
                "GitGraph::row_height ({}) must exactly match the height that \
                 uniform_list measured for each table row ({}). \
                 A mismatch means the canvas and table rows will drift when scrolling.",
                computed_row_height, measured_item_height,
            );
        });
    }

    #[gpui::test]
    async fn test_copy_selected_commit_tag_with_one_tag_copies_to_clipboard(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            serde_json::json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let commit_sha = Oid::from_bytes(&[1; 20]).unwrap();
        let commits = vec![Arc::new(InitialGraphCommitData {
            sha: commit_sha,
            parents: smallvec![],
            ref_names: vec![
                SharedString::from("HEAD -> main"),
                SharedString::from("origin/main"),
                SharedString::from("tag: v1.0.0"),
            ],
        })];
        fs.set_graph_commits(Path::new("/project/.git"), commits);

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            assert_eq!(graph.graph_data.commits.len(), 1);
            graph.selected_entry_idx = Some(0);
            graph.copy_selected_commit_tag(&CopyCommitTag, window, cx);
        });

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("v1.0.0".to_string())
        );
    }

    #[gpui::test]
    async fn test_copy_selected_commit_tag_with_multiple_tags_opens_picker_and_copies_selected_tag(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            serde_json::json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let commit_sha = Oid::from_bytes(&[1; 20]).unwrap();
        let commits = vec![Arc::new(InitialGraphCommitData {
            sha: commit_sha,
            parents: smallvec![],
            ref_names: vec![
                SharedString::from("HEAD -> main"),
                SharedString::from("origin/main"),
                SharedString::from("tag: v1.0.0"),
                SharedString::from("tag: v1.1.0"),
            ],
        })];
        fs.set_graph_commits(Path::new("/project/.git"), commits);

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            assert_eq!(graph.graph_data.commits.len(), 1);
            graph.selected_entry_idx = Some(0);
            graph.copy_selected_commit_tag(&CopyCommitTag, window, cx);
        });

        // Ensure that nothing has been copied at this point
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), None);

        let picker = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommitTagPicker>(cx)
                .expect("commit tag picker is not open")
                .read(cx)
                .picker
                .clone()
        });

        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.selected_index, 0);
            assert_eq!(
                picker.delegate.tag_names,
                [SharedString::from("v1.0.0"), SharedString::from("v1.1.0")]
            );
        });

        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("v1.0.0".to_string())
        );
    }

    #[gpui::test]
    async fn test_open_at_commit_reuses_loaded_graph(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({ ".git": {}, "file.txt": "content" }),
        )
        .await;

        let first_sha = Oid::from_bytes(&[1; 20]).expect("valid commit SHA");
        let second_sha = Oid::from_bytes(&[2; 20]).expect("valid commit SHA");
        fs.set_graph_commits(
            Path::new("/project/.git"),
            vec![
                Arc::new(InitialGraphCommitData {
                    sha: second_sha,
                    parents: smallvec![first_sha],
                    ref_names: vec!["HEAD -> main".into()],
                }),
                Arc::new(InitialGraphCommitData {
                    sha: first_sha,
                    parents: smallvec![],
                    ref_names: Vec::new(),
                }),
            ],
        );
        fs.set_commit_data(
            Path::new("/project/.git"),
            [first_sha, second_sha].map(|sha| {
                (
                    CommitData {
                        sha,
                        parents: smallvec![],
                        author_name: "Author".into(),
                        author_email: "author@example.com".into(),
                        commit_timestamp: 1_700_000_000,
                        subject: "Commit subject".into(),
                        message: "Commit message".into(),
                    },
                    false,
                )
            }),
        );

        let project = Project::test(fs, [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace.downgrade(),
                None,
                window,
                cx,
            )
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        git_graph.update(cx, |graph, cx| {
            graph.select_commit_by_sha(first_sha, cx);
        });
        cx.run_until_parked();
        git_graph.update(cx, |graph, cx| {
            graph.select_commit_by_sha(second_sha, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            open_or_reuse_graph(
                workspace,
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                LogSource::All,
                Some(first_sha.to_string()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(1));
        });
    }

    #[gpui::test]
    async fn test_go_back_from_commit_view_returns_to_git_graph(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({ ".git": {}, "file.txt": "content" }),
        )
        .await;

        let first_sha = Oid::from_bytes(&[1; 20]).expect("valid commit SHA");
        fs.set_graph_commits(
            Path::new("/project/.git"),
            vec![Arc::new(InitialGraphCommitData {
                sha: first_sha,
                parents: smallvec![],
                ref_names: vec!["HEAD -> main".into()],
            })],
        );
        fs.set_commit_data(
            Path::new("/project/.git"),
            [(
                CommitData {
                    sha: first_sha,
                    parents: smallvec![],
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp: 1_700_000_000,
                    subject: "Commit subject".into(),
                    message: "Commit message".into(),
                },
                false,
            )],
        );

        let project = Project::test(fs, [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        // Open a file first, so there's something in nav history before the Git Graph tab.
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(Path::new("/project/file.txt"), cx)
            })
            .await
            .expect("file should open");
        let buffer_editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer, Some(project.clone()), window, cx)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(buffer_editor.clone()),
                None,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace.downgrade(),
                None,
                window,
                cx,
            )
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        git_graph.update(cx, |graph, cx| {
            graph.select_commit_by_sha(first_sha, cx);
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            graph.open_selected_commit_view(window, cx);
        });
        cx.run_until_parked();

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        pane.read_with(cx, |pane, _cx| {
            assert!(
                pane.active_item()
                    .and_then(|item| item.downcast::<CommitView>())
                    .is_some(),
                "expected the commit diff view to be active after opening a commit"
            );
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.navigate_backward(&Default::default(), window, cx);
        });
        cx.run_until_parked();

        pane.read_with(cx, |pane, _cx| {
            let active_git_graph = pane
                .active_item()
                .and_then(|item| item.downcast::<GitGraph>());
            assert_eq!(
                active_git_graph,
                Some(git_graph.clone()),
                "Go Back from the commit diff view should return to the Git Graph view"
            );
        });
    }

    #[gpui::test]
    async fn test_git_graph_navigation(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            serde_json::json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let mut rng = StdRng::seed_from_u64(42);
        let commits = generate_random_commit_dag(&mut rng, 10, false);
        fs.set_graph_commits(Path::new("/project/.git"), commits);

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            graph.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| multi_workspace.clone().into_any_element(),
        );
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            graph.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();

        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.graph_data.commits.len(), 10);
        });
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, None);
        });

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_first(&menu::SelectFirst, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(0));
        });

        let scroll_step = git_graph.update_in(cx, |graph, window, cx| {
            (graph.visible_row_count(window, cx) / 2).max(1)
        });

        cx.dispatch_action(ScrollDown);
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(scroll_step));
        });

        cx.dispatch_action(ScrollUp);
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(0));
        });

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_next(&menu::SelectNext, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(1));
        });

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_prev(&menu::SelectPrevious, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(0));
        });

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_last(&menu::SelectLast, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(9));
        });

        cx.dispatch_action(ScrollDown);
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(9));
        });

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_next(&menu::SelectNext, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(9));
        });

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_prev(&menu::SelectPrevious, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(8));
        });

        git_graph.update(cx, |graph, cx| {
            graph.selected_entry_idx = None;
            cx.notify();
        });
        cx.run_until_parked();
        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_prev(&menu::SelectPrevious, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(0));
        });

        git_graph.update(cx, |graph, cx| {
            graph.selected_entry_idx = None;
            cx.notify();
        });
        cx.run_until_parked();
        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_next(&menu::SelectNext, window, cx);
        });
        cx.run_until_parked();
        git_graph.read_with(&*cx, |graph, _| {
            assert_eq!(graph.selected_entry_idx, Some(0));
        });
    }

    #[gpui::test]
    async fn test_global_git_command_task_runs_from_context_menu(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let commit_sha = Oid::try_from("abcdef1234567890abcdef1234567890abcdef12")
            .expect("commit SHA should be valid");
        fs.set_graph_commits(
            Path::new("/project/.git"),
            vec![Arc::new(InitialGraphCommitData {
                sha: commit_sha,
                parents: SmallVec::new(),
                ref_names: Vec::new(),
            })],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have an active repository")
        });
        let task_inventory = project.read_with(cx, |project, cx| {
            project
                .task_store()
                .read(cx)
                .task_inventory()
                .cloned()
                .expect("project should have a task inventory")
        });

        task_inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(
                    TaskSettingsLocation::Global(Path::new("/tasks.json")),
                    Some(
                        &serde_json::to_string(&json!([
                            // Tagged global task that should be scheduled from the Git graph context menu.
                            {
                                "label": "Git Show $ZED_GIT_SHA_SHORT",
                                "command": "git",
                                "args": ["show", "$ZED_GIT_SHA"],
                                "cwd": "$ZED_GIT_REPOSITORY_PATH",
                                "env": {
                                    "REPOSITORY": "$ZED_GIT_REPOSITORY_NAME",
                                },
                                "tags": [GIT_COMMAND_TASK_TAG],
                            },
                            // Untagged task that should not appear in the Git graph context menu.
                            {
                                "label": "Git Status",
                                "command": "git",
                                "args": ["status"],
                            },
                            // Tagged task that still should not appear because Git graph task contexts
                            // do not provide editor-specific variables.
                            {
                                "label": "Print File $ZED_FILE",
                                "command": "echo",
                                "args": ["$ZED_FILE"],
                                "tags": [GIT_COMMAND_TASK_TAG],
                            },
                        ]))
                        .expect("tasks JSON should serialize"),
                    ),
                )
                .expect("tasks should parse");
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
        let workspace_weak = workspace.downgrade();

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |git_graph, window, cx| {
            assert_eq!(git_graph.graph_data.commits.len(), 1);
            git_graph.deploy_entry_context_menu(point(px(20.), px(20.)), 0, None, window, cx);
        });
        cx.run_until_parked();

        let context_menu = git_graph.read_with(&*cx, |git_graph, _| {
            git_graph
                .context_menu
                .as_ref()
                .expect("context menu should be open")
                .menu
                .clone()
        });
        context_menu.update_in(cx, |context_menu, window, cx| {
            context_menu
                .select_last(window, cx)
                .expect("custom Git task should be selectable");
            context_menu.confirm(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();

        let (task_source_kind, resolved_task) = task_inventory.read_with(&*cx, |inventory, _| {
            inventory
                .last_scheduled_task(None)
                .expect("custom Git task should be scheduled")
        });

        assert!(
            matches!(task_source_kind, TaskSourceKind::AbsPath { .. }),
            "scheduled task should come from global tasks"
        );
        assert_eq!(resolved_task.resolved_label, "Git Show abcdef1");
        assert_eq!(resolved_task.resolved.command, Some("git".to_string()));
        assert_eq!(
            resolved_task.resolved.args,
            vec![
                "show".to_string(),
                "abcdef1234567890abcdef1234567890abcdef12".to_string(),
            ]
        );
        assert_eq!(
            resolved_task.resolved.cwd,
            Some(Path::new("/project").to_path_buf())
        );
        assert_eq!(
            resolved_task.resolved.env.get("REPOSITORY"),
            Some(&"project".to_string())
        );
    }

    #[gpui::test]
    async fn test_global_git_command_task_runs_from_ref_context_menu(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;

        let commit_sha = Oid::try_from("abcdef1234567890abcdef1234567890abcdef12")
            .expect("commit SHA should be valid");
        fs.set_graph_commits(
            Path::new("/project/.git"),
            vec![Arc::new(InitialGraphCommitData {
                sha: commit_sha,
                parents: SmallVec::new(),
                ref_names: vec!["HEAD -> feature-x".into()],
            })],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have an active repository")
        });
        let task_inventory = project.read_with(cx, |project, cx| {
            project
                .task_store()
                .read(cx)
                .task_inventory()
                .cloned()
                .expect("project should have a task inventory")
        });

        task_inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(
                    TaskSettingsLocation::Global(Path::new("/tasks.json")),
                    Some(
                        &serde_json::to_string(&json!([
                            {
                                "label": "Check out $ZED_GIT_REF",
                                "command": "git",
                                "args": ["checkout", "$ZED_GIT_REF"],
                                "cwd": "$ZED_GIT_REPOSITORY_PATH",
                                "tags": [GIT_COMMAND_TASK_TAG],
                            },
                        ]))
                        .expect("tasks JSON should serialize"),
                    ),
                )
                .expect("tasks should parse");
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
        let workspace_weak = workspace.downgrade();

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |git_graph, window, cx| {
            assert_eq!(git_graph.graph_data.commits.len(), 1);
            git_graph.deploy_entry_context_menu(
                point(px(20.), px(20.)),
                0,
                Some("feature-x".into()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let context_menu = git_graph.read_with(&*cx, |git_graph, _| {
            git_graph
                .context_menu
                .as_ref()
                .expect("context menu should be open")
                .menu
                .clone()
        });
        context_menu.update_in(cx, |context_menu, window, cx| {
            context_menu
                .select_last(window, cx)
                .expect("custom Git task should be selectable");
            context_menu.confirm(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();

        let (_task_source_kind, resolved_task) = task_inventory.read_with(&*cx, |inventory, _| {
            inventory
                .last_scheduled_task(None)
                .expect("custom Git task should be scheduled")
        });

        assert_eq!(resolved_task.resolved_label, "Check out feature-x");
        assert_eq!(
            resolved_task.resolved.args,
            vec!["checkout".to_string(), "feature-x".to_string()]
        );
    }

    #[test]
    fn test_ref_name_from_decoration() {
        assert_eq!(
            GitGraph::ref_name_from_decoration("HEAD -> main"),
            Some("main".into())
        );
        assert_eq!(
            GitGraph::ref_name_from_decoration("main"),
            Some("main".into())
        );
        assert_eq!(
            GitGraph::ref_name_from_decoration("origin/main"),
            Some("origin/main".into())
        );
        assert_eq!(
            GitGraph::ref_name_from_decoration("tag: v1.0"),
            Some("v1.0".into())
        );
        assert_eq!(GitGraph::ref_name_from_decoration("HEAD"), None);
    }

    #[gpui::test]
    async fn test_commit_message_rendered_as_markdown(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({ ".git": {}, "file.txt": "content" }),
        )
        .await;

        let commit_sha = Oid::from_bytes(&[1; 20]).unwrap();
        let commits = vec![Arc::new(InitialGraphCommitData {
            sha: commit_sha,
            parents: smallvec![],
            ref_names: vec!["HEAD -> main".into()],
        })];
        fs.set_graph_commits(Path::new("/project/.git"), commits);
        fs.set_commit_data(
            Path::new("/project/.git"),
            [(
                CommitData {
                    sha: commit_sha,
                    parents: smallvec![],
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp: 1_700_000_000,
                    subject: "Fix crash".into(),
                    message: "Fix crash\n\nThis fixes a crash that occurred when...".into(),
                },
                false,
            )],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        // Select the commit to trigger loading the commit message
        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_first(&menu::SelectFirst, window, cx);
        });
        cx.run_until_parked();

        // Verify the commit message was loaded as markdown
        git_graph.read_with(&*cx, |graph, app| {
            let message = graph
                .selected_commit_message
                .as_ref()
                .expect("selected_commit_message should be Some");
            assert_eq!(message.sha, commit_sha);
            let source = message.message.read_with(app, |m, _| m.source().to_owned());
            assert!(source.contains("Fix crash"));
            assert!(source.contains("This fixes a crash"));
        });
    }

    #[gpui::test]
    async fn test_long_commit_message_is_constrained_to_scroll_viewport(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({ ".git": {}, "file.txt": "content" }),
        )
        .await;

        let commit_sha = Oid::from_bytes(&[1; 20]).expect("commit SHA should be valid");
        let commits = vec![Arc::new(InitialGraphCommitData {
            sha: commit_sha,
            parents: smallvec![],
            ref_names: vec!["HEAD -> main".into()],
        })];
        fs.set_graph_commits(Path::new("/project/.git"), commits);

        let message = (0..40)
            .map(|line_number| {
                format!(
                    "Line {line_number}: This commit message is long enough to require scrolling."
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        fs.set_commit_data(
            Path::new("/project/.git"),
            [(
                CommitData {
                    sha: commit_sha,
                    parents: smallvec![],
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp: 1_700_000_000,
                    subject: "Long commit message".into(),
                    message: message.into(),
                },
                false,
            )],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());
        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_first(&menu::SelectFirst, window, cx);
        });
        cx.run_until_parked();

        git_graph.update(cx, |graph, cx| {
            graph.selected_commit_diff = Some(CommitDiff {
                files: vec![CommitFile {
                    path: RepoPath::new("file.txt").expect("repository path should be valid"),
                    old_text: Some("content".into()),
                    new_text: Some("updated content".into()),
                    is_binary: false,
                }],
                is_shallow_boundary: false,
            });
            graph.selected_commit_diff_stats = Some((1, 1));
            cx.notify();
        });

        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1200.), px(800.)),
            |_, _| git_graph.clone().into_any_element(),
        );
        cx.run_until_parked();

        let (message_scroll_handle, changed_files_scroll_handle) =
            git_graph.read_with(&*cx, |graph, _| {
                (
                    graph
                        .selected_commit_message
                        .as_ref()
                        .expect("selected commit message should be loaded")
                        .scroll_handle
                        .clone(),
                    graph.changed_files_scroll_handle.clone(),
                )
            });
        let maximum_message_height = git_graph.update_in(cx, |_, window, cx| {
            editor::hover_markdown_style(window, cx)
                .base_text_style
                .line_height_in_pixels(window.rem_size())
                * 12.
        });
        let message_bounds = message_scroll_handle.bounds();
        let changed_files_bounds = changed_files_scroll_handle.0.borrow().base_handle.bounds();

        assert!(
            message_bounds.size.height <= maximum_message_height,
            "commit message viewport height ({}) should not exceed its maximum ({})",
            message_bounds.size.height,
            maximum_message_height,
        );
        assert!(
            message_scroll_handle.max_offset().y > px(0.),
            "long commit message should be scrollable"
        );
        assert!(
            message_bounds.bottom() <= changed_files_bounds.top(),
            "commit message viewport {message_bounds:?} should not overlap changed files {changed_files_bounds:?}"
        );
    }

    #[gpui::test]
    async fn test_commit_message_not_reloaded_for_same_sha(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({ ".git": {}, "file.txt": "content" }),
        )
        .await;

        let commit_sha = Oid::from_bytes(&[1; 20]).unwrap();
        let commits = vec![Arc::new(InitialGraphCommitData {
            sha: commit_sha,
            parents: smallvec![],
            ref_names: vec!["HEAD -> main".into()],
        })];
        fs.set_graph_commits(Path::new("/project/.git"), commits);
        fs.set_commit_data(
            Path::new("/project/.git"),
            [(
                CommitData {
                    sha: commit_sha,
                    parents: smallvec![],
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp: 1_700_000_000,
                    subject: "Fix crash".into(),
                    message: "Fix crash\n\nBody text.".into(),
                },
                false,
            )],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace_weak =
            multi_workspace.read_with(&*cx, |multi, _| multi.workspace().downgrade());

        let git_graph = cx.new_window_entity(|window, cx| {
            GitGraph::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                workspace_weak,
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        // Select the commit to load the message
        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_first(&menu::SelectFirst, window, cx);
        });
        cx.run_until_parked();

        // Verify message is loaded
        let message_entity_id = git_graph.read_with(&*cx, |graph, _| {
            graph
                .selected_commit_message
                .as_ref()
                .map(|m| m.message.entity_id())
        });
        assert!(message_entity_id.is_some());

        // Select the same commit again to trigger the early-return logic
        git_graph.update_in(cx, |graph, window, cx| {
            graph.select_first(&menu::SelectFirst, window, cx);
        });
        cx.run_until_parked();

        // Verify the message entity is the same (not replaced)
        git_graph.read_with(&*cx, |graph, _| {
            let new_entity_id = graph
                .selected_commit_message
                .as_ref()
                .map(|m| m.message.entity_id());
            assert_eq!(message_entity_id, new_entity_id);
        });
    }
}
