use super::{
    ChangedFileEntry, ChangedFileTreeEntry, GraphData, GraphViewport, accent_colors_count,
    build_changed_file_tree_entries,
};
use crate::commit_view::{CommitView, CommitViewOptions};
use anyhow::{Context as _, Result, ensure};
use collections::{BTreeMap, HashMap, HashSet};
use editor::{Editor, EditorEvent};
use git::{
    Oid,
    repository::{InitialGraphCommitData, RepoPath, commit_hash_search_query},
};
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, ScrollStrategy, Task,
    UniformListScrollHandle, WeakEntity, actions, uniform_list,
};
use project::git_store::{GitStore, GitStoreEvent, Repository, RepositoryEvent};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use ui::{
    ContextMenu, ContextMenuSubmenu, PopoverMenu, RedistributableColumnsState, TableResizeBehavior,
    Tooltip, WithScrollbar, bind_redistributable_columns, prelude::*, redistribute_hidden_widths,
    render_redistributable_columns_resize_handles, table_row::TableRow,
};
use util::{ResultExt, command::new_command};
use workspace::{
    Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};

actions!(android, [ToggleStudioGitLog, ToggleGitLogFavorite]);

const PAGE: usize = 400;

#[derive(Default, Clone)]
struct Filters {
    reference: Option<SharedString>,
    text: String,
    author: String,
    author_me: bool,
    path: String,
    since: Option<String>,
    until: Option<String>,
    regex: bool,
    match_case: bool,
}

#[derive(Clone)]
struct Commit {
    graph: Arc<InitialGraphCommitData>,
    subject: SharedString,
    message: SharedString,
    author: SharedString,
    email: SharedString,
    date: SharedString,
}

