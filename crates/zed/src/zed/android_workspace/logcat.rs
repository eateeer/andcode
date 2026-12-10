#[path = "logcat/capture.rs"]
mod capture;
#[path = "logcat/query.rs"]
mod query;
#[path = "logcat/source.rs"]
mod source;

use std::{collections::VecDeque, sync::Arc, time::Duration};

use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use gpui::{
    Action, ClipboardItem, Empty, Entity, EventEmitter, FocusHandle, Focusable, FollowMode,
    HighlightStyle, InteractiveText, ListAlignment, ListState, MouseButton, ScrollHandle,
    StyledText, Task, UnderlineStyle, list,
};
use ui::{
    ContextMenu, IconPosition, PopoverMenu, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Panel,
    dock::{DockPosition, PanelEvent},
};

use super::{ToggleLogcat, run_controls::RunControls};
use query::Query;
use source::{LEVELS, Names, Record};

const BUFFER_SIZE: usize = 10_000;
const FAVORITES_KEY: &str = "android.logcat.favorite_queries";

#[derive(Clone)]
struct Entry {
    record: Record,
    package: Arc<str>,
    process: Arc<str>,
}

impl Entry {
    fn line(&self) -> String {
        let r = &self.record;
        format!(
            "{} {}-{} {} {} {}: {}",
            r.time, r.pid, r.tid, self.package, LEVELS[r.priority as usize], r.tag, r.message
        )
    }
}

fn open_frame(
    workspace: &gpui::WeakEntity<workspace::Workspace>,
    file: &str,
    package: &str,
    row: u32,
    window: &mut Window,
    cx: &mut App,
) {
    use workspace::notifications::NotifyTaskExt;
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let trees: Vec<_> = workspace
        .read(cx)
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|tree| tree.read(cx).snapshot())
        .collect();
    let filename = file.to_owned();
    let suffix = format!("/{package}/{file}");
    let search = cx.background_spawn(async move {
        let mut paths = Vec::new();
        for tree in trees {
            paths.extend(
                tree.files(false, 0)
                    .filter(|entry| entry.path.file_name() == Some(&filename))
                    .map(|entry| (tree.id(), entry.path.clone())),
            );
        }
        if paths.len() > 1 {
            paths.retain(|(_, path)| path.as_unix_str().ends_with(&suffix));
        }
        anyhow::ensure!(
            paths.len() == 1,
            "Could not resolve {filename} to a unique project source file."
        );
        paths
            .pop()
            .ok_or_else(|| anyhow::anyhow!("Missing {filename}"))
    });
    let weak = workspace.downgrade();
    window
        .spawn(cx, async move |cx| {
            let path = search.await?;
            let task = workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_path(path, None, true, window, cx)
            })?;
            if let Some(editor) = task.await?.downcast::<Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    editor.go_to_singleton_buffer_point(language::Point::new(row, 0), window, cx)
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_notify_err(weak, window, cx);
}

fn button(label: &'static str, icon: IconName) -> IconButton {
    IconButton::new(label, icon)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .selected_style(ButtonStyle::Tinted(ui::TintColor::Selected))
}

struct Tab {
    view: Entity<LogView>,
    split: Option<Entity<LogView>>,
    vertical: bool,
}

pub(super) struct LogcatPanel {
    controls: Entity<RunControls>,
    tabs: Vec<Tab>,
    device_watch: Option<Task<()>>,
    active: usize,
    height: Pixels,
    focus: FocusHandle,
}

impl LogcatPanel {
    pub(super) fn new(
        window: &mut Window,
        controls: Entity<RunControls>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            controls,
            tabs: Vec::new(),
            device_watch: None,
            active: 0,
            focus: cx.focus_handle(),
            height: (window.viewport_size().height - px(60.)) * 0.45,
        }
    }

    fn view(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<LogView> {
        let view =
            cx.new(|cx| LogView::new(self.controls.clone(), self.tabs.is_empty(), window, cx));
        cx.subscribe_in(&view, window, |panel, view, event, window, cx| {
            let Some(tab) = panel.tabs.get_mut(panel.active) else {
                return;
            };
            match event {
                ViewEvent::CloseSplit => {
                    if tab.split.is_some() && *view == tab.view {
                        if let Some(other) = tab.split.take() {
                            tab.view = other;
                        }
                    } else {
                        tab.split = None;
                    }
                }
                ViewEvent::Split(vertical) => {
                    tab.vertical = *vertical;
                    if tab.split.is_none() {
                        let index = panel.active;
                        let new_view = panel.view(window, cx);
                        panel.tabs[index].split = Some(new_view);
                    }
                }
            }
            cx.notify();
        })
        .detach();
        view
    }

    fn add_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = self.tabs.len();
        self.tabs.push(Tab {
            view: self.view(window, cx),
            split: None,
            vertical: false,
        });
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            cx.emit(PanelEvent::Close);
        }
        if index < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        cx.notify();
    }
}

