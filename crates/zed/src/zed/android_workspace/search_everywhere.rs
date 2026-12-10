use std::{sync::Arc, time::Duration};

use command_palette_hooks::CommandPaletteFilter;
use file_icons::{FileIcons, studio};
use fuzzy_nucleo::{MaxResults, PathMatchOptions, StringMatchCandidate, StringMatchOptions};
use gpui::{Action, DismissEvent, Entity, FocusHandle, Task, WeakEntity};
use language::SymbolKind;
use picker::{Picker, PickerDelegate};
use project::{
    PathMatchCandidateSet, Project, ProjectPath, Symbol, WorktreeId, lsp_store::SymbolLocation,
};
use ui::{ListItem, prelude::*};
use util::ResultExt;
use workspace::{Workspace, notifications::NotifyTaskExt};

const PER_SOURCE: usize = 20;

pub(super) fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if workspace.active_modal::<Picker<Search>>(cx).is_some() {
        workspace.hide_modal(window, cx);
        return;
    }
    if workspace.has_active_modal(window, cx) && !workspace.hide_modal(window, cx) {
        return;
    }
    let Some(previous_focus) = window.focused(cx) else {
        return;
    };
    let filter = CommandPaletteFilter::try_global(cx);
    let commands: Vec<_> = window
        .available_actions(cx)
        .into_iter()
        .filter(|action| !filter.is_some_and(|filter| filter.is_hidden(&**action)))
        .collect();
    let candidates = commands
        .iter()
        .enumerate()
        .map(|(index, action)| {
            StringMatchCandidate::new(index, command_palette::humanize_action_name(action.name()))
        })
        .collect();
    let delegate = Search {
        project: workspace.project().clone(),
        workspace: cx.weak_entity(),
        previous_focus,
        commands,
        candidates,
        recent: workspace
            .recent_navigation_history_iter(cx)
            .take(PER_SOURCE)
            .map(|(path, _)| path)
            .collect(),
        results: Vec::new(),
        selected: 0,
        symbol_search: None,
    };
    workspace.toggle_modal(window, cx, |window, cx| {
        Picker::uniform_list(delegate, window, cx)
            .initial_width(rems(42.))
            .show_scrollbar(true)
            .reopenable(false, cx)
    });
}

enum Hit {
    /// The workspace symbol query can refine a file icon after paths are displayed.
    File(ProjectPath, Option<SymbolKind>),
    Symbol(Symbol),
    Command(usize),
}

struct Search {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    previous_focus: FocusHandle,
    commands: Vec<Box<dyn Action>>,
    candidates: Vec<StringMatchCandidate>,
    recent: Vec<ProjectPath>,
    results: Vec<Hit>,
    selected: usize,
    symbol_search: Option<Task<()>>,
}

impl Search {
    fn label<'a>(candidates: &'a [StringMatchCandidate], hit: &'a Hit) -> &'a str {
        match hit {
            Hit::File(path, _) => path.path.file_name().unwrap_or(path.path.as_unix_str()),
            Hit::Symbol(symbol) => &symbol.name,
            Hit::Command(index) => candidates
                .get(*index)
                .map_or("", |candidate| candidate.string.as_ref()),
        }
    }

    fn rank(&mut self, query: &str) {
        let query = query.to_lowercase();
        self.results.sort_by_key(|hit| {
            let name = Self::label(&self.candidates, hit).to_lowercase();
            let short_name = name
                .rsplit_once(": ")
                .map_or(name.as_str(), |(_, name)| name);
            if name == query || short_name == query {
                0
            } else if name.starts_with(&query) || short_name.starts_with(&query) {
                1
            } else {
                2
            }
        });
    }
    fn search_symbols(&self, query: String, cx: &mut Context<Picker<Self>>) -> Task<()> {
        let project = self.project.clone();
        cx.spawn(async move |picker, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let Some(symbols) = project
                .update(cx, |project, cx| project.symbols(&query, cx))
                .await
                .log_err()
            else {
                return;
            };
            let names = symbols
                .iter()
                .enumerate()
                .map(|(index, symbol)| StringMatchCandidate::new(index, symbol.name.clone()))
                .collect::<Vec<_>>();
            let matches = fuzzy_nucleo::match_strings_async(
                &names,
                &query,
                StringMatchOptions {
                    max_results: MaxResults::limit::<PER_SOURCE>(),
                    ..Default::default()
                },
                cx.background_executor().clone(),
            )
            .await;
            picker
                .update(cx, |picker, cx| {
                    if picker.query(cx).trim() != query {
                        return;
                    }
                    let search = &mut picker.delegate;
                    // Use the existing symbol response without opening files on the UI thread.
                    let declarations: collections::HashMap<_, _> = symbols
                        .iter()
                        .filter_map(|symbol| {
                            let SymbolLocation::InProject(path) = &symbol.path else {
                                return None;
                            };
                            (matches!(
                                symbol.kind,
                                SymbolKind::Class
                                    | SymbolKind::Interface
                                    | SymbolKind::Enum
                                    | SymbolKind::Object
                            ) && path.path.file_stem() == Some(symbol.name.as_str()))
                            .then_some((path, symbol.kind))
                        })
                        .collect();
                    for hit in &mut search.results {
                        if let Hit::File(path, kind) = hit {
                            *kind = declarations.get(&*path).copied();
                        }
                    }
                    search
                        .results
                        .extend(matches.into_iter().filter_map(|item| {
                            symbols.get(item.candidate_id).cloned().map(Hit::Symbol)
                        }));
                    if search.selected == 0 {
                        search.rank(&query);
                    }
                    cx.notify();
                })
                .log_err();
        })
    }
}