async fn git(binary: &Path, root: &Path, args: &[String]) -> Result<String> {
    let output = new_command(binary)
        .current_dir(root)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn history(
    binary: &Path,
    root: &Path,
    filters: Filters,
    limit: usize,
) -> Result<(Vec<Commit>, bool)> {
    let mut args = vec![
        "log".into(),
        "--no-color".into(),
        "--no-show-signature".into(),
        "--topo-order".into(),
    ];
    let author_filter = if filters.author_me {
        let identity = git(binary, root, &["var".into(), "GIT_AUTHOR_IDENT".into()]).await?;
        let (_, email) = identity
            .split_once('<')
            .context("Missing Git author email")?;
        let (email, _) = email.split_once('>').context("Missing Git author email")?;
        format!("<{email}>")
    } else {
        filters.author
    };
    let hash = (!filters.regex)
        .then(|| commit_hash_search_query(&filters.text))
        .flatten();
    let search_text = !filters.text.is_empty() && hash.is_none();
    if !author_filter.is_empty() || search_text {
        args.push(
            if filters.regex {
                "--extended-regexp"
            } else {
                "--fixed-strings"
            }
            .into(),
        );
    }
    if !author_filter.is_empty() {
        let pattern = if filters.regex {
            author_filter
                .chars()
                .flat_map(|character| {
                    let escape = "\\.^$|?*+()[]{}".contains(character);
                    escape.then_some('\\').into_iter().chain(Some(character))
                })
                .collect::<String>()
        } else {
            author_filter.clone()
        };
        args.push(format!("--author={pattern}"));
    }
    if let Some(since) = &filters.since {
        args.push(format!("--since={since}"));
    }
    if let Some(until) = &filters.until {
        args.push(format!("--until={until}"));
    }
    if search_text {
        if !filters.match_case {
            args.push("--regexp-ignore-case".into());
        }
        args.push(format!("--grep={}", filters.text));
    }
    let mut revisions = if let Some(reference) = filters.reference {
        vec![reference.to_string()]
    } else {
        [
            "--ignore-missing",
            "--branches",
            "--remotes",
            "--tags",
            "HEAD",
        ]
        .map(String::from)
        .to_vec()
    };
    revisions.push("--".into());
    if !filters.path.is_empty() {
        revisions.push(filters.path);
    }

    if let Some(prefix) = hash {
        // Resolve prefixes inside the filtered history, including path and branch constraints.
        let mut hashes = args.clone();
        hashes.push("--format=%H".into());
        hashes.extend(revisions);
        let matches = git(binary, root, &hashes).await?;
        let prefix = prefix.to_ascii_lowercase();
        revisions = matches
            .lines()
            .filter(|oid| oid.starts_with(&prefix))
            .map(String::from)
            .collect();
        if revisions.is_empty() {
            return Ok((Vec::new(), false));
        }
        args = vec![
            "log".into(),
            "--no-walk".into(),
            "--no-show-signature".into(),
        ];
        revisions.push("--".into());
    }
    args.extend([
        "-z".into(),
        "--decorate=short".into(),
        "--date=format-local:%Y/%m/%d %H:%M".into(),
        "--format=%H%x00%P%x00%s%x00%an%x00%ae%x00%cd%x00%D%x00%B".into(),
    ]);
    let batch_size = limit + 1;
    let mut commits = Vec::new();
    let mut skipped = 0;
    loop {
        let mut batch_args = args.clone();
        batch_args.push(format!("--max-count={batch_size}"));
        if skipped > 0 {
            batch_args.push(format!("--skip={skipped}"));
        }
        batch_args.extend(revisions.iter().cloned());
        let data = git(binary, root, &batch_args).await?;
        let mut fields = data.split_terminator('\0');
        let mut batch_count = 0;
        while let Some(sha) = fields.next() {
            batch_count += 1;
            let mut next = || fields.next().context("Incomplete Git log record");
            let parents = next()?
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<_, _>>()?;
            let subject = next()?.to_owned().into();
            let author: SharedString = next()?.to_owned().into();
            let email: SharedString = next()?.to_owned().into();
            let date = next()?.to_owned().into();
            let refs = next()?
                .split(", ")
                .filter(|name| !name.is_empty())
                .map(|s| s.to_owned().into())
                .collect();
            let message = next()?.trim_end().to_owned().into();
            // Git's case-insensitive message search also affects --author.
            if !author_filter.is_empty() && !format!("{author} <{email}>").contains(&author_filter)
            {
                continue;
            }
            commits.push(Commit {
                graph: Arc::new(InitialGraphCommitData {
                    sha: sha.parse()?,
                    parents,
                    ref_names: refs,
                }),
                subject,
                author,
                email,
                date,
                message,
            });
            if commits.len() > limit {
                break;
            }
        }
        if commits.len() > limit || batch_count < batch_size {
            break;
        }
        skipped += batch_count;
    }
    let more = commits.len() > limit;
    commits.truncate(limit);
    Ok((commits, more))
}

#[derive(Clone)]
enum RefRow {
    Group(String, usize),
    Reference(String, Option<SharedString>, usize),
}

pub struct StudioGitLog {
    store: Entity<GitStore>,
    workspace: WeakEntity<Workspace>,
    repository: Option<Entity<Repository>>,
    focus: FocusHandle,
    active: bool,
    dirty: bool,
    filters: Filters,
    text: Entity<Editor>,
    author: Entity<Editor>,
    path: Entity<Editor>,
    ref_search: Entity<Editor>,
    date_from: Entity<Editor>,
    date_to: Entity<Editor>,
    panes: Entity<RedistributableColumnsState>,
    columns: Entity<RedistributableColumnsState>,
    show_author: bool,
    show_path: bool,
    show_date: bool,
    date_error: Option<String>,
    show_refs: bool,
    refs: Vec<String>,
    favorite_overrides: HashMap<String, bool>,
    collapsed: HashSet<String>,
    commits: Vec<Commit>,
    graph: GraphData,
    selected: Option<usize>,
    files: Vec<ChangedFileEntry>,
    expanded: HashMap<RepoPath, bool>,
    file_rows: Vec<ChangedFileTreeEntry>,
    containing: String,
    details_error: Option<String>,
    details_pending: bool,
    error: Option<String>,
    refs_error: Option<String>,
    loading: bool,
    limit: usize,
    more: bool,
    scroll: UniformListScrollHandle,
    file_scroll: UniformListScrollHandle,
    history_task: Option<Task<()>>,
    details_task: Option<Task<()>>,
    refs_task: Option<Task<()>>,
}

fn tag_icon() -> Icon {
    Icon::from_path("icons/git_ref_tag.svg").size(IconSize::Small)
}

impl StudioGitLog {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = workspace.project().read(cx).git_store().clone();
        cx.subscribe(&store, |this, _, event, cx| {
            if matches!(
                event,
                GitStoreEvent::ActiveRepositoryChanged(_)
                    | GitStoreEvent::RepositoryRemoved(_)
                    | GitStoreEvent::RepositoryAdded
                    | GitStoreEvent::RepositoryUpdated(
                        _,
                        RepositoryEvent::HeadChanged
                            | RepositoryEvent::BranchListChanged
                            | RepositoryEvent::TagsChanged,
                        true
                    )
            ) {
                this.dirty = true;
                if this.active {
                    this.sync(cx);
                }
            }
        })
        .detach();
        let mut editor = |placeholder| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(placeholder, window, cx);
                editor
            })
        };
        let text = editor("Text or hash");
        let author = editor("Author name or email");
        let path = editor("Repository-relative path");
        let ref_search = editor("");
        let date_from = editor("From YYYY-MM-DD");
        let date_to = editor("To YYYY-MM-DD");
        cx.subscribe(&text, |this, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.filters.text = this.text.read(cx).text(cx);
                this.reset_query(cx);
            }
        })
        .detach();
        cx.subscribe(&author, |this, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) && this.show_author {
                this.filters.author_me = false;
                this.filters.author = this.author.read(cx).text(cx);
                this.reset_query(cx);
            }
        })
        .detach();
        cx.subscribe(&path, |this, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.filters.path = this.path.read(cx).text(cx);
                this.reset_query(cx);
            }
        })
        .detach();
        cx.subscribe(&ref_search, |_, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                cx.notify();
            }
        })
        .detach();
        let mut layout = |widths: &[f32], minimums: &[f32]| {
            let state = cx.new(|_| {
                RedistributableColumnsState::new(
                    widths.len(),
                    widths
                        .iter()
                        .copied()
                        .map(gpui::DefiniteLength::Fraction)
                        .collect(),
                    minimums
                        .iter()
                        .copied()
                        .map(TableResizeBehavior::MinSize)
                        .collect(),
                )
            });
            cx.observe(&state, |_, _, cx| cx.notify()).detach();
            state
        };
        let panes = layout(&[0.24, 0.49, 0.27], &[0.10, 0.32, 0.13]);
        let columns = layout(&[0.48, 0.12, 0.40], &[0.21, 0.06, 0.10]);
        Self {
            store,
            workspace: workspace.weak_handle(),
            repository: None,
            focus: cx.focus_handle(),
            active: false,
            dirty: true,
            filters: Filters::default(),
            text,
            author,
            path,
            ref_search,
            date_from,
            date_to,
            panes,
            columns,
            show_author: false,
            show_path: false,
            show_date: false,
            date_error: None,
            show_refs: true,
            refs: Vec::new(),
            favorite_overrides: Default::default(),
            collapsed: Default::default(),
            commits: Vec::new(),
            graph: GraphData::new(accent_colors_count(cx.theme().accents())),
            selected: None,
            files: Vec::new(),
            expanded: Default::default(),
            file_rows: Vec::new(),
            containing: String::new(),
            details_error: None,
            details_pending: false,
            error: None,
            refs_error: None,
            loading: false,
            limit: PAGE,
            more: false,
            scroll: UniformListScrollHandle::new(),
            file_scroll: UniformListScrollHandle::new(),
            history_task: None,
            details_task: None,
            refs_task: None,
        }
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let repo = self.store.read(cx).active_repository();
        if repo != self.repository {
            self.repository = repo;
            self.history_task = None;
            self.refs_task = None;
            self.clear_selection();
            self.refs.clear();
            self.favorite_overrides.clear();
            self.commits.clear();
            self.graph.clear();
            self.filters.reference = None;
            self.limit = PAGE;
            self.error = None;
            self.refs_error = None;
            self.loading = false;
            self.more = false;
        }
        self.dirty = false;
        let Some(repo) = &self.repository else {
            cx.notify();
            return;
        };
        let root = repo.read(cx).work_directory_abs_path.clone();
        let binary = repo.read(cx).git_binary_path(cx);
        self.refs_task = Some(cx.spawn(async move |this, cx| {
            let binary = binary.await.unwrap_or_else(|| PathBuf::from("git"));
            let result = git(
                &binary,
                &root,
                &[
                    "for-each-ref".into(),
                    "--format=%(refname)".into(),
                    "refs/heads".into(),
                    "refs/remotes".into(),
                    "refs/tags".into(),
                ],
            )
            .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(refs) => {
                        this.refs = refs.lines().map(String::from).collect();
                        this.refs_error = None;
                        if this.filters.reference.as_ref().is_some_and(|r| {
                            r != "HEAD" && !this.refs.iter().any(|name| name == r.as_str())
                        }) {
                            this.filters.reference = None;
                            this.reset_query(cx);
                        }
                    }
                    Err(error) => this.refs_error = Some(error.to_string()),
                }
                cx.notify();
            })
            .log_err();
        }));
        self.reload(cx);
    }

    fn reset_query(&mut self, cx: &mut Context<Self>) {
        self.limit = PAGE;
        self.clear_selection();
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.reload(cx);
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = &self.repository else { return };
        let root = repo.read(cx).work_directory_abs_path.clone();
        let binary = repo.read(cx).git_binary_path(cx);
        let filters = self.filters.clone();
        let limit = self.limit;
        let extending = self.more && limit > self.commits.len();
        self.loading = true;
        self.error = None;
        self.history_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let binary = binary.await.unwrap_or_else(|| PathBuf::from("git"));
            let result = cx
                .background_spawn(async move { history(&binary, &root, filters, limit).await })
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                let previous = this
                    .selected
                    .and_then(|i| this.commits.get(i))
                    .map(|c| c.graph.sha);
                this.graph.clear();
                this.commits.clear();
                this.more = false;
                match result {
                    Ok((commits, more)) => {
                        // A grep or path filter can omit parents. Only draw edges between actual visible commits.
                        let visible: HashSet<Oid> = commits.iter().map(|c| c.graph.sha).collect();
                        let nodes = commits
                            .iter()
                            .map(|c| {
                                Arc::new(InitialGraphCommitData {
                                    sha: c.graph.sha,
                                    parents: c
                                        .graph
                                        .parents
                                        .iter()
                                        .copied()
                                        .filter(|p| visible.contains(p))
                                        .collect(),
                                    ref_names: c.graph.ref_names.clone(),
                                })
                            })
                            .collect::<Vec<_>>();
                        this.graph.add_commits(&nodes);
                        this.more = more;
                        this.commits = commits;
                        let index = previous.and_then(|sha| {
                            this.commits
                                .iter()
                                .position(|commit| commit.graph.sha == sha)
                        });
                        if extending && index.is_some() {
                            this.selected = index;
                        } else {
                            this.clear_selection();
                            this.select(index.unwrap_or(0), cx);
                        }
                    }
                    Err(error) => {
                        this.clear_selection();
                        this.error = Some(error.to_string());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn clear_selection(&mut self) {
        self.details_task = None;
        self.selected = None;
        self.files.clear();
        self.file_rows.clear();
        self.expanded.clear();
        self.containing.clear();
        self.details_error = None;
        self.details_pending = false;
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.selected == Some(index) {
            return;
        }
        let Some(sha) = self.commits.get(index).map(|c| c.graph.sha.to_string()) else {
            return;
        };
        self.clear_selection();
        let Some(repo) = self.repository.clone() else {
            return;
        };
        self.selected = Some(index);
        self.details_pending = true;
        self.file_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        let diff = repo.update(cx, |repo, cx| repo.load_commit_diff(sha.clone(), false, cx));
        let binary = repo.read(cx).git_binary_path(cx);
        let root = repo.read(cx).work_directory_abs_path.clone();
        self.details_task = Some(cx.spawn(async move |this, cx| {
            let result = diff.await;
            this.update(cx, |this, cx| {
                this.details_pending = false;
                match result {
                    Ok(diff) => {
                        this.files = diff
                            .files
                            .iter()
                            .map(|file| ChangedFileEntry::from_commit_file(file, cx))
                            .collect();
                        this.file_rows =
                            build_changed_file_tree_entries(this.files.clone(), &this.expanded);
                    }
                    Err(error) => this.details_error = Some(error.to_string()),
                }
                cx.notify();
            })
            .log_err();
            let binary = binary.await.unwrap_or_else(|| PathBuf::from("git"));
            let refs = git(
                &binary,
                &root,
                &[
                    "for-each-ref".into(),
                    format!("--contains={sha}"),
                    "--format=%(refname:short)".into(),
                    "refs/heads".into(),
                    "refs/remotes".into(),
                ],
            )
            .await;
            this.update(cx, |this, cx| {
                this.containing = match refs {
                    Ok(refs) => refs.lines().collect::<Vec<_>>().join(", "),
                    Err(error) => format!("Could not load branches: {error}"),
                };
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn open(&self, window: &mut Window, cx: &mut App) {
        if let Some((commit, repo)) = self
            .selected
            .and_then(|i| self.commits.get(i))
            .zip(self.repository.as_ref())
        {
            CommitView::open(
                commit.graph.sha.to_string(),
                repo.downgrade(),
                self.workspace.clone(),
                CommitViewOptions::default(),
                window,
                cx,
            );
        }
    }

    fn reference_rows(&self, cx: &App) -> Vec<RefRow> {
        let query = self.ref_search.read(cx).text(cx).to_lowercase();
        let mut rows = vec![RefRow::Reference(
            "HEAD (Current Branch)".into(),
            Some("HEAD".into()),
            0,
        )];
        for (group, prefix) in [
            ("Local", "refs/heads/"),
            ("Remote", "refs/remotes/"),
            ("Tags", "refs/tags/"),
        ] {
            rows.push(RefRow::Group(group.into(), 0));
            if query.is_empty() && self.collapsed.contains(group) {
                continue;
            }
            let mut remotes = BTreeMap::<&str, Vec<RefRow>>::new();
            for reference in &self.refs {
                let Some(name) = reference.strip_prefix(prefix) else {
                    continue;
                };
                if !name.to_lowercase().contains(&query) {
                    continue;
                }
                if group == "Remote"
                    && let Some((remote, branch)) = name.split_once('/')
                {
                    remotes.entry(remote).or_default().push(RefRow::Reference(
                        branch.into(),
                        Some(reference.clone().into()),
                        2,
                    ));
                } else {
                    rows.push(RefRow::Reference(
                        name.into(),
                        Some(reference.clone().into()),
                        1,
                    ));
                }
            }
            for (remote, branches) in remotes {
                let key = format!("Remote/{remote}");
                let expanded = !query.is_empty() || !self.collapsed.contains(&key);
                rows.push(RefRow::Group(key, 1));
                if expanded {
                    rows.extend(branches);
                }
            }
        }
        rows
    }

    fn references(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = Rc::new(self.reference_rows(cx));
        let selected = self.filters.reference.clone();
        let collapsed = self.collapsed.clone();
        let current = self
            .repository
            .as_ref()
            .and_then(|repo| repo.read(cx).branch.as_ref())
            .map(|branch| branch.ref_name.clone());
        let searching = !self.ref_search.read(cx).text(cx).is_empty();
        let rail = v_flex()
            .w(px(32.))
            .h_full()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .border_r_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                IconButton::new("hide-refs", IconName::ChevronLeft)
                    .tooltip(|_, cx| Tooltip::simple("Hide branches", cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_refs = false;
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("focus-ref-search", IconName::MagnifyingGlass)
                    .tooltip(|_, cx| Tooltip::simple("Find branch or tag", cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.ref_search.focus_handle(cx).focus(window, cx)
                    })),
            )
            .child(
                IconButton::new("all-branches", IconName::GitGraph)
                    .tooltip(|_, cx| Tooltip::simple("Show all branches", cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filters.reference = None;
                        this.reset_query(cx);
                    })),
            )
            .child(
                IconButton::new("expand-refs", IconName::ExpandVertical)
                    .tooltip(|_, cx| Tooltip::simple("Expand branches and tags", cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.collapsed.clear();
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("collapse-refs", IconName::ListCollapse)
                    .tooltip(|_, cx| Tooltip::simple("Collapse branches and tags", cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.collapsed
                            .extend(["Local", "Remote", "Tags"].map(String::from));
                        cx.notify();
                    })),
            );
        h_flex().size_full().child(rail).child(        v_flex()
            .size_full()
            .overflow_hidden()
            .h_full()
            .border_r_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .h(px(36.))
                    .px_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1().min_w_0().child(self.ref_search.clone())),
            )
            .when_some(self.refs_error.clone(), |el, err| {
                el.child(Label::new(err).color(Color::Error))
            })
            .child(
                uniform_list(
                    "studio-git-refs",
                    rows.len(),
                    cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                        range
                            .filter_map(|i| {
                                let row = rows.get(i)?;
                                let (label, icon, depth, active) = match row {
                                    RefRow::Group(group, depth) => (
                                        group.strip_prefix("Remote/").unwrap_or(group),
                                        if !searching && collapsed.contains(group) {
                                            IconName::ChevronRight
                                        } else {
                                            IconName::ChevronDown
                                        },
                                        *depth,
                                        false,
                                    ),
                                    RefRow::Reference(label, reference, depth) => (
                                        label.as_str(),
                                        if reference
                                            .as_ref()
                                            .is_some_and(|r| r.starts_with("refs/tags/"))
                                        {
                                            IconName::GitCommit
                                        } else {
                                            IconName::GitBranch
                                        },
                                        *depth,
                                        *reference == selected,
                                    ),
                                };
                                let is_current = matches!(row, RefRow::Reference(_, Some(reference), _) if Some(reference) == current.as_ref());
                                let remote_folder = matches!(row, RefRow::Group(group, _) if group.starts_with("Remote/"));
                                let row = row.clone();
                                Some(
                                    h_flex()
                                        .id(("studio-ref", i))
                                        .w_full()
                                        .h_6()
                                        .pl(px(16. + depth as f32 * 18.))
                                        .pr_1()
                                        .gap_1()
                                        .cursor_pointer()
                                        .when(active, |el| {
                                            el.bg(cx.theme().colors().element_selected)
                                        })
                                        .hover(|el| el.bg(cx.theme().colors().element_hover))
                                        .child(
                                            if is_current || icon == IconName::GitCommit {
                                                tag_icon()
                                            } else {
                                                Icon::new(icon).size(IconSize::Small)
                                            }
                                            .color(if is_current { Color::Warning } else { Color::Muted }),
                                        )
                                        .when(remote_folder, |row| row.child(Icon::new(IconName::Folder).size(IconSize::Small).color(Color::Muted)))
                                        .child(
                                            Label::new(label.to_owned())
                                                .size(LabelSize::Small)
                                                .truncate(),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| match &row {
                                            RefRow::Group(key, _) => {
                                                if !this.collapsed.remove(key) {
                                                    this.collapsed.insert(key.clone());
                                                }
                                                cx.notify();
                                            }
                                            RefRow::Reference(_, reference, _) => {
                                                this.filters.reference = reference.clone();
                                                this.reset_query(cx);
                                            }
                                        })),
                                )
                            })
                            .collect()
                    }),
                )
                .flex_1(),
            ))
    }

    fn short_reference(reference: &str) -> &str {
        reference
            .strip_prefix("refs/heads/")
            .or_else(|| reference.strip_prefix("refs/remotes/"))
            .or_else(|| reference.strip_prefix("refs/tags/"))
            .unwrap_or(reference)
    }

    fn branch_menu_data(&self, cx: &App) -> (Vec<String>, BTreeMap<String, Vec<String>>) {
        let mut favorites = vec!["HEAD".to_owned()];
        if let Some(branch) = self
            .repository
            .as_ref()
            .and_then(|repo| repo.read(cx).branch.as_ref())
        {
            favorites.push(branch.ref_name.to_string());
            if let Some(upstream) = &branch.upstream {
                favorites.push(upstream.ref_name.to_string());
            }
        }
        let mut groups = BTreeMap::<String, Vec<String>>::new();
        for reference in &self.refs {
            let group = if reference.starts_with("refs/heads/") {
                "Local".to_owned()
            } else if let Some((remote, branch)) = reference
                .strip_prefix("refs/remotes/")
                .and_then(|name| name.split_once('/'))
            {
                if branch == "HEAD" {
                    continue;
                }
                format!("{remote}/…")
            } else if reference.starts_with("refs/tags/") {
                "Tags".to_owned()
            } else {
                continue;
            };
            let default_favorite = matches!(
                reference.as_str(),
                "refs/heads/main"
                    | "refs/heads/master"
                    | "refs/remotes/origin/main"
                    | "refs/remotes/origin/master"
            );
            if self
                .favorite_overrides
                .get(reference)
                .copied()
                .unwrap_or(default_favorite)
                && !favorites.contains(reference)
            {
                favorites.push(reference.clone());
            }
            groups.entry(group).or_default().push(reference.clone());
        }
        favorites.retain(|reference| {
            self.favorite_overrides
                .get(reference)
                .copied()
                .unwrap_or(true)
        });
        if !favorites.iter().any(|reference| reference == "HEAD") {
            groups
                .entry("Local".into())
                .or_default()
                .insert(0, "HEAD".into());
        }
        (favorites, groups)
    }

    fn branch_menu_entry(
        menu: ContextMenu,
        reference: String,
        favorite: bool,
        panel: WeakEntity<Self>,
        root_menu: WeakEntity<ContextMenu>,
    ) -> ContextMenu {
        let label = Self::short_reference(&reference).to_owned();
        let select_panel = panel.clone();
        let selected_reference = reference.clone();
        menu.entry_with_end_slot(
            label,
            None,
            move |_, cx| {
                select_panel
                    .update(cx, |this, cx| {
                        this.filters.reference = Some(selected_reference.clone().into());
                        this.reset_query(cx);
                    })
                    .log_err();
            },
            if favorite {
                IconName::StarFilled
            } else {
                IconName::Star
            },
            if favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            }
            .into(),
            move |window, cx| {
                panel
                    .update(cx, |this, cx| {
                        this.favorite_overrides.insert(reference.clone(), !favorite);
                        cx.notify();
                    })
                    .log_err();
                let root_menu = root_menu.clone();
                window.defer(cx, move |window, cx| {
                    root_menu
                        .update(cx, |menu, cx| {
                            menu.rebuild(window, cx);
                            cx.notify();
                        })
                        .log_err();
                });
            },
        )
    }

    fn branch_menu(
        window: &mut Window,
        cx: &mut App,
        panel: WeakEntity<Self>,
    ) -> Entity<ContextMenu> {
        ContextMenu::build_persistent(window, cx, move |mut menu, _, cx| {
            let Some(entity) = panel.upgrade() else {
                return menu;
            };
            let (favorites, groups) = entity.read(cx).branch_menu_data(cx);
            let root_menu = cx.weak_entity();
            let search_panel = panel.clone();
            menu = menu
                .keep_open_on_confirm(false)
                .end_slot_action(Box::new(ToggleGitLogFavorite))
                .entry("Select…", None, move |window, cx| {
                    search_panel
                        .update(cx, |this, cx| {
                            this.show_refs = true;
                            this.ref_search.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        })
                        .log_err();
                });
            if !favorites.is_empty() {
                menu = menu.separator().header("Favorites");
                for reference in &favorites {
                    menu = Self::branch_menu_entry(
                        menu,
                        reference.clone(),
                        true,
                        panel.clone(),
                        root_menu.clone(),
                    );
                }
            }
            if !groups.is_empty() {
                menu = menu.separator();
            }
            for (group, references) in groups {
                let panel = panel.clone();
                let root_menu = root_menu.clone();
                let favorites = favorites.clone();
                menu = menu.item(
                    ContextMenuSubmenu::new(group.clone(), move |mut menu, _, _| {
                        menu = menu.end_slot_action(Box::new(ToggleGitLogFavorite));
                        for reference in &references {
                            menu = Self::branch_menu_entry(
                                menu,
                                reference.clone(),
                                favorites.contains(reference),
                                panel.clone(),
                                root_menu.clone(),
                            );
                        }
                        menu
                    })
                    .id(group),
                );
            }
            menu
        })
    }

    fn apply_date_range(&mut self, cx: &mut Context<Self>) {
        let parse = |value: String| -> Result<Option<String>> {
            let value = value.trim();
            if value.is_empty() {
                return Ok(None);
            }
            let mut parts = value.split('-');
            let (year, month, day) = (parts.next(), parts.next(), parts.next());
            let (Some(year), Some(month), Some(day)) = (year, month, day) else {
                anyhow::bail!("Use YYYY-MM-DD");
            };
            ensure!(
                year.len() == 4
                    && month.len() == 2
                    && day.len() == 2
                    && parts.next().is_none()
                    && [year, month, day]
                        .iter()
                        .all(|part| part.bytes().all(|byte| byte.is_ascii_digit())),
                "Use YYYY-MM-DD"
            );
            time::Date::from_calendar_date(
                year.parse()?,
                time::Month::try_from(month.parse::<u8>()?)?,
                day.parse()?,
            )?;
            Ok(Some(value.to_owned()))
        };
        let result = (|| -> Result<_> {
            let from = parse(self.date_from.read(cx).text(cx))?;
            let to = parse(self.date_to.read(cx).text(cx))?;
            ensure!(
                from.as_ref()
                    .zip(to.as_ref())
                    .is_none_or(|(from, to)| from <= to),
                "Start date must not be after end date"
            );
            Ok((from, to))
        })();
        match result {
            Ok((from, to)) => {
                self.filters.since = from.map(|date| format!("{date} 00:00:00"));
                self.filters.until = to.map(|date| format!("{date} 23:59:59"));
                self.show_date = false;
                self.date_error = None;
                self.reset_query(cx);
            }
            Err(error) => {
                self.date_error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.weak_entity();
        let date = match (self.filters.since.as_deref(), self.filters.until.as_deref()) {
            (Some("24 hours ago"), None) => "Last 24 hours",
            (Some("7 days ago"), None) => "Last 7 days",
            (None, None) => "Date",
            _ => "Custom range",
        };
        let branch_label = self.filters.reference.as_ref().map_or_else(
            || "Branch".to_owned(),
            |reference| format!("Branch: {}", Self::short_reference(reference)),
        );
        let user_active = self.filters.author_me || !self.filters.author.is_empty();
        let user_label = if self.filters.author_me {
            "User: me".to_owned()
        } else if user_active {
            format!("User: {}", self.filters.author)
        } else {
            "User".to_owned()
        };
        let date_active = self.filters.since.is_some() || self.filters.until.is_some();
        let filter = |id: &'static str, label: String, active| {
            let mut short = label.chars().take(23).collect::<String>();
            if short.chars().count() < label.chars().count() {
                short.push('…');
            }
            Button::new(id, short)
                .label_size(LabelSize::Small)
                .color(if active { Color::Default } else { Color::Muted })
                .end_icon(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(move |_, cx| Tooltip::simple(label.clone(), cx))
        };
        let search = h_flex()
            .h_6()
            .min_w(px(86.))
            .max_w(px(230.))
            .flex_1()
            .px_1()
            .gap_1()
            .rounded_sm()
            .border_1()
            .border_color(cx.theme().colors().border)
            .child(Icon::new(IconName::MagnifyingGlass).size(IconSize::XSmall))
            .child(div().min_w_0().flex_1().child(self.text.clone()))
            .child(
                IconButton::new("regex", IconName::Regex)
                    .icon_size(IconSize::XSmall)
                    .toggle_state(self.filters.regex)
                    .tooltip(|_, cx| Tooltip::simple("Regular expression", cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filters.regex = !this.filters.regex;
                        this.reset_query(cx);
                    })),
            )
            .child(
                IconButton::new("match-case", IconName::CaseSensitive)
                    .icon_size(IconSize::XSmall)
                    .toggle_state(self.filters.match_case)
                    .tooltip(|_, cx| Tooltip::simple("Match case", cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filters.match_case = !this.filters.match_case;
                        this.reset_query(cx);
                    })),
            );
        v_flex()
            .w_full()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .w_full()
                    .h(px(36.))
                    .px_1()
                    .gap_1()
                    .child(search)
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                PopoverMenu::new("branch-menu")
                                    .trigger(filter(
                                        "branch",
                                        branch_label,
                                        self.filters.reference.is_some(),
                                    ))
                                    .menu({
                                        let panel = panel.clone();
                                        move |window, cx| {
                                            Some(Self::branch_menu(window, cx, panel.clone()))
                                        }
                                    }),
                            )
                            .when(self.filters.reference.is_some(), |el| {
                                el.child(
                                    IconButton::new("clear-branch", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(|_, cx| Tooltip::simple("Clear branch filter", cx))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.filters.reference = None;
                                            this.reset_query(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                PopoverMenu::new("user-menu")
                                    .trigger(filter("author", user_label, user_active))
                                    .menu({
                                        let panel = panel.clone();
                                        move |window, cx| {
                                            Some(ContextMenu::build(window, cx, |menu, _, _| {
                                                let select_panel = panel.clone();
                                                let me_panel = panel.clone();
                                                menu.entry("Select…", None, move |window, cx| {
                                                    select_panel
                                                        .update(cx, |this, cx| {
                                                            this.show_author = true;
                                                            this.author
                                                                .focus_handle(cx)
                                                                .focus(window, cx);
                                                            cx.notify();
                                                        })
                                                        .log_err();
                                                })
                                                .entry("me", None, move |window, cx| {
                                                    me_panel
                                                        .update(cx, |this, cx| {
                                                            this.show_author = false;
                                                            this.author.update(cx, |editor, cx| {
                                                                editor.set_text("", window, cx)
                                                            });
                                                            this.filters.author.clear();
                                                            this.filters.author_me = true;
                                                            this.reset_query(cx);
                                                        })
                                                        .log_err();
                                                })
                                            }))
                                        }
                                    }),
                            )
                            .when(user_active, |el| {
                                el.child(
                                    IconButton::new("clear-user", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(|_, cx| Tooltip::simple("Clear user filter", cx))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.show_author = false;
                                            this.author.update(cx, |editor, cx| {
                                                editor.set_text("", window, cx)
                                            });
                                            this.filters.author.clear();
                                            this.filters.author_me = false;
                                            this.reset_query(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                PopoverMenu::new("date-menu")
                                    .trigger(filter("date", date.to_owned(), date_active))
                                    .menu(move |window, cx| {
                                        Some(ContextMenu::build(window, cx, |menu, _, _| {
                                            let select_panel = panel.clone();
                                            let mut menu =
                                                menu.entry("Select…", None, move |window, cx| {
                                                    select_panel
                                                        .update(cx, |this, cx| {
                                                            this.show_date = true;
                                                            this.date_error = None;
                                                            this.date_from
                                                                .focus_handle(cx)
                                                                .focus(window, cx);
                                                            cx.notify();
                                                        })
                                                        .log_err();
                                                });
                                            for (label, value) in [
                                                ("Last 24 hours", "24 hours ago"),
                                                ("Last 7 days", "7 days ago"),
                                            ] {
                                                let panel = panel.clone();
                                                menu = menu.entry(label, None, move |_, cx| {
                                                    panel
                                                        .update(cx, |this, cx| {
                                                            this.show_date = false;
                                                            this.date_error = None;
                                                            this.filters.since =
                                                                Some(value.to_owned());
                                                            this.filters.until = None;
                                                            this.reset_query(cx);
                                                        })
                                                        .log_err();
                                                });
                                            }
                                            menu
                                        }))
                                    }),
                            )
                            .when(date_active, |el| {
                                el.child(
                                    IconButton::new("clear-date", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(|_, cx| Tooltip::simple("Clear date filter", cx))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_date = false;
                                            this.date_error = None;
                                            this.filters.since = None;
                                            this.filters.until = None;
                                            this.reset_query(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        filter("paths", "Paths".to_owned(), !self.filters.path.is_empty())
                            .toggle_state(!self.filters.path.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_path = !this.show_path;
                                if this.show_path {
                                    this.path.focus_handle(cx).focus(window, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("refresh", IconName::RefreshTitle)
                            .icon_size(IconSize::Small)
                            .tooltip(|_, cx| Tooltip::simple("Refresh Git log", cx))
                            .on_click(cx.listener(|this, _, _, cx| this.sync(cx))),
                    ),
            )
            .when(self.show_author || self.show_path, |el| {
                el.child(
                    h_flex()
                        .px_2()
                        .h_7()
                        .gap_2()
                        .when(self.show_author, |el| {
                            el.child(Label::new("User").size(LabelSize::Small))
                                .child(div().flex_1().child(self.author.clone()))
                                .child(
                                    IconButton::new("close-author-input", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(|_, cx| Tooltip::simple("Hide user input", cx))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_author = false;
                                            cx.notify();
                                        })),
                                )
                        })
                        .when(self.show_path, |el| {
                            el.child(Label::new("Paths").size(LabelSize::Small))
                                .child(div().flex_1().child(self.path.clone()))
                        }),
                )
            })
            .when(self.show_date, |el| {
                el.child(
                    v_flex()
                        .px_2()
                        .gap_1()
                        .pb_1()
                        .child(
                            h_flex()
                                .h_7()
                                .gap_2()
                                .child(Label::new("Date range").size(LabelSize::Small))
                                .child(div().flex_1().min_w_0().child(self.date_from.clone()))
                                .child(div().flex_1().min_w_0().child(self.date_to.clone()))
                                .child(Button::new("apply-date", "Apply").on_click(
                                    cx.listener(|this, _, _, cx| this.apply_date_range(cx)),
                                ))
                                .child(
                                    IconButton::new("cancel-date", IconName::Close)
                                        .icon_size(IconSize::Small)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_date = false;
                                            this.date_error = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when_some(self.date_error.clone(), |el, error| {
                            el.child(Label::new(error).color(Color::Error))
                        }),
                )
            })
    }

    fn graph_width(&self) -> Pixels {
        (super::LEFT_PADDING * 2. + super::LANE_WIDTH * self.graph.max_lanes as f32)
            .clamp(px(42.), px(140.))
    }

    fn log(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.commits.is_empty() {
            let status = self.error.as_deref().unwrap_or(if self.loading {
                "Loading commits…"
            } else {
                "No matching commits"
            });
            return div()
                .p_3()
                .child(
                    Label::new(status.to_owned()).color(if self.error.is_some() {
                        Color::Error
                    } else {
                        Color::Muted
                    }),
                )
                .into_any_element();
        }
        let row_height = px(27.);
        let widths = self.columns.read(cx).widths_to_render();
        let width = self.graph_width();
        let list = uniform_list(
            "studio-git-log",
            self.commits.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                range
                    .filter_map(|i| {
                        let commit = this.commits.get(i)?;
                        let selected = this.selected == Some(i);
                        let row = h_flex()
                                .id(("studio-commit", i))
                                .h(row_height)
                                .w_full()
                                .when(this.graph.commits.get(i).is_some_and(|entry| entry.lane == 0), |row| {
                                    row.bg(cx.theme().colors().text_accent.opacity(0.065))
                                })
                                .cursor_pointer()
                                .hover(|row| row.bg(cx.theme().colors().element_hover))
                                .when(selected, |row| row.bg(cx.theme().colors().text.opacity(0.11)))
                                .child(h_flex().w(widths[0]).min_w_0().pl(width).pr_1().gap_1().overflow_hidden()
                                    .child(div().flex_1().min_w_0().overflow_hidden().child(
                                        Label::new(commit.subject.clone()).size(LabelSize::Custom(rems_from_px(13.0_f32))).truncate()))
                                    .when(!commit.graph.ref_names.is_empty(), |cell| {
                                        let names = commit.graph.ref_names.iter()
                                            .map(|name| name.strip_prefix("tag: ").unwrap_or(name))
                                            .collect::<Vec<_>>().join(", ");
                                        cell.child(h_flex().max_w(relative(0.55)).min_w_0().gap_1().overflow_hidden()
                                            .child(tag_icon())
                                            .child(Label::new(names).size(LabelSize::Small).color(Color::Muted).truncate()))
                                    }))
                                .child(div().w(widths[1]).px_1().overflow_hidden()
                                    .child(Label::new(commit.author.clone()).size(LabelSize::Custom(rems_from_px(13.0_f32))).truncate()))
                                .child(div().w(widths[2]).px_1().overflow_hidden()
                                    .child(Label::new(commit.date.clone()).size(LabelSize::Custom(rems_from_px(13.0_f32))).truncate()))
                                .on_click(cx.listener(
                                    move |this, event: &gpui::ClickEvent, window, cx| {
                                        this.focus.focus(window, cx);
                                        this.select(i, cx);
                                        if event.click_count() >= 2 {
                                            this.open(window, cx);
                                        }
                                    },
                                ));
                        let graph = commit.graph.clone();
                        let repository = this.repository.as_ref().map(Entity::downgrade);
                        let workspace = this.workspace.clone();
                        let focus = this.focus.clone();
                        Some(ui::right_click_menu(("studio-commit-menu",i))
                            .trigger(move |_,_,_|row)
                            .menu(move |window,cx| crate::commit_context_menu::commit_context_menu(
                                crate::commit_context_menu::CommitContextMenuData {
                                    sha:graph.sha, tag_names:graph.tag_names().into_iter().map(|tag| tag.to_owned().into()).collect(),
                                },
                                crate::commit_context_menu::CommitContextMenuSource::GitGraph, None, focus.clone(), None, repository.clone(), workspace.clone(), window,cx,
                            )))
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .with_decoration(cx.entity());
        bind_redistributable_columns(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(list.size_full())
                .child(div().absolute().inset_0().opacity(0.).child(window.with_id(
                    "git-log-columns",
                    |window| {
                        render_redistributable_columns_resize_handles(
                            &self.columns,
                            None,
                            window,
                            cx,
                        )
                    },
                ))),
            self.columns.clone(),
            None,
        )
        .vertical_scrollbar_for(&self.scroll, window, cx)
        .into_any_element()
    }

    fn details(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some((commit, repo)) = self
            .selected
            .and_then(|i| self.commits.get(i))
            .zip(self.repository.as_ref())
        else {
            return div().into_any_element();
        };
        let sha: SharedString = commit.graph.sha.to_string().into();
        let copy = sha.clone();
        let repo = repo.downgrade();
        let workspace = self.workspace.clone();
        let list = uniform_list(
            "studio-file-tree",
            self.file_rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                range
                    .filter_map(|i| match this.file_rows.get(i)? {
                        ChangedFileTreeEntry::Directory(dir) => {
                            let panel = cx.weak_entity();
                            Some(dir.render(
                                i,
                                true,
                                move |path, expanded, cx| {
                                    panel
                                        .update(cx, |this, cx| {
                                            this.expanded.insert(path, expanded);
                                            this.file_rows = build_changed_file_tree_entries(
                                                this.files.clone(),
                                                &this.expanded,
                                            );
                                            cx.notify();
                                        })
                                        .log_err();
                                },
                                cx,
                            ))
                        }
                        ChangedFileTreeEntry::File(file) => {
                            let entry = file.entry.clone();
                            let icon =
                                file_icons::FileIcons::get_icon(entry.repo_path.as_std_path(), cx)
                                    .map(Icon::from_path)
                                    .unwrap_or_else(|| Icon::new(IconName::File));
                            let color = if entry.status.is_created() {
                                Color::Created
                            } else if entry.status.is_deleted() {
                                Color::Deleted
                            } else {
                                Color::Accent
                            };
                            let sha = sha.clone();
                            let repo = repo.clone();
                            let workspace = workspace.clone();
                            Some(
                                ui::ListItem::new(("studio-changed-file", i))
                                    .indent_level(file.depth)
                                    .indent_step_size(px(super::TREE_INDENT))
                                    .start_slot(icon.size(IconSize::Small))
                                    .child(
                                        Label::new(entry.file_name.clone())
                                            .size(LabelSize::Small)
                                            .color(color)
                                            .truncate(),
                                    )
                                    .on_click(move |_, window, cx| {
                                        entry.open_in_commit_view(
                                            &sha, &repo, &workspace, window, cx,
                                        )
                                    })
                                    .into_any_element(),
                            )
                        }
                    })
                    .collect()
            }),
        )
        .size_full()
        .track_scroll(&self.file_scroll);
        let name = self
            .repository
            .as_ref()
            .and_then(|repo| repo.read(cx).work_directory_abs_path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        v_flex()
            .size_full()
            .overflow_hidden()
            .h_full()
            .border_l_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .h(px(36.))
                    .px_2()
                    .gap_1()
                    .child(div().flex_1())
                    .child(
                        IconButton::new("expand-file-tree", IconName::ExpandVertical)
                            .tooltip(|_, cx| Tooltip::simple("Expand all directories", cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.expanded.clear();
                                this.file_rows = build_changed_file_tree_entries(
                                    this.files.clone(),
                                    &this.expanded,
                                );
                                cx.notify();
                            })),
                    )
                    .child(
                        IconButton::new("collapse-file-tree", IconName::ListCollapse)
                            .tooltip(|_, cx| Tooltip::simple("Collapse all directories", cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                for row in build_changed_file_tree_entries(
                                    this.files.clone(),
                                    &HashMap::default(),
                                ) {
                                    if let ChangedFileTreeEntry::Directory(directory) = row {
                                        this.expanded.insert(directory.path, false);
                                    }
                                }
                                this.file_rows = build_changed_file_tree_entries(
                                    this.files.clone(),
                                    &this.expanded,
                                );
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .px_2()
                    .h_6()
                    .gap_1()
                    .child(Icon::new(IconName::FolderOpen).size(IconSize::Small))
                    .child(Label::new(name).size(LabelSize::Small).truncate())
                    .child(
                        Label::new(if self.details_pending {
                            "Loading…".into()
                        } else {
                            format!(
                                "{} {}",
                                self.files.len(),
                                if self.files.len() == 1 {
                                    "file"
                                } else {
                                    "files"
                                }
                            )
                        })
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                    ),
            )
            .when_some(self.details_error.clone(), |el, error| {
                el.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(div().min_h_0().flex_1().child(list).vertical_scrollbar_for(
                &self.file_scroll,
                window,
                cx,
            ))
            .child(
                v_flex()
                    .id("studio-details")
                    .h(relative(0.29))
                    .min_h(px(65.))
                    .flex_shrink_0()
                    .overflow_y_scroll()
                    .p_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Label::new(commit.message.clone())
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .buffer_font(cx),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("sha", commit.graph.sha.display_short())
                                    .label_size(LabelSize::Small)
                                    .tooltip(|_, cx| Tooltip::simple("Copy commit hash", cx))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copy.to_string(),
                                        ))
                                    }),
                            )
                            .child(
                                Label::new(commit.author.clone())
                                    .size(LabelSize::Small)
                                    .truncate(),
                            ),
                    )
                    .child(
                        Label::new(format!("<{}> on {}", commit.email, commit.date))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .when(!commit.graph.ref_names.is_empty(), |el| {
                        el.child(
                            h_flex().flex_wrap().gap_2().children(
                                commit
                                    .graph
                                    .ref_names
                                    .iter()
                                    .flat_map(|name| name.split(" -> "))
                                    .map(|name| {
                                        h_flex()
                                            .gap_1()
                                            .child(tag_icon().color(if name == "HEAD" {
                                                Color::Warning
                                            } else {
                                                Color::Accent
                                            }))
                                            .child(
                                                Label::new(
                                                    name.trim_start_matches("tag: ").to_owned(),
                                                )
                                                .size(LabelSize::Small),
                                            )
                                    }),
                            ),
                        )
                    })
                    .when(!self.containing.is_empty(), |el| {
                        el.child(
                            Label::new(format!(
                                "In {} branches: {}",
                                self.containing.split(", ").count(),
                                self.containing
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl gpui::UniformListDecoration for StudioGitLog {
    fn compute(
        &self,
        visible: std::ops::Range<usize>,
        bounds: gpui::Bounds<Pixels>,
        offset: gpui::Point<Pixels>,
        row_height: Pixels,
        _: usize,
        _: &mut Window,
        _: &mut App,
    ) -> AnyElement {
        let width = self.graph_width();
        let graph = self.graph.canvas(GraphViewport {
            row_height,
            visible_row_count: visible.len(),
            scroll_y: -offset.y,
            graph_content_width: width,
            hovered_entry_idx: None,
            selected_entry_idx: self.selected,
            context_menu_target_index: None,
            is_focused: true,
            graph_canvas_bounds: Default::default(),
            studio_style: true,
            paint_ref_connectors: false,
        });
        div()
            .absolute()
            .top(-offset.y)
            .left_0()
            .w(width)
            .h(bounds.size.height)
            .overflow_hidden()
            .child(graph)
            .into_any_element()
    }
}

impl Render for StudioGitLog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .bg(if cx.theme().appearance().is_light() {
                gpui::rgb(0xf7f8fa).into()
            } else {
                colors.panel_background
            })
            .child(
                h_flex()
                    .h_7()
                    .px_2()
                    .gap_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        Label::new("Git")
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::SEMIBOLD),
                    )
                    .child(
                        div()
                            .h_full()
                            .px_2()
                            .border_b_2()
                            .border_color(colors.border_focused)
                            .child(Label::new("Log").size(LabelSize::Small)),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("hide-git-log", IconName::ChevronDown)
                            .tooltip(|_, cx| Tooltip::simple("Hide Git log", cx))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
                    ),
            )
            .map(|el| {
                if self.repository.is_none() {
                    el.child(div().p_3().child(
                        Label::new("No Git repository in this workspace").color(Color::Muted),
                    ))
                } else {
                    let hidden = TableRow::from_vec(vec![!self.show_refs, false, false], 3);
                    let widths = redistribute_hidden_widths(
                        &self.panes.read(cx).widths_to_render(),
                        Some(&hidden),
                    );
                    el.child(bind_redistributable_columns(
                        h_flex()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .when(self.show_refs, |el| {
                                el.child(
                                    div()
                                        .w(widths[0])
                                        .min_w_0()
                                        .h_full()
                                        .child(self.references(cx)),
                                )
                            })
                            .child(
                                v_flex()
                                    .w(widths[1])
                                    .overflow_hidden()
                                    .min_w_0()
                                    .h_full()
                                    .child(self.toolbar(cx))
                                    .child(self.log(window, cx))
                                    .when(self.more, |el| {
                                        el.child(
                                            Button::new(
                                                "more-history",
                                                if self.loading {
                                                    "Loading…"
                                                } else {
                                                    "Load more commits"
                                                },
                                            )
                                            .disabled(self.loading)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.limit += PAGE;
                                                    this.reload(cx);
                                                }),
                                            ),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .w(widths[2])
                                    .min_w_0()
                                    .h_full()
                                    .child(self.details(window, cx)),
                            )
                            .child(render_redistributable_columns_resize_handles(
                                &self.panes,
                                Some(&hidden),
                                window,
                                cx,
                            )),
                        self.panes.clone(),
                        Some(hidden),
                    ))
                }
            })
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if !this.focus.is_focused(window) {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "up" => this.select(this.selected.unwrap_or(0).saturating_sub(1), cx),
                    "down" => this.select(this.selected.unwrap_or(0) + 1, cx),
                    "enter" => this.open(window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
    }
}

impl Focusable for StudioGitLog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<PanelEvent> for StudioGitLog {}
impl Panel for StudioGitLog {
    fn persistent_name() -> &'static str {
        "StudioGitLog"
    }
    fn panel_key() -> &'static str {
        "studio_git_log"
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, p: DockPosition) -> bool {
        p == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, window: &Window, _: &App) -> Pixels {
        (window.viewport_size().height * 0.38).max(px(210.))
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        None
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Git")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleStudioGitLog)
    }
    fn activation_priority(&self) -> u32 {
        100
    }
    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active && self.dirty {
            self.sync(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_combines_filters_and_resolves_hashes_within_the_selected_ref() -> Result<()> {
        futures_lite::future::block_on(async {
            let tree = util::test::TempTree::new(
                serde_json::json!({".git": {}, "app": {"main.kt": "one"}, "notes": "two"}),
            );
            let root = tree.path();
            let binary = Path::new("git");
            let run = |args: &[&str]| {
                let mut arguments = vec![
                    "-c".into(),
                    "user.name=Studio".into(),
                    "-c".into(),
                    "user.email=studio@example.com".into(),
                    "-c".into(),
                    "commit.gpgsign=false".into(),
                    "-c".into(),
                    "core.hooksPath=/dev/null".into(),
                ];
                arguments.extend(args.iter().map(|arg| arg.to_string()));
                async move { git(binary, root, &arguments).await }
            };
            assert!(
                history(binary, root, Filters::default(), 1)
                    .await?
                    .0
                    .is_empty()
            );
            run(&["add", "app"]).await?;
            run(&["commit", "-qm", "Create Activity", "-m", "Multiline body"]).await?;
            run(&["tag", "v1"]).await?;
            run(&["add", "notes"]).await?;
            run(&["commit", "-qm", "Update notes"]).await?;
            let (page, more) = history(binary, root, Filters::default(), 1).await?;
            assert!(more);
            let latest = &page.first().context("Missing commit")?.graph.sha;
            let hash = latest.display_short().to_string();
            let mut filters = Filters {
                reference: Some("refs/tags/v1".into()),
                text: hash.clone(),
                ..Default::default()
            };
            assert!(
                history(binary, root, filters.clone(), 1)
                    .await?
                    .0
                    .is_empty()
            );
            filters.reference = None;
            let (commits, _) = history(binary, root, filters, 1).await?;
            assert_eq!(
                commits.first().map(|commit| commit.graph.sha),
                Some(*latest)
            );
            let mut filters = Filters {
                reference: Some("refs/heads/main".into()),
                author: "Studio".into(),
                path: "app".into(),
                text: "multiline.*body".into(),
                regex: true,
                since: Some("1 day ago".into()),
                ..Default::default()
            };
            let (commits, more) = history(binary, root, filters.clone(), 1).await?;
            assert!(!more);
            assert_eq!(
                commits.first().map(|commit| commit.subject.as_str()),
                Some("Create Activity")
            );
            filters.match_case = true;
            assert!(history(binary, root, filters, 1).await?.0.is_empty());

            run(&["config", "user.name", "Studio"]).await?;
            run(&["config", "user.email", "studio@example.com"]).await?;
            run(&[
                "commit",
                "--allow-empty",
                "--author=Other <studio@exampleXcom>",
                "-qm",
                "Other author",
            ])
            .await?;
            for regex in [false, true] {
                let filters = Filters {
                    author_me: true,
                    regex,
                    ..Default::default()
                };
                let (commits, more) = history(binary, root, filters, 10).await?;
                assert!(!more);
                assert_eq!(commits.len(), 2);
                assert!(
                    commits
                        .iter()
                        .all(|commit| commit.email.as_str() == "studio@example.com")
                );
            }
            for author in [
                "Dev.One [Team]",
                "Dev.One [Team]",
                "DevXOne Team",
                "dev.one [team]",
                "dev.one [team]",
            ] {
                let author = format!("--author={author} <dev@example.com>");
                run(&["commit", "--allow-empty", &author, "-qm", "Update app"]).await?;
            }
            for (text, regex, match_case) in [
                ("", false, false),
                ("update app", false, false),
                ("update.*app", true, false),
                ("Update.*app", true, true),
            ] {
                let filters = Filters {
                    author: "Dev.One [Team]".into(),
                    text: text.into(),
                    regex,
                    match_case,
                    ..Default::default()
                };
                let (commits, more) = history(binary, root, filters.clone(), 1).await?;
                assert!(more);
                assert_eq!(
                    commits.first().map(|commit| commit.author.as_str()),
                    Some("Dev.One [Team]")
                );
                let (commits, more) = history(binary, root, filters, 10).await?;
                assert!(!more);
                assert_eq!(commits.len(), 2);
                assert!(
                    commits
                        .iter()
                        .all(|commit| commit.author.as_str() == "Dev.One [Team]")
                );
            }
            let filters = Filters {
                author: "[".into(),
                ..Default::default()
            };
            assert_eq!(history(binary, root, filters, 10).await?.0.len(), 4);

            run(&[
                "commit",
                "--allow-empty",
                "--date=2000-01-01T12:00:00+00:00",
                "-qm",
                "Cherry-picked change",
            ])
            .await?;
            let date = run(&[
                "show",
                "-s",
                "--date=format-local:%Y/%m/%d %H:%M",
                "--format=%cd",
                "HEAD",
            ])
            .await?;
            let date = date.trim();
            let (day, _) = date.split_once(' ').context("Missing commit date")?;
            let day = day.replace('/', "-");
            let filters = Filters {
                since: Some(format!("{day} 00:00:00")),
                until: Some(format!("{day} 23:59:59")),
                text: "Cherry-picked change".into(),
                ..Default::default()
            };
            let (commits, _) = history(binary, root, filters, 1).await?;
            assert_eq!(
                commits.first().map(|commit| commit.date.as_str()),
                Some(date)
            );

            let filters = Filters {
                until: Some("2000-01-01 23:59:59".into()),
                ..Default::default()
            };
            assert!(history(binary, root, filters, 10).await?.0.is_empty());
            Ok(())
        })
    }
}
