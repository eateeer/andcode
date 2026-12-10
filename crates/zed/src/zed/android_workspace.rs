#[path = "android_workspace/logcat.rs"]
mod logcat;
use logcat::LogcatPanel;

#[path = "android_workspace/run_controls.rs"]
mod run_controls;
#[path = "android_workspace/search_everywhere.rs"]
mod search_everywhere;
use run_controls::{RunControls, RunStatusItem};

use std::{
    cell::Cell,
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use collections::HashSet;
use fs::Fs;
use git_ui::{git_graph, git_panel::GitPanel};
use gpui::{
    Action, AppContext as _, Entity, EventEmitter, FocusHandle, Focusable, Task, WeakEntity,
    actions,
};
use project::git_store::GitStoreEvent;
use project_panel::ProjectPanel;
use terminal_view::terminal_panel::TerminalPanel;
use ui::{Tooltip, prelude::*};
use util::ResultExt;
use workspace::{
    Panel, StudioProjectAccent, ToolRailLayout, Workspace,
    dock::{DockPosition, PanelEvent},
};

actions!(
    android,
    [
        /// Builds and launches the selected Android configuration.
        Run,
        /// Stops the current Android build or running application.
        Stop,
        /// Searches project files, symbols, and available commands.
        SearchEverywhere,
        /// Toggles the Android tool window layout for this workspace.
        ToggleWorkspaceLayout,
        /// Opens or closes the device Logcat window.
        ToggleLogcat,
        /// Opens or closes the Device Explorer layout preview.
        ToggleDeviceExplorer,
    ]
);

const RAIL_WIDTH: f32 = 36.;

pub(super) fn init(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<()> {
    let status = cx.new(|_| RunStatusItem(workspace.tool_rail_layout.clone()));
    workspace
        .status_bar()
        .update(cx, |bar, cx| bar.add_right_item(status, window, cx));
    workspace.register_action(|workspace, _: &SearchEverywhere, window, cx| {
        search_everywhere::toggle(workspace, window, cx);
    });
    workspace.register_action_renderer(|div, workspace, _, cx| {
        let controls = workspace
            .tool_rail_layout
            .read(cx)
            .as_ref()
            .and_then(|layout| layout.title_bar.clone().downcast::<RunControls>().ok());
        div.when_some(controls, |div, controls| {
            div.on_action({
                let controls = controls.clone();
                move |_: &Run, _, cx| controls.update(cx, RunControls::run)
            })
            .on_action(move |_: &Stop, _, cx| controls.update(cx, RunControls::stop))
        })
    });
    let manual = Rc::new(Cell::new(false));
    workspace.register_action({
        let manual = manual.clone();
        move |workspace, _: &ToggleWorkspaceLayout, window, cx| {
            let root = if workspace.tool_rail_layout.read(cx).is_some() {
                None
            } else {
                let project = workspace.project().read(cx);
                if !project.is_local() {
                    workspace.show_error("Open a local folder to use the Android workspace.", cx);
                    return;
                }
                let Some(tree) = project.visible_worktrees(cx).next() else {
                    workspace.show_error("Open a Gradle project folder first.", cx);
                    return;
                };
                Some(tree.read(cx).abs_path())
            };
            manual.set(true);
            set_layout(workspace, root, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &ToggleLogcat, window, cx| {
        toggle_panel::<LogcatPanel>(workspace, window, cx);
    });
    workspace.register_action(|workspace, _: &ToggleDeviceExplorer, window, cx| {
        toggle_panel::<PreviewPanel<ToggleDeviceExplorer>>(workspace, window, cx);
    });
    let project = workspace.project().clone();
    let generation = Rc::new(Cell::new(0u64));
    cx.subscribe_in(&project, window, {
        let manual = manual.clone();
        let generation = generation.clone();
        move |workspace, _, event, window, cx| {
            if matches!(
                event,
                project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_)
            ) {
                detect(workspace, manual.clone(), generation.clone(), window, cx).detach();
            }
        }
    })
    .detach();
    detect(workspace, manual, generation, window, cx)
}

fn detect(
    workspace: &Workspace,
    manual: Rc<Cell<bool>>,
    generation: Rc<Cell<u64>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<()> {
    let project = workspace.project().read(cx);
    if manual.get() || !project.is_local() {
        return Task::ready(());
    }
    let revision = generation.get() + 1;
    generation.set(revision);
    let roots: Vec<_> = project
        .visible_worktrees(cx)
        .map(|tree| tree.read(cx).abs_path())
        .collect();
    let fs = project.fs().clone();
    cx.spawn_in(window, async move |workspace, cx| {
        let mut selected_root = None;
        for root in roots {
            if is_android_project(&root, &fs).await {
                selected_root = Some(root);
                break;
            }
        }
        if generation.get() == revision && !manual.get() {
            workspace
                .update_in(cx, |workspace, window, cx| {
                    set_layout(workspace, selected_root, window, cx)
                })
                .log_err();
        }
    })
}

async fn is_android_project(root: &Path, fs: &Arc<dyn Fs>) -> bool {
    if !fs.is_file(&root.join("settings.gradle")).await
        && !fs.is_file(&root.join("settings.gradle.kts")).await
    {
        return false;
    }
    for relative_path in [
        "build.gradle.kts",
        "build.gradle",
        "app/build.gradle.kts",
        "app/build.gradle",
        "gradle/libs.versions.toml",
        "settings.gradle.kts",
        "settings.gradle",
    ] {
        let path = root.join(relative_path);
        if fs.is_file(&path).await
            && let Some(script) = fs.load(&path).await.log_err()
            && has_android_plugin(&script)
        {
            return true;
        }
    }
    false
}

fn has_android_plugin(script: &str) -> bool {
    script.lines().any(|line| {
        let code = line
            .split("//")
            .next()
            .unwrap_or_default()
            .split('#')
            .next()
            .unwrap_or_default()
            .trim();
        if code.starts_with("/*") || code.starts_with('*') {
            return false;
        }
        code.split(['\'', '"']).enumerate().any(|(i, token)| {
            i % 2 == 1
                && (matches!(
                    token,
                    "com.android.application"
                        | "com.android.library"
                        | "com.android.dynamic-feature"
                        | "com.android.test"
                ) || token.starts_with("com.android.tools.build:gradle:"))
        })
    })
}

fn set_layout(
    workspace: &mut Workspace,
    root: Option<Arc<Path>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace
        .tool_rail_layout
        .read(cx)
        .as_ref()
        .and_then(|layout| layout.title_bar.clone().downcast::<RunControls>().ok())
        .as_ref()
        .map(|controls| controls.read(cx).root.as_path())
        == root.as_deref()
    {
        return;
    }
    let controls =
        root.map(|root| cx.new(|cx| RunControls::new(workspace, root.to_path_buf(), cx)));
    let layout = controls.as_ref().map(|controls| {
        let left = cx.new(|cx| ToolRail::new(workspace, DockPosition::Left, controls.clone(), cx));
        let right =
            cx.new(|cx| ToolRail::new(workspace, DockPosition::Right, controls.clone(), cx));
        ToolRailLayout {
            left: left.into(),
            right: right.into(),
            title_bar: controls.clone().into(),
            module_directories: Default::default(),
            excluded_directories: Default::default(),
            project_accent: None,
            project_title: None,
            initial_left_width: (window.viewport_size().width - px(RAIL_WIDTH * 2.)) * 0.21,
            panels: vec![
                (ProjectPanel::persistent_name(), DockPosition::Left),
                (GitPanel::persistent_name(), DockPosition::Left),
                (TerminalPanel::persistent_name(), DockPosition::Bottom),
            ],
        }
    });
    workspace.tool_rail_layout.update(cx, |current, cx| {
        *current = layout;
        cx.notify();
    });
    if let Some(panel) = workspace.panel::<LogcatPanel>(cx) {
        workspace.remove_panel(&panel, window, cx);
    }
    if let Some(panel) = workspace.panel::<PreviewPanel<ToggleDeviceExplorer>>(cx) {
        workspace.remove_panel(&panel, window, cx);
    }
    if let Some(controls) = controls {
        let root = controls.read(cx).root.clone();
        let fs = workspace.project().read(cx).fs().clone();
        let layout_handle = workspace.tool_rail_layout.downgrade();
        let controls_id = controls.entity_id();
        cx.spawn(async move |_, cx| {
            let (modules, title) = studio_project_labels(&root, &fs).await;
            let (exclusions, accent) = futures::join!(
                studio_excluded_directories(&root, &modules, &fs),
                studio_project_accent(&root, &fs),
            );
            layout_handle
                .update(cx, |layout, cx| {
                    if let Some(layout) = layout
                        && layout.title_bar.entity_id() == controls_id
                    {
                        layout.module_directories = modules;
                        layout.excluded_directories = exclusions;
                        layout.project_accent = accent;
                        layout.project_title = title.map(|name| (root, name));
                        cx.notify();
                    }
                })
                .log_err();
        })
        .detach();
        let logcat = cx.new(|cx| LogcatPanel::new(window, controls.clone(), cx));
        let explorer = cx.new(|cx| PreviewPanel::<ToggleDeviceExplorer>::new(window, controls, cx));
        workspace.add_panel(logcat, window, cx);
        workspace.add_panel(explorer, window, cx);
    }
    cx.notify();
}

async fn studio_project_labels(
    root: &Path,
    fs: &Arc<dyn Fs>,
) -> (HashSet<PathBuf>, Option<SharedString>) {
    let metadata = root.join(".idea/gradle.xml");
    let mut modules = HashSet::default();
    if fs.is_file(&metadata).await
        && let Some(text) = fs.load(&metadata).await.log_err()
        && let Some(document) = roxmltree::Document::parse(&text).log_err()
    {
        for set in document
            .descendants()
            .filter(|node| node.has_tag_name("option") && node.attribute("name") == Some("modules"))
        {
            for entry in set.descendants().filter_map(|node| node.attribute("value")) {
                if let Some(relative) = entry.strip_prefix("$PROJECT_DIR$/") {
                    modules.insert(root.join(relative));
                }
            }
        }
    }
    modules.insert(root.to_path_buf());
    let name_file = root.join(".idea/.name");
    let title = if fs.is_file(&name_file).await {
        fs.load(&name_file).await.log_err().and_then(|text| {
            let name = text.trim();
            (!name.is_empty() && root.file_name().and_then(|part| part.to_str()) != Some(name))
                .then(|| SharedString::from(name.to_owned()))
        })
    } else {
        None
    };
    (modules, title)
}

/// Islands stores a zero-based palette index or a custom color in the local workspace.
async fn studio_project_accent(root: &Path, fs: &Arc<dyn Fs>) -> Option<StudioProjectAccent> {
    // Islands' matching light and dark toolbar stops, ordered by the saved associatedIndex.
    const ISLANDS_ACCENTS: [(u32, u32); 9] = [
        (0xfcdfda, 0x724037),
        (0xf5e5d1, 0x5f461c),
        (0xe6f0c7, 0x4f4f1c),
        (0xc7e5fe, 0x254d6f),
        (0xd6dfff, 0x3f448d),
        (0xf1dae3, 0x723b56),
        (0xe9dbf0, 0x633d75),
        (0xc5eded, 0x22534b),
        (0xccf0da, 0x2d522e),
    ];
    let path = root.join(".idea/workspace.xml");
    if !fs.is_file(&path).await {
        return None;
    }
    let xml = fs.load(&path).await.log_err()?;
    let document = roxmltree::Document::parse(&xml).log_err()?;
    let component = document.descendants().find(|node| {
        node.has_tag_name("component") && node.attribute("name") == Some("ProjectColorInfo")
    })?;
    let color: serde_json::Value = serde_json::from_str(component.text()?).log_err()?;
    if let Some(custom) = color["customColor"]
        .as_str()
        .filter(|value| !value.is_empty())
        && let Ok(custom) = u32::from_str_radix(custom.trim_start_matches('#'), 16)
    {
        // Custom colors can be saturated; blend them with the chrome in either theme.
        let accent = gpui::Hsla::from(gpui::rgb(custom)).opacity(0.55);
        return Some(StudioProjectAccent {
            light: accent,
            dark: accent,
        });
    }
    let index = usize::try_from(color["associatedIndex"].as_u64()?).ok()?;
    let &(light, dark) = ISLANDS_ACCENTS.get(index)?;
    Some(StudioProjectAccent {
        light: gpui::rgb(light).into(),
        // The light swatches are already pastel. Soften only the saturated dark palette.
        dark: gpui::Hsla::from(gpui::rgb(dark)).opacity(0.55),
    })
}

/// Studio stores explicit exclusions in the module descriptors listed by the project.
async fn studio_excluded_directories(
    root: &Path,
    modules: &HashSet<PathBuf>,
    fs: &Arc<dyn Fs>,
) -> HashSet<PathBuf> {
    let mut excluded: HashSet<_> = modules.iter().map(|module| module.join("build")).collect();
    excluded.insert(root.join(".gradle"));
    let index = root.join(".idea/modules.xml");
    if !fs.is_file(&index).await {
        return excluded;
    }
    let Some(xml) = fs.load(&index).await.log_err() else {
        return excluded;
    };
    let Some(index) = roxmltree::Document::parse(&xml).log_err() else {
        return excluded;
    };
    for module in index
        .descendants()
        .filter(|node| node.has_tag_name("module"))
    {
        let Some(path) = module
            .attribute("filepath")
            .and_then(|path| path.strip_prefix("$PROJECT_DIR$/"))
            .map(|path| util::paths::normalize_path(&root.join(path)))
            .filter(|path| {
                path.starts_with(root) && path.extension().is_some_and(|ext| ext == "iml")
            })
        else {
            continue;
        };
        let Some(parent) = path.parent() else {
            continue;
        };
        let Some(xml) = fs.load(&path).await.log_err() else {
            continue;
        };
        let Some(document) = roxmltree::Document::parse(&xml).log_err() else {
            continue;
        };
        for folder in document
            .descendants()
            .filter(|node| node.has_tag_name("excludeFolder"))
        {
            let Some(url) = folder.attribute("url") else {
                continue;
            };
            let directory = url
                .strip_prefix("file://$MODULE_DIR$/")
                .map(|path| parent.join(path))
                .or_else(|| {
                    url.strip_prefix("file://$PROJECT_DIR$/")
                        .map(|path| root.join(path))
                });
            if let Some(directory) = directory.map(|path| util::paths::normalize_path(&path))
                && directory.starts_with(root)
            {
                excluded.insert(directory);
            }
        }
    }
    excluded
}

fn toggle_panel<P: Panel>(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(dock) = workspace
        .all_docks()
        .into_iter()
        .find(|dock| dock.read(cx).panel_index_for_type::<P>().is_some())
    else {
        return;
    };
    let dock = dock.read(cx);
    let position = dock.position();
    if dock
        .visible_panel()
        .is_some_and(|panel| panel.persistent_name() == P::persistent_name())
    {
        workspace.toggle_dock(position, window, cx);
    } else {
        workspace.reveal_panel::<P>(window, cx);
        workspace.focus_panel::<P>(window, cx);
    }
}

struct ToolRail {
    workspace: WeakEntity<Workspace>,
    side: DockPosition,
    controls: Entity<RunControls>,
}

impl ToolRail {
    fn new(
        workspace: &Workspace,
        side: DockPosition,
        controls: Entity<RunControls>,
        cx: &mut Context<Self>,
    ) -> Self {
        for dock in workspace.all_docks() {
            cx.observe(dock, |_, _, cx| cx.notify()).detach();
        }
        if side == DockPosition::Left {
            let git_store = workspace.project().read(cx).git_store().clone();
            cx.subscribe(&git_store, |_, _, event, cx| {
                if matches!(
                    event,
                    GitStoreEvent::ActiveRepositoryChanged(_)
                        | GitStoreEvent::RepositoryAdded
                        | GitStoreEvent::RepositoryRemoved(_)
                ) {
                    cx.notify();
                }
            })
            .detach();
            if let Some(entity) = workspace.weak_handle().upgrade() {
                cx.subscribe(&entity, |_, _, event, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        cx.notify();
                    }
                })
                .detach();
            }
        }
        Self {
            workspace: workspace.weak_handle(),
            side,
            controls,
        }
    }

    fn panel_button<P: Panel>(&self, label: &'static str, icon: IconName, cx: &App) -> IconButton {
        let workspace = self.workspace.clone();
        let dock = workspace.upgrade().and_then(|workspace| {
            workspace
                .read(cx)
                .all_docks()
                .into_iter()
                .find(|dock| dock.read(cx).panel_index_for_type::<P>().is_some())
                .cloned()
        });
        let open = dock
            .as_ref()
            .and_then(|dock| dock.read(cx).visible_panel())
            .is_some_and(|panel| panel.persistent_name() == P::persistent_name());
        tool_button(label, icon, cx)
            .aria_expanded(open)
            .toggle_state(open)
            .disabled(dock.is_none())
            .on_click(move |_, window, cx| {
                workspace
                    .update(cx, |workspace, cx| toggle_panel::<P>(workspace, window, cx))
                    .log_err();
            })
    }
}

impl Render for ToolRail {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let rail = v_flex()
            .h_full()
            .flex_none()
            .w(px(RAIL_WIDTH))
            .py_1()
            .items_center()
            .gap(px(5.))
            .bg(colors.title_bar_background)
            .border_color(colors.border);
        if self.side == DockPosition::Right {
            return rail
                .child(
                    self.controls
                        .read(cx)
                        .device_menu(self.controls.downgrade(), true, cx),
                )
                .child(self.panel_button::<PreviewPanel<ToggleDeviceExplorer>>(
                    "Device Explorer",
                    IconName::StudioDeviceExplorer,
                    cx,
                ));
        }
        let workspace = self.workspace.upgrade();
        let workspace = workspace.as_ref().map(|workspace| workspace.read(cx));
        let has_repository = workspace
            .is_some_and(|workspace| workspace.project().read(cx).active_repository(cx).is_some());
        let graph_open = workspace.is_some_and(|workspace| {
            workspace
                .active_item_as::<git_graph::GitGraph>(cx)
                .is_some()
        });
        let has_terminal = workspace.is_some_and(|workspace| {
            workspace.project().read(cx).supports_terminal(cx)
                && workspace.panel::<TerminalPanel>(cx).is_some()
        });
        rail.child(self.panel_button::<ProjectPanel>("Project", IconName::StudioProject, cx))
            .child(self.panel_button::<GitPanel>("Commit", IconName::StudioCommit, cx))
            .child(
                self.controls
                    .read(cx)
                    .config_menu(self.controls.downgrade(), true, cx),
            )
            .child(div().flex_1())
            .child(self.panel_button::<LogcatPanel>("Logcat", IconName::StudioLogcat, cx))
            .child(
                tool_button("Git", IconName::StudioGit, cx)
                    .disabled(!has_repository)
                    .toggle_state(graph_open)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(git_graph::Open), cx)
                    }),
            )
            .child(
                self.panel_button::<TerminalPanel>("Terminal", IconName::StudioTerminal, cx)
                    .disabled(!has_terminal),
            )
    }
}

