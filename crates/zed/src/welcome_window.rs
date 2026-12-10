use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};
use editor::{Editor, EditorEvent};
use gpui::{
    Action, AppContext as _, AsyncApp, Entity, Focusable, Global, PathPromptOptions, Subscription,
    Task, TitlebarOptions, WindowBounds, WindowOptions, size,
};
use settings::Settings;
use ui::{ButtonLike, ContextMenu, ContextMenuEntry, PopoverMenu, prelude::*};
use util::{ResultExt, paths::PathExt};
use workspace::{
    AppState, HistoryManager, MultiWorkspace, RecentWorkspace, SerializedWorkspaceLocation,
    WorkspaceDb, WorkspaceId, notifications::DetachAndPromptErr,
};

/// Use the same title for native window discovery and the centered macOS caption.
const WELCOME_TITLE: &str = "Welcome to AndCode";

/// Match the welcome typography at the default 14-point UI scale.
const WELCOME_TEXT: Rems = rems(13.0 / 14.0);
/// Keep paths and branch names one step below the project name.
const DETAIL_TEXT: Rems = rems(12.0 / 14.0);

/// Coalesce Dock reopen events while GPUI is still creating the native window.
struct OpeningWelcome;
impl Global for OpeningWelcome {}

/// Show one chooser on a plain launch; an explicit project open owns its own window.
pub(crate) async fn open(state: Arc<AppState>, cx: &mut AsyncApp) -> Result<()> {
    if workspace::activate_any_workspace_window(cx).is_some() {
        return Ok(());
    }
    let task = cx.update(|cx| -> Result<_> {
        if let Some(existing) = cx
            .windows()
            .into_iter()
            .find_map(|w| w.downcast::<Welcome>())
        {
            existing.update(cx, |_, window, _| window.activate_window())?;
            return Ok(None);
        }
        if cx.has_global::<OpeningWelcome>() {
            return Ok(None);
        }
        cx.set_global(OpeningWelcome);
        let display = cx.active_display().map(|display| display.id());
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(WELCOME_TITLE.into()),
                appears_transparent: cfg!(target_os = "macos"),
                #[cfg(target_os = "macos")]
                traffic_light_position: Some(gpui::point(px(8.), px(8.))),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::centered(
                display,
                size(
                    px(800.),
                    px(if cfg!(target_os = "macos") {
                        650.
                    } else {
                        620.
                    }),
                ),
                cx,
            )),
            window_min_size: Some(size(px(700.), px(320.))),
            ..Default::default()
        };
        Ok(Some(cx.open_window(options, move |window, cx| {
            cx.new(|cx| Welcome::new(state, window, cx))
        })))
    })?;
    if let Some(task) = task {
        let result = task.await;
        cx.update(|cx| cx.remove_global::<OpeningWelcome>());
        result?;
    }
    Ok(())
}

/// Keep the original roots and connection when reopening a multi-root or remote project.
struct ProjectRow {
    workspace: RecentWorkspace,
    name: String,
    path: String,
    branch: Option<String>,
}

impl ProjectRow {
    /// Only local repositories can supply a branch without opening a remote connection.
    async fn load(workspace: RecentWorkspace, fs: &dyn fs::Fs) -> Option<Self> {
        let root = workspace.paths.ordered_paths().next()?;
        let name = workspace
            .paths
            .ordered_paths()
            .map(|path| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
            })
            .collect::<Vec<_>>()
            .join(", ");
        let (path, branch) = match &workspace.location {
            SerializedWorkspaceLocation::Local => {
                let branch = if let Some(repo) =
                    project::discover_confirmed_root_repo_metadata(root, fs).await
                {
                    fs.load(&repo.repository_dir.join("HEAD"))
                        .await
                        .log_err()
                        .and_then(|head| {
                            head.trim()
                                .strip_prefix("ref: refs/heads/")
                                .map(str::to_owned)
                        })
                } else {
                    None
                };
                (root.compact().display().to_string(), branch)
            }
            SerializedWorkspaceLocation::Remote(connection) => (
                format!("{} · {}", connection.display_name(), root.display()),
                None,
            ),
        };
        Some(Self {
            workspace,
            name,
            path,
            branch,
        })
    }

    /// Paths distinguish projects with the same display name.
    fn matches(&self, query: &str) -> bool {
        self.name.to_lowercase().contains(query) || self.path.to_lowercase().contains(query)
    }
}