impl PickerDelegate for Search {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "search everywhere"
    }
    fn match_count(&self) -> usize {
        self.results.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }
    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index;
    }
    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search files, classes, symbols, and commands…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.symbol_search.take();
        self.selected = 0;
        self.results.clear();
        let query = query.trim().to_owned();
        if query.is_empty() {
            self.results.extend(
                self.recent
                    .iter()
                    .cloned()
                    .map(|path| Hit::File(path, None)),
            );
            return Task::ready(());
        }
        let matches = fuzzy_nucleo::match_strings(
            &self.candidates,
            &command_palette::normalize_action_query(&query),
            StringMatchOptions {
                max_results: MaxResults::limit::<PER_SOURCE>(),
                ..Default::default()
            },
        );
        let commands = matches
            .into_iter()
            .map(|item| Hit::Command(item.candidate_id));
        let project = self.project.read(cx);
        let worktrees = project
            .worktree_store()
            .read(cx)
            .visible_worktrees_and_single_files(cx)
            .collect::<Vec<_>>();
        let include_root_name = worktrees.len() > 1;
        let sets = worktrees
            .into_iter()
            .map(|tree| {
                let tree = tree.read(cx);
                PathMatchCandidateSet {
                    snapshot: tree.snapshot(),
                    include_root_name,
                    include_ignored: tree.root_entry().is_some_and(|entry| entry.is_ignored),
                    candidates: project::Candidates::Files,
                }
            })
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |picker, cx| {
            let files = fuzzy_nucleo::match_path_sets(
                &sets,
                &query,
                &None,
                PathMatchOptions {
                    max_results: MaxResults::limit::<PER_SOURCE>(),
                    ..Default::default()
                },
                cx.background_executor().clone(),
            )
            .await;
            picker
                .update(cx, |picker, cx| {
                    if picker.query(cx).trim() != query {
                        return;
                    }
                    let search = &mut picker.delegate;
                    search.results.extend(files.into_iter().map(|file| {
                        Hit::File(
                            ProjectPath {
                                worktree_id: WorktreeId::from_usize(file.worktree_id),
                                path: file.path,
                            },
                            None,
                        )
                    }));
                    search.results.extend(commands);
                    search.rank(&query);
                    search.symbol_search = Some(search.search_symbols(query, cx));
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(hit) = self.results.get(self.selected) else {
            return;
        };
        window.focus(&self.previous_focus, cx);
        cx.emit(DismissEvent);
        match hit {
            Hit::Command(index) => {
                if let Some(action) = self.commands.get(*index) {
                    window.dispatch_action(action.boxed_clone(), cx);
                }
            }
            Hit::File(path, _) => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace
                        .update(cx, |workspace, cx| {
                            let pane =
                                secondary.then(|| workspace.adjacent_pane(window, cx).downgrade());
                            workspace.open_path(path.clone(), pane, true, window, cx)
                        })
                        .detach_and_notify_err(self.workspace.clone(), window, cx);
                }
            }
            Hit::Symbol(symbol) => project_symbols::open_symbol(
                self.workspace.clone(),
                &self.project,
                symbol.clone(),
                secondary,
                window,
                cx,
            )
            .detach_and_notify_err(self.workspace.clone(), window, cx),
        }
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let hit = self.results.get(index)?;
        let (kind, detail, icon, origin) = match hit {
            Hit::File(path, declaration) => (
                "File",
                path.path.as_unix_str().to_owned(),
                match declaration {
                    Some(kind)
                        if studio::active(cx)
                            && matches!(path.path.extension(), Some("kt" | "java")) =>
                    {
                        studio::symbol_icon(*kind, path.path.as_std_path(), cx)
                    }
                    _ => FileIcons::get_icon(path.path.as_std_path(), cx)?,
                },
                Some(workspace::item::project_search_icon(
                    self.project.read(cx),
                    Some(path),
                    cx,
                )),
            ),
            Hit::Symbol(symbol) => {
                let (path, location) = match &symbol.path {
                    SymbolLocation::InProject(path) => (path.path.as_std_path(), Some(path)),
                    SymbolLocation::OutsideProject { abs_path, .. } => (abs_path.as_ref(), None),
                };
                (
                    "Symbol",
                    format!("{}:{}", path.display(), symbol.range.start.0.row + 1),
                    studio::symbol_icon(symbol.kind, path, cx),
                    Some(workspace::item::project_search_icon(
                        self.project.read(cx),
                        location,
                        cx,
                    )),
                )
            }
            Hit::Command(_) => (
                "Command",
                String::new(),
                studio::asset_path("platform/general/keyboard", cx),
                None,
            ),
        };
        Some(
            ListItem::new(index)
                .height(gpui::rems(22.0 / 14.0))
                .inset(true)
                .toggle_state(selected)
                .start_slot(Icon::from_path(icon))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_2()
                        .child(Label::new(Self::label(&self.candidates, hit).to_owned()))
                        .child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
                .end_slot(
                    h_flex()
                        .gap_1()
                        .child(Label::new(kind).color(Color::Muted).size(LabelSize::Small))
                        .children(origin.map(Icon::from_path)),
                ),
        )
    }
}