/// Studio's monochrome SVGs use different strokes on light and dark surfaces.
fn studio_icon_color(cx: &App) -> Color {
    let stroke = if cx.theme().appearance().is_light() {
        0x6c707e
    } else {
        0xced0d6
    };
    Color::Custom(gpui::rgb(stroke).into())
}

fn tool_button(label: &'static str, icon: IconName, cx: &App) -> IconButton {
    IconButton::new(label, icon)
        .icon_color(studio_icon_color(cx))
        .icon_size(IconSize::Custom(rems_from_px(20_f32)))
        .size(ButtonSize::Large)
        .width(px(30.))
        .selected_style(ButtonStyle::Tinted(ui::TintColor::Selected))
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

trait PreviewTool: Action + Default {
    const NAME: &'static str;
    const KEY: &'static str;
    const POSITION: DockPosition;
}

impl PreviewTool for ToggleDeviceExplorer {
    const NAME: &'static str = "Device Explorer";
    const KEY: &'static str = "android_device_explorer";
    const POSITION: DockPosition = DockPosition::Right;
}

struct PreviewPanel<T> {
    focus: FocusHandle,
    controls: Entity<RunControls>,
    tool: PhantomData<T>,
    initial_size: Pixels,
}

impl<T: PreviewTool> PreviewPanel<T> {
    fn new(window: &Window, controls: Entity<RunControls>, cx: &mut Context<Self>) -> Self {
        cx.observe(&controls, |_, _, cx| cx.notify()).detach();
        let viewport = window.viewport_size();
        let initial_size = if T::POSITION == DockPosition::Bottom {
            (viewport.height - px(60.)) * 0.45
        } else {
            (viewport.width - px(RAIL_WIDTH * 2.)) * 0.34
        };
        Self {
            controls,
            focus: cx.focus_handle(),
            tool: PhantomData,
            initial_size,
        }
    }
}

impl<T: PreviewTool> Focusable for PreviewPanel<T> {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl<T: PreviewTool> EventEmitter<PanelEvent> for PreviewPanel<T> {}

impl<T: PreviewTool> Panel for PreviewPanel<T> {
    fn persistent_name() -> &'static str {
        T::NAME
    }
    fn panel_key() -> &'static str {
        T::KEY
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        T::POSITION
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == T::POSITION
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        self.initial_size
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        None
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(T::NAME)
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(T::default())
    }
    fn activation_priority(&self) -> u32 {
        100
    }
}