impl Focusable for LogcatPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.tabs
            .get(self.active)
            .map(|tab| tab.view.read(cx).editor.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
    }
}

impl EventEmitter<PanelEvent> for LogcatPanel {}

impl Panel for LogcatPanel {
    fn persistent_name() -> &'static str {
        "Logcat"
    }
    fn panel_key() -> &'static str {
        "android_logcat"
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        self.height
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        None
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Logcat")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleLogcat)
    }
    fn activation_priority(&self) -> u32 {
        103
    }
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && self.tabs.is_empty() {
            self.add_tab(window, cx);
        }
        self.device_watch.take();
        if active {
            self.controls
                .update(cx, |controls, cx| controls.refresh_devices(cx));
            self.device_watch = Some(cx.spawn(async |panel, cx| {
                loop {
                    smol::Timer::after(Duration::from_secs(3)).await;
                    if panel
                        .update(cx, |panel, cx| {
                            panel
                                .controls
                                .update(cx, |controls, cx| controls.refresh_devices(cx))
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        for tab in &self.tabs {
            for view in std::iter::once(&tab.view).chain(tab.split.iter()) {
                view.update(cx, |view, cx| {
                    view.active = active;
                    if active && view.reader.is_none() {
                        view.connect(cx);
                    }
                    if !active {
                        view.reader.take();
                        view.metadata.take();
                    }
                });
            }
        }
    }
}

impl Render for LogcatPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .bg(colors.editor_background)
            .child(
                h_flex()
                    .h(px(32.))
                    .flex_none()
                    .px_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        div().mr_2().child(
                            Label::new("Logcat")
                                .size(LabelSize::Small)
                                .weight(gpui::FontWeight::SEMIBOLD),
                        ),
                    )
                    .child(
                        h_flex()
                            .id("logcat-tabs")
                            .min_w_0()
                            .overflow_x_scroll()
                            .children(self.tabs.iter().enumerate().map(|(index, _)| {
                                h_flex()
                                    .id(("logcat-tab", index))
                                    .flex_none()
                                    .px_2()
                                    .h(px(24.))
                                    .border_1()
                                    .border_color(gpui::transparent_black())
                                    .rounded_sm()
                                    .gap_1()
                                    .cursor_pointer()
                                    .when(index == self.active, |tab| {
                                        tab.bg(colors.elevated_surface_background)
                                            .border_color(colors.border)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.active = index;
                                        cx.notify();
                                    }))
                                    .child(Label::new("Logcat").size(LabelSize::Small))
                                    .child(
                                        IconButton::new(("close-logcat", index), IconName::Close)
                                            .icon_size(IconSize::XSmall)
                                            .aria_label("Close tab")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.close_tab(index, cx);
                                            })),
                                    )
                            })),
                    )
                    .child(
                        button("New tab", IconName::Plus)
                            .on_click(cx.listener(|this, _, window, cx| this.add_tab(window, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        button("Hide Logcat", IconName::Dash)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
                    ),
            )
            .when_some(self.tabs.get(self.active), |panel, tab| {
                panel.child(
                    div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .when(tab.vertical, |d| d.flex_col())
                        .child(div().flex_1().min_w_0().min_h_0().child(tab.view.clone()))
                        .when_some(tab.split.as_ref(), |d, split| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .when(tab.vertical, |d| d.border_t_1())
                                    .when(!tab.vertical, |d| d.border_l_1())
                                    .border_color(colors.border)
                                    .child(split.clone()),
                            )
                        }),
                )
            })
    }
}

enum ViewEvent {
    Split(bool),
    CloseSplit,
}
impl EventEmitter<ViewEvent> for LogView {}