/// A startup window independent of the editor, so opening it never persists a scratch workspace.
struct Welcome {
    state: Arc<AppState>,
    /// Build hashes belong in About; the welcome sidebar needs a readable release version.
    version: SharedString,
    search: Entity<Editor>,
    projects: Option<Vec<ProjectRow>>,
    /// Track identity across search and history changes.
    selected: Option<WorkspaceId>,
    error: Option<String>,
    _workspace_opened: Subscription,
}

impl Welcome {
    /// Read history after the first frame can be drawn and dismiss the chooser on project handoff.
    fn new(state: Arc<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                font_size: Some(WELCOME_TEXT.into()),
                ..Default::default()
            });
            editor.set_placeholder_text("Search projects", window, cx);
            editor
        });
        search.focus_handle(cx).focus(window, cx);
        cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited { .. }) {
                this.selected = None;
                cx.notify();
            }
        })
        .detach();
        let handle = window.window_handle();
        let workspace_opened = cx.observe_new::<MultiWorkspace>(move |_, _, cx| {
            cx.defer(move |cx| {
                handle
                    .update(cx, |_, window, _| window.remove_window())
                    .log_err();
            });
        });
        let db = WorkspaceDb::global(cx);
        let fs = state.fs.clone();
        let load = cx.background_spawn(async move {
            let mut rows = Vec::new();
            for workspace in db.recent_project_workspaces(fs.as_ref()).await? {
                if let Some(row) = ProjectRow::load(workspace, fs.as_ref()).await {
                    rows.push(row);
                }
            }
            anyhow::Ok(rows)
        });
        cx.spawn(async move |this, cx| {
            let result = load.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(rows) => this.projects = Some(rows),
                    Err(error) => {
                        this.error = Some(format!("Could not load recent projects: {error}"))
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
        let mut version = release_channel::AppVersion::global(cx);
        version.build = semver::BuildMetadata::EMPTY;
        Self {
            state,
            version: version.to_string().into(),
            search,
            projects: None,
            selected: None,
            error: None,
            _workspace_opened: workspace_opened,
        }
    }

    /// Native choosers preserve cancellation and never overwrite files when creating a project folder.
    fn choose(&self, create: bool, window: &mut Window, cx: &mut Context<Self>) {
        let choice: Task<Result<Option<Vec<PathBuf>>>> = if create {
            let choice = cx.prompt_for_new_path(paths::home_dir(), Some("Untitled"));
            cx.background_spawn(async move {
                let Some(path) = choice.await?? else {
                    return Ok(None);
                };
                smol::fs::create_dir(&path)
                    .await
                    .with_context(|| format!("Could not create {}", path.display()))?;
                Ok(Some(vec![path]))
            })
        } else {
            let choice = cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("Open Project".into()),
            });
            cx.background_spawn(async move { choice.await? })
        };
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            if let Some(paths) = choice.await? {
                cx.update(|cx| workspace::open_paths(&paths, state, Default::default(), cx))
                    .await?;
            }
            anyhow::Ok(())
        })
        .detach_and_prompt_err("Could not open project", window, cx, |_, _, _| None);
    }

    /// Use the same local and remote workspace openers as the recent-project picker.
    fn reopen(&self, project: &RecentWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        let paths = project.paths.ordered_paths().cloned().collect::<Vec<_>>();
        let location = project.location.clone();
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            match location {
                SerializedWorkspaceLocation::Local => {
                    cx.update(|cx| workspace::open_paths(&paths, state, Default::default(), cx))
                        .await?;
                }
                SerializedWorkspaceLocation::Remote(mut options) => {
                    if let remote::RemoteConnectionOptions::Ssh(ssh) = &mut options {
                        cx.update(|cx| {
                            recent_projects::RemoteSettings::get_global(cx)
                                .fill_connection_options_from_settings(ssh)
                        });
                    }
                    recent_projects::open_remote_project(
                        options,
                        paths,
                        state,
                        Default::default(),
                        cx,
                    )
                    .await?;
                }
            }
            anyhow::Ok(())
        })
        .detach_and_prompt_err("Could not reopen project", window, cx, |_, _, _| None);
    }

    /// Remove the same group as the recent-project picker and update the visible list after persistence.
    fn remove_recent(&self, project: RecentWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        let db = WorkspaceDb::global(cx);
        let fs = self.state.fs.clone();
        let deleted = cx.background_spawn(async move {
            db.delete_recent_workspace_group(&project, fs.as_ref())
                .await
        });
        cx.spawn(async move |this, cx| {
            let ids = deleted.await?;
            cx.update(|cx| {
                if let Some(history) = HistoryManager::global(cx) {
                    history.update(cx, |history, cx| {
                        for id in &ids {
                            history.delete_history(*id, cx);
                        }
                    });
                }
            });
            this.update(cx, |this, cx| {
                if let Some(rows) = &mut this.projects {
                    rows.retain(|row| !ids.contains(&row.workspace.workspace_id));
                }
                if this.selected.is_some_and(|id| ids.contains(&id)) {
                    this.selected = None;
                }
                cx.notify();
            })
        })
        .detach_and_prompt_err(
            "Could not remove recent project",
            window,
            cx,
            |_, _, _| None,
        );
    }

    /// Bind each menu to the project that opened it, even if the visible list changes.
    fn project_menu(
        &self,
        project: &RecentWorkspace,
        cx: &Context<Self>,
    ) -> PopoverMenu<ContextMenu> {
        let project = project.clone();
        let view = cx.weak_entity();
        let dots =
            theme::studio_icon_path("platform/general/moreVertical", cx.theme().appearance());
        PopoverMenu::new((
            "recent-project-menu",
            i64::from(project.workspace_id) as usize,
        ))
        .anchor(gpui::Anchor::TopRight)
        .attach(gpui::Anchor::BottomRight)
        .trigger(
            ButtonLike::new("project-actions")
                .aria_label("Project actions")
                .size(ButtonSize::Compact)
                .child(Icon::from_path(dots).size(IconSize::Small)),
        )
        .menu(move |window, cx| {
            let open_view = view.clone();
            let remove_view = view.clone();
            let open_project = project.clone();
            let remove_project = project.clone();
            let local_path = match &project.location {
                SerializedWorkspaceLocation::Local => project.paths.ordered_paths().next().cloned(),
                SerializedWorkspaceLocation::Remote(_) => None,
            };
            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                menu.entry("Open Selected", None, move |window, cx| {
                    open_view
                        .update(cx, |view, cx| view.reopen(&open_project, window, cx))
                        .log_err();
                })
                .item(
                    ContextMenuEntry::new(if cfg!(target_os = "macos") {
                        "Reveal in Finder"
                    } else {
                        "Reveal in File Manager"
                    })
                    .disabled(local_path.is_none())
                    .handler(move |_, cx| {
                        if let Some(path) = &local_path {
                            cx.reveal_path(path);
                        }
                    }),
                )
                .separator()
                .entry("Remove from Recent Projects", None, move |window, cx| {
                    remove_view
                        .update(cx, |view, cx| {
                            view.remove_recent(remove_project.clone(), window, cx)
                        })
                        .log_err();
                })
            }))
        })
    }

    /// Project dialogs install their action handlers on an initialized workspace.
    fn open_dialog(
        &self,
        action: Box<dyn Action>,
        error: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            let workspace = workspace::get_any_active_multi_workspace(state, cx.clone()).await?;
            workspace.update(cx, |_, window, cx| window.dispatch_action(action, cx))?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err(error, window, cx, |_, _, _| None);
    }

    /// Keep the secondary open command accessible without widening the primary action buttons.
    fn more_actions(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        PopoverMenu::new("welcome-more")
            .anchor(gpui::Anchor::TopRight)
            .attach(gpui::Anchor::BottomRight)
            .trigger(
                ButtonLike::new("welcome-more-trigger")
                    .aria_label("More project actions")
                    .width(px(24.))
                    .height(px(24.).into())
                    .child(
                        Icon::from_path(theme::studio_icon_path(
                            "platform/general/moreVertical",
                            cx.theme().appearance(),
                        ))
                        .size(IconSize::Custom(rems(1.))),
                    ),
            )
            .menu(move |window, cx| {
                let view = view.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.entry("Open Remote…", None, move |window, cx| {
                        view.update(cx, |view, cx| {
                            view.open_dialog(
                                Box::new(zed_actions::OpenRemote::default()),
                                "Could not open remote dialog",
                                window,
                                cx,
                            )
                        })
                        .log_err();
                    })
                }))
            })
    }
}