impl<T: PreviewTool> Render for PreviewPanel<T> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let header = h_flex()
            .h_8()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(colors.border)
            .child(Label::new(T::NAME).weight(gpui::FontWeight::SEMIBOLD));
        let device = self
            .controls
            .read(cx)
            .device_menu(self.controls.downgrade(), false, cx);
        let panel = v_flex()
            .size_full()
            .track_focus(&self.focus)
            .bg(colors.panel_background);
        {
            panel
                .child(header)
                .child(h_flex().h(px(36.)).px_2().child(device))
                .child(
                    h_flex()
                        .px_2()
                        .gap_2()
                        .child(
                            Button::new("files", "Files")
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .disabled(true),
                        )
                        .child(Button::new("processes", "Processes").disabled(true)),
                )
                .child(
                    h_flex()
                        .px_2()
                        .gap_1()
                        .child(tool_button("Refresh", IconName::RotateCw, cx).disabled(true))
                        .child(tool_button("Export", IconName::Download, cx).disabled(true)),
                )
                .child(
                    h_flex()
                        .px_2()
                        .h(px(24.))
                        .border_y_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .flex_1()
                                .child(Label::new("Name").size(LabelSize::Small)),
                        )
                        .children([("Permissions", 82.), ("Date", 76.), ("Size", 44.)].map(
                            |(name, width)| {
                                div()
                                    .w(px(width))
                                    .border_l_1()
                                    .border_color(colors.border)
                                    .pl_1()
                                    .child(Label::new(name).size(LabelSize::Small))
                            },
                        )),
                )
                .child(
                    div().p_3().child(
                        Label::new("Device files are unavailable in layout preview.")
                            .color(Color::Muted),
                    ),
                )
        }
    }
}