struct LogView {
    controls: Entity<RunControls>,
    editor: Entity<Editor>,
    focus: FocusHandle,
    follow_target: bool,
    chosen: Option<String>,
    serial: Option<String>,
    last_device: Option<String>,
    resume_time: Option<(i64, u32)>,
    active: bool,
    version: String,
    connection_error: Option<String>,
    metadata_error: Option<String>,
    reader: Option<Task<()>>,
    metadata: Option<Task<()>>,
    names: Names,
    mine: Vec<String>,
    records: VecDeque<Arc<Entry>>,
    frozen: Option<VecDeque<Arc<Entry>>>,
    visible: VecDeque<Arc<Entry>>,
    list: ListState,
    horizontal_scroll: ScrollHandle,
    selected: Option<Arc<Entry>>,
    query: Result<Query, String>,
    filter: String,
    sensitive: bool,
    wrap: bool,
    content_width: usize,
    age_timer: Option<Task<()>>,
    recording: Option<smol::channel::Sender<()>>,
    capture_pending: bool,
    details: bool,
    favorites: Vec<String>,
}

impl LogView {
    fn new(
        controls: Entity<RunControls>,
        follow_target: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(
                "Filter logs by package, tag, level, or message",
                window,
                cx,
            );
            editor
        });
        cx.subscribe(&editor, |this, editor, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.filter = editor.read(cx).text(cx);
                this.update_query(cx);
            }
        })
        .detach();
        cx.observe(&controls, |this, _, cx| this.sync_controls(cx))
            .detach();
        let list = ListState::new(0, ListAlignment::Top, px(160.));
        list.set_follow_mode(FollowMode::Tail);
        let favorites = KeyValueStore::global(cx)
            .read_kvp(FAVORITES_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        let chosen = (!follow_target)
            .then(|| {
                controls
                    .read(cx)
                    .selected_device()
                    .map(|dev| dev.serial.clone())
            })
            .flatten();
        let mut this = Self {
            controls,
            editor,
            focus: cx.focus_handle(),
            follow_target,
            chosen,
            serial: None,
            last_device: None,
            resume_time: None,
            active: true,
            version: String::new(),
            connection_error: None,
            metadata_error: None,
            reader: None,
            metadata: None,
            names: Names::default(),
            mine: Vec::new(),
            records: VecDeque::new(),
            frozen: None,
            visible: VecDeque::new(),
            list,
            horizontal_scroll: ScrollHandle::new(),
            selected: None,
            query: Ok(Query::All(Vec::new())),
            filter: String::new(),
            sensitive: false,
            wrap: false,
            content_width: 0,
            age_timer: None,
            recording: None,
            capture_pending: false,
            details: false,
            favorites,
        };
        this.sync_controls(cx);
        this
    }

    fn sync_controls(&mut self, cx: &mut Context<Self>) {
        let controls = self.controls.read(cx);
        let serial = match &self.chosen {
            Some(serial) => controls
                .devices
                .iter()
                .find(|dev| dev.online && &dev.serial == serial),
            None => controls.selected_device(),
        }
        .map(|dev| dev.serial.clone());
        let packages: Vec<_> = controls.packages().map(str::to_owned).collect();
        if self.mine != packages {
            self.mine = packages;
            self.refilter();
        }
        if self.serial != serial {
            self.recording.take();
            self.reader.take();
            self.metadata.take();
            self.serial = serial;
            if let Some(serial) = &self.serial {
                if self.last_device.as_ref() != Some(serial) {
                    self.last_device = Some(serial.clone());
                    self.restart(cx);
                } else {
                    self.connect(cx);
                }
            } else {
                self.connection_error =
                    Some("Device disconnected. Waiting for reconnection…".into());
            }
        }
        cx.notify();
    }

    fn clear(&mut self) {
        self.records.clear();
        if let Some(frozen) = &mut self.frozen {
            frozen.clear();
        }
        self.visible.clear();
        self.content_width = 0;
        self.selected = None;
        self.list.reset(0);
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        self.reader.take();
        self.metadata.take();
        self.clear();
        self.frozen = None;
        self.resume_time = None;
        self.version.clear();
        self.connect(cx);
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        self.connection_error = None;
        self.metadata_error = None;
        self.names = Names::default();
        let Some(serial) = self.serial.clone() else {
            return;
        };
        self.metadata = Some(cx.spawn({
            let serial = serial.clone();
            async move |this, cx| {
                let (version, names) =
                    futures::join!(source::version(&serial), source::names(&serial));
                if this
                    .update(cx, |view, cx| {
                        view.version = version.log_err().unwrap_or_default();
                        view.set_names(names, cx);
                    })
                    .is_err()
                {
                    return;
                }
                loop {
                    smol::Timer::after(Duration::from_secs(15)).await;
                    let names = source::names(&serial).await;
                    if this
                        .update(cx, |view, cx| view.set_names(names, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }));
        let since = self
            .resume_time
            .map(|(seconds, nanos)| {
                let next = i64::from(nanos) + 1;
                format!(
                    "{}.{:09}",
                    seconds + next / 1_000_000_000,
                    next % 1_000_000_000
                )
            })
            .unwrap_or_else(|| "2000".into());
        self.reader = Some(cx.spawn(async move |this, cx| {
            let (sender, receiver) = smol::channel::bounded(2048);
            let task =
                cx.background_spawn(async move { source::stream(&serial, &since, sender).await });
            while let Ok(first) = receiver.recv().await {
                smol::Timer::after(Duration::from_millis(75)).await;
                let batch = std::iter::once(first)
                    .chain(std::iter::from_fn(|| receiver.try_recv().ok()))
                    .take(2048)
                    .collect::<Vec<_>>();
                if this.update(cx, |view, cx| view.append(batch, cx)).is_err() {
                    return;
                }
            }
            if let Err(error) = task.await {
                this.update(cx, |view, cx| {
                    view.connection_error = Some(format!("{error:#}"));
                    view.metadata.take();
                    cx.notify();
                })
                .log_err();
            }
        }));
        cx.notify();
    }

    fn set_names(&mut self, result: anyhow::Result<Names>, cx: &mut Context<Self>) {
        match result {
            Ok(names) => {
                self.names = names;
                self.metadata_error = None;
                // Records can arrive before package discovery completes or before a new PID is known.
                let mut changed = false;
                for entry in &mut self.records {
                    if entry.package.is_empty() || entry.process.is_empty() {
                        let (package, process) = self.names.resolve(&entry.record);
                        if (!package.is_empty() && entry.package.is_empty())
                            || (!process.is_empty() && entry.process.is_empty())
                        {
                            let entry = Arc::make_mut(entry);
                            if entry.package.is_empty() {
                                entry.package = package;
                            }
                            if entry.process.is_empty() {
                                entry.process = process;
                            }
                            changed = true;
                        }
                    }
                }
                if changed && self.frozen.is_none() {
                    self.refilter();
                }
            }
            Err(error) => self.metadata_error = Some(format!("{error:#}")),
        }
        cx.notify();
    }

    fn append(&mut self, batch: Vec<Record>, cx: &mut Context<Self>) {
        let previous = self.visible.len();
        let now = chrono::Utc::now().timestamp();
        for record in batch {
            self.resume_time = Some((record.seconds, record.nanos));
            let (package, process) = self.names.resolve(&record);
            let entry = Arc::new(Entry {
                record,
                package,
                process,
            });
            if self.frozen.is_none()
                && self
                    .query
                    .as_ref()
                    .is_ok_and(|query| query.matches(&entry, &self.mine, now))
            {
                if !self.wrap {
                    self.content_width = self.content_width.max(entry.record.message.len());
                }
                self.visible.push_back(entry.clone());
            }
            self.records.push_back(entry);
        }
        let added = self.visible.len() - previous;
        let mut removed = 0;
        while self.records.len() > BUFFER_SIZE {
            if let Some(first) = self.records.pop_front()
                && self.frozen.is_none()
                && self
                    .visible
                    .front()
                    .is_some_and(|entry| Arc::ptr_eq(&first, entry))
            {
                self.visible.pop_front();
                removed += 1;
            }
        }
        if added != 0 {
            self.list.splice(previous..previous, added);
        }
        if removed != 0 {
            self.list.splice(0..removed, 0);
        }
        if added + removed > 0 || previous == 0 {
            cx.notify();
        }
    }

    fn update_query(&mut self, cx: &mut Context<Self>) {
        self.query = Query::compile(&self.filter, self.sensitive).map_err(|e| e.to_string());
        self.age_timer.take();
        if self.query.as_ref().is_ok_and(Query::uses_age) {
            self.age_timer = Some(cx.spawn(async |this, cx| {
                loop {
                    smol::Timer::after(Duration::from_secs(1)).await;
                    if this
                        .update(cx, |view, cx| {
                            if view.frozen.is_none() {
                                view.refilter();
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        self.refilter();
        cx.notify();
    }

    fn refilter(&mut self) {
        let now = chrono::Utc::now().timestamp();
        self.visible = self
            .frozen
            .as_ref()
            .unwrap_or(&self.records)
            .iter()
            .filter(|entry| {
                self.query
                    .as_ref()
                    .is_ok_and(|query| query.matches(entry, &self.mine, now))
            })
            .cloned()
            .collect();
        if !self.wrap {
            self.content_width = self
                .visible
                .iter()
                .map(|entry| entry.record.message.len())
                .max()
                .unwrap_or_default();
        }
        self.list.reset(self.visible.len());
        if self.list.is_following_tail() {
            self.list.scroll_to_end();
        }
    }

    fn toggle_favorite(&mut self, cx: &mut Context<Self>) {
        let store = KeyValueStore::global(cx);
        self.favorites = store
            .read_kvp(FAVORITES_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        if self.favorites.contains(&self.filter) {
            self.favorites.retain(|item| item != &self.filter);
        } else {
            self.favorites.push(self.filter.clone());
        }
        if let Some(json) = serde_json::to_string(&self.favorites).log_err() {
            db::write_and_log(cx, move || async move {
                store.write_kvp(FAVORITES_KEY.into(), json).await
            });
        }
        cx.notify();
    }

    fn device_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        let controls = self.controls.clone();
        let selected = self.serial.clone();
        let label = controls
            .read(cx)
            .devices
            .iter()
            .find(|dev| Some(&dev.serial) == selected.as_ref())
            .map(|dev| format!("{} ({})", dev.label, dev.serial))
            .unwrap_or_else(|| {
                self.chosen
                    .clone()
                    .unwrap_or_else(|| "No connected devices".into())
            });
        let label = if self.version.is_empty() {
            label
        } else {
            format!("{label}  {}", self.version)
        };
        PopoverMenu::new("logcat-devices")
            .trigger(
                Button::new("device", label)
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::StudioPhone).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    for dev in &controls.read(cx).devices {
                        let serial = dev.serial.clone();
                        let label = format!("{} ({serial})", dev.label);
                        let view = view.clone();
                        menu = if dev.online {
                            menu.toggleable_entry(
                                label,
                                selected.as_ref() == Some(&serial),
                                IconPosition::End,
                                None,
                                move |_, cx| {
                                    view.update(cx, |this, cx| {
                                        if this.follow_target {
                                            this.controls.update(cx, |controls, cx| {
                                                controls.select_device(serial.clone(), cx)
                                            });
                                        } else {
                                            this.chosen = Some(serial.clone());
                                            this.sync_controls(cx);
                                        }
                                    })
                                    .log_err();
                                },
                            )
                        } else {
                            menu.label(label)
                        };
                    }
                    let controls = controls.clone();
                    menu.separator()
                        .entry("Refresh devices", None, move |_, cx| {
                            controls.update(cx, |this, cx| this.refresh_devices(cx))
                        })
                }))
            })
    }

    fn saved_menu(&self) -> PopoverMenu<ContextMenu> {
        let editor = self.editor.clone();
        PopoverMenu::new("saved-queries")
            .trigger(button("Saved filters", IconName::FilterFunnel))
            .menu(move |window, cx| {
                let saved: Vec<String> = KeyValueStore::global(cx)
                    .read_kvp(FAVORITES_KEY)
                    .log_err()
                    .flatten()
                    .and_then(|json| serde_json::from_str(&json).log_err())
                    .unwrap_or_default();
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    if saved.is_empty() {
                        return menu.label("No saved filters");
                    }
                    for filter in saved {
                        let editor = editor.clone();
                        menu = menu.entry(filter.clone(), None, move |window, cx| {
                            editor.update(cx, |editor, cx| {
                                editor.set_text(filter.clone(), window, cx)
                            })
                        });
                    }
                    menu
                }))
            })
    }

    fn capture(&mut self, video: bool, window: &mut Window, cx: &mut Context<Self>) {
        use workspace::notifications::NotifyTaskExt;
        if video && self.recording.take().is_some() {
            cx.notify();
            return;
        }
        let Some(serial) = self.serial.clone() else {
            return;
        };
        let extension = if video { "mp4" } else { "png" };
        let name = format!(
            "Android-{}.{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S"),
            extension
        );
        let path = cx.prompt_for_new_path(paths::home_dir(), Some(&name));
        let workspace = self.controls.read(cx).workspace.clone();
        self.capture_pending = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async {
                let Some(path) = path.await?? else {
                    return Ok(());
                };
                let (sender, receiver) = smol::channel::bounded(1);
                let start = this.update(cx, |this, cx| {
                    if this.serial.as_ref() != Some(&serial) {
                        return false;
                    }
                    if video {
                        this.recording = Some(sender);
                    }
                    cx.notify();
                    true
                })?;
                if start {
                    cx.background_spawn(async move {
                        capture::save(serial, path, video.then_some(receiver)).await
                    })
                    .await?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Some(view) = this.upgrade() {
                view.update(cx, |this, cx| {
                    this.capture_pending = false;
                    this.recording = None;
                    cx.notify();
                });
            }
            result
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn copy(&self, cx: &mut App) {
        if let Some(entry) = &self.selected {
            cx.write_to_clipboard(ClipboardItem::new_string(entry.line()));
        }
    }

    fn navigate_error(&mut self, forward: bool, cx: &mut Context<Self>) {
        let current = self
            .selected
            .as_ref()
            .and_then(|selected| self.visible.iter().position(|e| Arc::ptr_eq(e, selected)))
            .unwrap_or_else(|| self.list.logical_scroll_top().item_ix);
        let mut errors = self
            .visible
            .iter()
            .enumerate()
            .filter(|(_, e)| e.record.priority >= 4);
        let target = if forward {
            errors
                .clone()
                .find(|(i, _)| *i > current)
                .or_else(|| errors.next())
        } else {
            errors
                .clone()
                .rfind(|(i, _)| *i < current)
                .or_else(|| errors.next_back())
        };
        if let Some((index, entry)) = target {
            self.selected = Some(entry.clone());
            self.list.pause_following_tail();
            self.list.scroll_to_reveal_item(index);
            cx.notify();
        }
    }

    fn render_row(&mut self, index: usize, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.visible.get(index).cloned() else {
            return Empty.into_any();
        };
        let r = &entry.record;
        let light = cx.theme().appearance().is_light();
        let palette = if light {
            [0x656b75, 0x3386a8, 0x398448, 0x946400, 0xbb3c3c, 0xa72664]
        } else {
            [0xa8acb5, 0x66b8df, 0x7dc78b, 0xe4b65a, 0xf18181, 0xe69cbc]
        };
        let color: gpui::Hsla = gpui::rgb(palette[r.priority as usize]).into();
        let tag_colors = if light {
            [0x425680, 0x575e24, 0x735175, 0x216d68]
        } else {
            [0x9bb4ed, 0xc4ca83, 0xd4a8df, 0x83c9c0]
        };
        let hash = r.tag.bytes().fold(0usize, |a, b| {
            a.wrapping_mul(31).wrapping_add(usize::from(b))
        });
        let message: SharedString = r.message.clone().into();
        let links = source::links(&message);
        let ranges: Vec<_> = links.iter().map(|(range, _)| range.clone()).collect();
        let style = HighlightStyle {
            color: Some(cx.theme().colors().text_accent),
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: None,
                wavy: false,
            }),
            ..Default::default()
        };
        let text = StyledText::new(message.clone())
            .with_highlights(ranges.iter().cloned().map(|range| (range, style)));
        let body = if ranges.is_empty() {
            text.into_any_element()
        } else {
            let workspace = self.controls.read(cx).workspace.clone();
            InteractiveText::new(("log-link", index), text)
                .on_click(ranges, move |i, window, cx| {
                    if let Some((_, link)) = links.get(i) {
                        match link {
                            source::Link::Url(url) => cx.open_url(url),
                            source::Link::Frame { file, package, row } => {
                                open_frame(&workspace, file, package, *row, window, cx);
                            }
                        }
                    }
                })
                .into_any_element()
        };
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|selected| Arc::ptr_eq(selected, &entry));
        h_flex()
            .id(("log", index))
            .items_start()
            .w_full()
            .min_h(px(21.))
            .gap(px(7.))
            .px_2()
            .text_size(px(12.))
            .line_height(px(21.))
            .font_family("JetBrains Mono")
            .when(selected, |row| row.bg(cx.theme().colors().element_selected))
            .child(div().flex_none().child(r.time.clone()))
            .when(self.details, |row| {
                row.child(div().flex_none().child(format!("{}-{}", r.pid, r.tid)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(142.))
                            .truncate()
                            .child(entry.package.to_string()),
                    )
            })
            .child(
                div()
                    .flex_none()
                    .w(px(78.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis_middle()
                    .text_color(gpui::rgb(tag_colors[hash % tag_colors.len()]))
                    .child(r.tag.clone()),
            )
            .child(
                h_flex()
                    .flex_none()
                    .w(px(22.))
                    .justify_center()
                    .bg(color.opacity(0.19))
                    .child(LEVELS[r.priority as usize]),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .when(!self.wrap, |d| d.whitespace_nowrap())
                    .text_color(color)
                    .child(body),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.selected = Some(entry.clone());
                    this.list.pause_following_tail();
                    this.focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    fn split_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        PopoverMenu::new("split-logcat")
            .trigger(button("Split panels", IconName::Split))
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (label, vertical) in [("Split right", false), ("Split down", true)] {
                        let view = view.clone();
                        menu = menu.entry(label, None, move |_, cx| {
                            view.update(cx, |_, cx| cx.emit(ViewEvent::Split(vertical)))
                                .log_err();
                        });
                    }
                    let view = view.clone();
                    menu.entry("Close split", None, move |_, cx| {
                        view.update(cx, |_, cx| cx.emit(ViewEvent::CloseSplit))
                            .log_err();
                    })
                }))
            })
    }
}