impl Render for Welcome {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let font = theme_settings::setup_ui_font(window, cx);
        let colors = cx.theme().colors();
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let mut list = v_flex()
            .id("recent-projects")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(12.))
            .py(px(12.));
        let visible = self
            .projects
            .iter()
            .flatten()
            .filter(|row| row.matches(&query));
        let selected = self
            .selected
            .and_then(|id| visible.clone().find(|row| row.workspace.workspace_id == id))
            .or_else(|| visible.clone().next())
            .map(|row| row.workspace.workspace_id);
        for row in visible {
            let id = row.workspace.workspace_id;
            let is_selected = Some(id) == self.selected;
            let badge = row
                .name
                .chars()
                .filter(|c| c.is_uppercase())
                .take(2)
                .collect::<String>();
            let badge = if badge.is_empty() {
                row.name.chars().take(2).collect::<String>().to_uppercase()
            } else {
                badge
            };
            let palette = [0x667ac4, 0x4c927d, 0xaf6698, 0x858f48, 0x9e754f];
            let tint = palette[row
                .path
                .bytes()
                .fold(0usize, |sum, b| sum.wrapping_add(b as usize))
                % palette.len()];
            list = list.child(
                h_flex()
                    .id(("recent-project", i64::from(id) as usize))
                    .w_full()
                    .group("welcome-project")
                    .flex_none()
                    .gap(px(12.))
                    .px(px(18.))
                    .py(px(9.))
                    .rounded_md()
                    .items_start()
                    .cursor_pointer()
                    .when(is_selected, |el| el.bg(colors.element_selected))
                    .when(!is_selected, |el| el.hover(|s| s.bg(colors.element_hover)))
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            this.selected = Some(id);
                            this.search.focus_handle(cx).focus(window, cx);
                            if event.click_count() == 2
                                && let Some(row) = this
                                    .projects
                                    .iter()
                                    .flatten()
                                    .find(|row| row.workspace.workspace_id == id)
                            {
                                this.reopen(&row.workspace, window, cx);
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .mt(px(1.))
                            .size(px(20.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .bg(gpui::rgb(tint))
                            .text_size(DETAIL_TEXT)
                            .text_color(gpui::white())
                            .child(badge),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .text_size(WELCOME_TEXT)
                            .line_height(rems(17.0 / 14.0))
                            .child(div().truncate().child(row.name.clone()))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(DETAIL_TEXT)
                                    .text_color(colors.icon_muted)
                                    .child(row.path.clone()),
                            )
                            .when_some(row.branch.as_ref(), |col, branch| {
                                col.child(
                                    h_flex()
                                        .gap(px(4.))
                                        .child(
                                            Icon::new(IconName::GitBranch)
                                                .size(IconSize::Custom(DETAIL_TEXT))
                                                .color(Color::Muted),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(DETAIL_TEXT)
                                                .text_color(colors.icon_muted)
                                                .child(branch.clone()),
                                        ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .my_auto()
                            .flex_none()
                            .when(!is_selected, |menu| {
                                menu.visible_on_hover("welcome-project")
                            })
                            .child(self.project_menu(&row.workspace, cx)),
                    ),
            );
        }
        if selected.is_none() {
            let message = self.error.as_deref().unwrap_or(if self.projects.is_none() {
                "Loading recent projects…"
            } else if query.is_empty() {
                "No recent projects"
            } else {
                "No matching projects"
            });
            list = list.child(
                div()
                    .px(px(18.))
                    .py(px(9.))
                    .text_size(WELCOME_TEXT)
                    .text_color(colors.text_muted)
                    .child(message.to_owned()),
            );
        }
        let primary_button = |id: &'static str, title: &'static str, width: f32| {
            ButtonLike::new(id)
                .aria_label(title)
                .style(ButtonStyle::OutlinedCustom(colors.border))
                .width(rems(width / 14.))
                .height(rems(24. / 14.).into())
                .child(div().text_size(WELCOME_TEXT).child(title))
        };
        let content =
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .bg(colors.panel_background)
                .text_color(colors.text)
                .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                    if let Some(row) = this
                        .projects
                        .iter()
                        .flatten()
                        .find(|row| Some(row.workspace.workspace_id) == selected)
                    {
                        this.reopen(&row.workspace, window, cx);
                    }
                }))
                .child(
                    h_flex()
                        .mx(px(12.))
                        .flex_none()
                        .flex_wrap()
                        .gap(px(6.))
                        .pl(px(8.))
                        .pr(px(3.))
                        .py(px(17.))
                        .min_h(px(60.))
                        .border_b_1()
                        .border_color(colors.border_variant)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w(px(76.))
                                .gap(px(8.))
                                .child(
                                    Icon::from_path(theme::studio_icon_path(
                                        "platform/general/search",
                                        cx.theme().appearance(),
                                    ))
                                    .size(IconSize::Custom(rems(16. / 14.)))
                                    .color(Color::Muted),
                                )
                                .child(div().flex_1().min_w_0().child(self.search.clone())),
                        )
                        .child(primary_button("new-project", "New Project", 101.).on_click(
                            cx.listener(|this, _, window, cx| this.choose(true, window, cx)),
                        ))
                        .child(primary_button("open-project", "Open", 72.).on_click(
                            cx.listener(|this, _, window, cx| this.choose(false, window, cx)),
                        ))
                        .child(
                            primary_button("clone-project", "Clone Repository", 132.).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.open_dialog(
                                        Box::new(git::Clone),
                                        "Could not open repository dialog",
                                        window,
                                        cx,
                                    )
                                }),
                            ),
                        )
                        .child(self.more_actions(cx)),
                )
                .child(list);
        let panels = h_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .child(
                v_flex()
                    .w(px(225.))
                    .h_full()
                    .flex_none()
                    .bg(colors.element_disabled)
                    .border_r_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .mt(px(28.))
                            .mx(px(16.))
                            .gap(px(10.))
                            .child(gpui::img("images/andcode.png").size(px(28.)).flex_none())
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .text_size(WELCOME_TEXT)
                                    .line_height(rems(16. / 14.))
                                    .text_color(colors.text)
                                    .child("AndCode")
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(rems(11. / 14.))
                                            .text_color(colors.text_muted)
                                            .child(self.version.clone()),
                                    ),
                            ),
                    ),
            )
            .child(content);
        v_flex()
            .size_full()
            .font(font)
            .when(cfg!(target_os = "macos"), |root| {
                root.child(
                    h_flex()
                        .h(px(30.))
                        .flex_none()
                        .justify_center()
                        .bg(colors.element_disabled)
                        .border_b_1()
                        .border_color(colors.border_variant)
                        .font_family(".SystemUIFont")
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .text_color(colors.text_muted)
                        .on_mouse_down(gpui::MouseButton::Left, |event, window, _| {
                            if event.click_count == 2 {
                                window.titlebar_double_click();
                            } else {
                                window.start_window_move();
                            }
                        })
                        .child(WELCOME_TITLE),
                )
            })
            .child(panels)
    }
}