impl Render for LogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let paused = self.frozen.is_some();
        let controls = self.controls.read(cx);
        let status = self
            .connection_error
            .clone()
            .or_else(|| self.metadata_error.clone())
            .or_else(|| self.query.as_ref().err().cloned())
            .or_else(|| {
                self.serial.is_none().then(|| {
                    controls
                        .device_error
                        .clone()
                        .unwrap_or_else(|| "Select an online Android device.".into())
                })
            })
            .or_else(|| {
                self.visible.is_empty().then(|| {
                    if self.records.is_empty() {
                        "Waiting for log entries…"
                    } else {
                        "No logs match the filter."
                    }
                    .into()
                })
            });
        let favorite = self.favorites.contains(&self.filter);
        let filter = h_flex()
            .flex_1()
            .min_w_0()
            .h(px(30.))
            .px_1()
            .gap_1()
            .border_1()
            .border_color(colors.border)
            .child(self.saved_menu())
            .child(div().min_w_0().flex_1().child(self.editor.clone()))
            .child(
                button("Clear filter", IconName::Close)
                    .disabled(self.filter.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.editor
                            .update(cx, |editor, cx| editor.set_text("", window, cx));
                    })),
            )
            .child(
                button("Match case", IconName::CaseSensitive)
                    .toggle_state(self.sensitive)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sensitive = !this.sensitive;
                        this.update_query(cx);
                    })),
            )
            .child(
                button(
                    "Favorite filter",
                    if favorite {
                        IconName::StarFilled
                    } else {
                        IconName::Star
                    },
                )
                .disabled(self.filter.is_empty() || self.query.is_err())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_favorite(cx))),
            );

        let selector = h_flex()
            .max_w(gpui::relative(0.48))
            .min_w_0()
            .overflow_hidden()
            .border_1()
            .rounded_sm()
            .h(px(30.))
            .bg(colors.elevated_surface_background)
            .border_color(colors.border)
            .child(self.device_menu(cx));
        let header = h_flex()
            .w_full()
            .flex_none()
            .h(px(48.))
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(selector)
            .child(filter)
            .child(
                button("Logcat query help", IconName::CircleHelp).on_click(|_, _, cx| {
                    cx.open_url(
                        "https://developer.android.com/studio/debug/logcat#key-value-search",
                    );
                }),
            );

        let pause = button(
            if paused {
                "Resume Logcat"
            } else {
                "Pause Logcat"
            },
            if paused {
                IconName::PlayOutlined
            } else {
                IconName::DebugPause
            },
        )
        .toggle_state(paused)
        .on_click(cx.listener(|this, _, _, cx| {
            if this.frozen.take().is_some() {
                this.refilter();
            } else {
                this.frozen = Some(this.records.clone());
            }
            cx.notify();
        }));
        let error_buttons = [
            ("Previous error", IconName::ArrowUp, false),
            ("Next error", IconName::ArrowDown, true),
        ]
        .map(|(label, icon, forward)| {
            button(label, icon)
                .on_click(cx.listener(move |this, _, _, cx| this.navigate_error(forward, cx)))
        });
        let toolbar = v_flex()
            .id("logcat-tools")
            .overflow_y_scroll()
            .w(px(33.))
            .flex_none()
            .items_center()
            .pt_1()
            .gap(px(1.))
            .border_r_1()
            .border_color(colors.border_variant)
            .child(
                button("Clear Logcat", IconName::Trash).on_click(cx.listener(|this, _, _, cx| {
                    this.clear();
                    cx.notify();
                })),
            )
            .child(pause)
            .child(
                button("Restart Logcat", IconName::RotateCw).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.restart(cx);
                        this.controls
                            .update(cx, |controls, cx| controls.refresh_devices(cx));
                    },
                )),
            )
            .child(
                button("Scroll to the end", IconName::ExpandDown)
                    .toggle_state(self.list.is_following_tail())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.list.set_follow_mode(FollowMode::Tail);
                        cx.notify();
                    })),
            )
            .children(error_buttons)
            .child(
                button("Soft wrap", IconName::TextWrap)
                    .toggle_state(self.wrap)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.wrap = !this.wrap;
                        this.refilter();
                        cx.notify();
                    })),
            )
            .child(
                button("Show PID, TID and package", IconName::Settings)
                    .toggle_state(self.details)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.details = !this.details;
                        this.list.remeasure();
                        cx.notify();
                    })),
            )
            .child(self.split_menu(cx))
            .child(
                button("Take device screenshot", IconName::Image)
                    .disabled(self.capture_pending || self.serial.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.capture(false, window, cx))),
            )
            .child(
                button(
                    if self.recording.is_some() {
                        "Stop screen recording"
                    } else {
                        "Record device screen"
                    },
                    if self.recording.is_some() {
                        IconName::Stop
                    } else {
                        IconName::Screen
                    },
                )
                .toggle_state(self.recording.is_some())
                .disabled(
                    self.recording.is_none() && (self.serial.is_none() || self.capture_pending),
                )
                .on_click(cx.listener(|this, _, window, cx| this.capture(true, window, cx))),
            )
            .child(
                button("Copy selected entry", IconName::Copy)
                    .disabled(self.selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
            );

        let rows = list(self.list.clone(), cx.processor(Self::render_row)).size_full();
        let content_width =
            (self.content_width as f32) * 7.5 + if self.details { 590. } else { 325. };
        let output = div()
            .id("logcat-horizontal")
            .size_full()
            .when(!self.wrap, |viewport| {
                viewport
                    .overflow_x_scroll()
                    .track_scroll(&self.horizontal_scroll)
            })
            .child(
                div()
                    .h_full()
                    .min_w_full()
                    .when(!self.wrap, |div| div.flex_none().w(px(content_width)))
                    .child(rows),
            );
        let log = v_flex()
            .min_w_0()
            .flex_1()
            .min_h_0()
            .when_some(status, |container, message| {
                container.child(
                    div().px_2().py_1().child(
                        Label::new(message)
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
                )
            })
            .child(
                div()
                    .relative()
                    .min_h_0()
                    .flex_1()
                    .child(output)
                    .vertical_scrollbar_for(&self.list, window, cx)
                    .when(!self.wrap, |frame| {
                        frame.custom_scrollbars(
                            Scrollbars::always_visible(ScrollAxes::Horizontal)
                                .with_track_along(
                                    ScrollAxes::Horizontal,
                                    cx.theme().colors().element_background,
                                )
                                .tracked_scroll_handle(&self.horizontal_scroll),
                            window,
                            cx,
                        )
                    }),
            );
        v_flex()
            .size_full()
            .min_w_0()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &editor::actions::Copy, _, cx| this.copy(cx)))
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(toolbar)
                    .child(log),
            )
    }
}
