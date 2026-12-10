use std::{ops::Range, time::Instant};

use gpui::{
    Action, ClipboardItem, Entity, EventEmitter, FocusHandle, Focusable,
    ListHorizontalSizingBehavior, ScrollStrategy, UniformListScrollHandle, uniform_list,
};
use ui::{ScrollAxes, Scrollbars, Tooltip, WithScrollbar, prelude::*};
use workspace::{
    Panel,
    dock::{DockPosition, PanelEvent},
};

use super::{ToggleBuild, run_controls::RunControls};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum BuildKind {
    Build,
    Sync,
}

#[derive(Clone)]
pub(super) enum BuildResult {
    Succeeded,
    Failed(String),
    Cancelled,
}

pub(super) enum BuildEvent {
    Started(BuildKind),
    Output(Vec<String>),
    Finished(BuildResult),
}

#[derive(Clone, Copy, PartialEq)]
enum EntryKind {
    Task,
    Download,
    Error,
}

impl EntryKind {
    fn parse(text: &str) -> Option<Self> {
        if text.ends_with(" FAILED")
            || text.starts_with("e: ")
            || text.contains(": error:")
            || text.starts_with("error:")
            || text == "* What went wrong:"
            || text == "startup failed:"
        {
            Some(Self::Error)
        } else if text.starts_with("> Task ") {
            Some(Self::Task)
        } else if text.starts_with("Downloading ") {
            Some(Self::Download)
        } else {
            None
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Task => IconName::ToolHammer,
            Self::Download => IconName::Download,
            Self::Error => IconName::XCircleFilled,
        }
    }
}

struct Entry {
    kind: EntryKind,
    start: usize,
    widest: usize,
}

struct BuildSession {
    kind: BuildKind,
    started: Instant,
    time: String,
    elapsed: Option<std::time::Duration>,
    result: Option<BuildResult>,
    lines: Vec<SharedString>,
    widest: usize,
    entries: Vec<Entry>,
}

impl BuildSession {
    fn new(kind: BuildKind) -> Self {
        Self {
            kind,
            started: Instant::now(),
            time: chrono::Local::now().format("%Y/%m/%d %H:%M").to_string(),
            elapsed: None,
            result: None,
            lines: Vec::new(),
            widest: 0,
            entries: Vec::new(),
        }
    }

    fn append(&mut self, line: &str) {
        let index = self.lines.len();
        if self
            .lines
            .get(self.widest)
            .is_none_or(|widest| line.len() > widest.len())
        {
            self.widest = index;
        }
        if let Some(kind) = EntryKind::parse(line.trim()) {
            self.entries.push(Entry {
                kind,
                start: index,
                widest: index,
            });
        } else if let Some(entry) = self.entries.last_mut()
            && self
                .lines
                .get(entry.widest)
                .is_some_and(|widest| line.len() > widest.len())
        {
            entry.widest = index;
        }
        self.lines.push(line.to_owned().into());
    }

    fn failure(&mut self, message: &str) -> Option<usize> {
        let has_output = !self.lines.is_empty();
        for line in message.lines() {
            self.append(line);
        }
        if !has_output && self.entries.is_empty() && !self.lines.is_empty() {
            self.entries.push(Entry {
                kind: EntryKind::Error,
                start: 0,
                widest: self.widest,
            });
        }
        self.entries
            .iter()
            .position(|entry| {
                entry.kind == EntryKind::Error
                    && self
                        .lines
                        .get(entry.start)
                        .is_some_and(|line| !line.starts_with("> Task "))
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| entry.kind == EntryKind::Error)
            })
    }

    fn detail(&self, selected: Option<usize>) -> (Range<usize>, usize) {
        let Some((index, entry)) =
            selected.and_then(|index| self.entries.get(index).map(|entry| (index, entry)))
        else {
            return (0..self.lines.len(), self.widest);
        };
        let end = self
            .entries
            .get(index + 1)
            .map_or(self.lines.len(), |next| next.start);
        (entry.start..end, entry.widest - entry.start)
    }
}

pub(super) struct BuildPanel {
    controls: Entity<RunControls>,
    project: SharedString,
    session: Option<BuildSession>,
    selected: Option<usize>,
    expanded: bool,
    scroll: UniformListScrollHandle,
    tree_scroll: UniformListScrollHandle,
    focus: FocusHandle,
    height: Pixels,
}

impl BuildPanel {
    pub(super) fn new(
        window: &Window,
        controls: Entity<RunControls>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&controls, |panel, _, event, cx| {
            match event {
                BuildEvent::Started(kind) => {
                    panel.session = Some(BuildSession::new(*kind));
                    panel.selected = None;
                    panel.expanded = true;
                    panel.scroll = UniformListScrollHandle::new();
                    panel.tree_scroll = UniformListScrollHandle::new();
                    cx.emit(PanelEvent::Activate);
                }
                BuildEvent::Output(batch) => {
                    if let Some(session) = &mut panel.session {
                        let follow = panel.selected.is_none()
                            && panel.scroll.is_scrolled_to_end() != Some(false);
                        for line in batch {
                            session.append(line);
                        }
                        if follow {
                            panel.scroll.scroll_to_bottom();
                        }
                    }
                }
                BuildEvent::Finished(result) => {
                    if let Some(session) = &mut panel.session {
                        session.elapsed = Some(session.started.elapsed());
                        if let BuildResult::Failed(message) = result {
                            let index = session.failure(message);
                            if panel.selected.is_none()
                                && let Some(index) = index
                            {
                                panel.selected = Some(index);
                                panel
                                    .tree_scroll
                                    .scroll_to_item(index, ScrollStrategy::Nearest);
                                panel.scroll = UniformListScrollHandle::new();
                            }
                        }
                        session.result = Some(result.clone());
                    }
                }
            }
            cx.notify();
        })
        .detach();
        cx.observe(&controls, |_, _, cx| cx.notify()).detach();
        let project = controls
            .read(cx)
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Project")
            .to_owned()
            .into();
        Self {
            controls,
            project,
            session: None,
            selected: None,
            expanded: true,
            scroll: Default::default(),
            tree_scroll: Default::default(),
            focus: cx.focus_handle(),
            height: window.viewport_size().height * 0.40,
        }
    }

    fn tree(
        &self,
        session: &BuildSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (status, icon, color) = match session.result {
            None => ("running", IconName::Ellipsis, Color::Accent),
            Some(BuildResult::Succeeded) => ("successful", IconName::Check, Color::Success),
            Some(BuildResult::Failed(_)) => ("failed", IconName::XCircleFilled, Color::Error),
            Some(BuildResult::Cancelled) => ("cancelled", IconName::Stop, Color::Muted),
        };
        let colors = cx.theme().colors().clone();
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .id("build-root")
                    .gap_1()
                    .px_1()
                    .h(px(24.))
                    .flex_none()
                    .cursor_pointer()
                    .when(self.selected.is_none(), |row| {
                        row.bg(colors.element_selected)
                    })
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.selected = None;
                        panel.scroll = UniformListScrollHandle::new();
                        cx.notify();
                    }))
                    .child(
                        IconButton::new(
                            "expand-build",
                            if self.expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            },
                        )
                        .icon_size(IconSize::XSmall)
                        .aria_label("Toggle build events")
                        .on_click(cx.listener(|panel, _, _, cx| {
                            cx.stop_propagation();
                            panel.expanded = !panel.expanded;
                            cx.notify();
                        })),
                    )
                    .child(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(
                        Label::new(format!("{}: {status}", self.project))
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        Label::new(session.time.clone())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    .when_some(session.elapsed, |row, elapsed| {
                        row.child(
                            Label::new(format!("{:.2} s", elapsed.as_secs_f32()))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    }),
            )
            .when(self.expanded, |tree| {
                tree.child(
                    div()
                        .id("build-events-scroll")
                        .flex_1()
                        .min_h_0()
                        .child(
                            uniform_list(
                                "build-events",
                                session.entries.len(),
                                cx.processor(|panel, range: Range<usize>, _, cx| {
                                    let Some(session) = &panel.session else {
                                        return Vec::new();
                                    };
                                    range
                                        .filter_map(|index| {
                                            let entry = session.entries.get(index)?;
                                            let heading = session.lines.get(entry.start)?;
                                            let text = if heading.trim() == "* What went wrong:" {
                                                session
                                                    .lines
                                                    .get(entry.start + 1)
                                                    .filter(|line| !line.trim().is_empty())
                                                    .unwrap_or(heading)
                                            } else {
                                                heading
                                            };
                                            Some(
                                                h_flex()
                                                    .id(("build-event", index))
                                                    .pl_6()
                                                    .pr_1()
                                                    .gap_1()
                                                    .h(px(23.))
                                                    .cursor_pointer()
                                                    .when(panel.selected == Some(index), |row| {
                                                        row.bg(cx.theme().colors().element_selected)
                                                    })
                                                    .on_click(cx.listener(
                                                        move |panel, _, _, cx| {
                                                            panel.selected = Some(index);
                                                            panel.scroll =
                                                                UniformListScrollHandle::new();
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(entry.kind.icon())
                                                            .size(IconSize::Small)
                                                            .color(
                                                                if entry.kind == EntryKind::Error {
                                                                    Color::Error
                                                                } else {
                                                                    Color::Muted
                                                                },
                                                            ),
                                                    )
                                                    .child(
                                                        Label::new(text.clone())
                                                            .size(LabelSize::Small)
                                                            .truncate(),
                                                    ),
                                            )
                                        })
                                        .collect()
                                }),
                            )
                            .size_full()
                            .track_scroll(&self.tree_scroll),
                        )
                        .vertical_scrollbar_for(&self.tree_scroll, window, cx),
                )
            })
    }

    fn details(
        &self,
        session: &BuildSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (lines, widest) = session.detail(self.selected);
        let is_error = self
            .selected
            .and_then(|index| session.entries.get(index))
            .is_some_and(|entry| entry.kind == EntryKind::Error);
        let count = lines.len();
        div()
            .id("build-console-scroll")
            .relative()
            .size_full()
            .child(
                uniform_list(
                    "build-console",
                    count,
                    cx.processor(move |panel, range: Range<usize>, _, cx| {
                        let Some(session) = &panel.session else {
                            return Vec::new();
                        };
                        range
                            .filter_map(|index| session.lines.get(lines.start + index))
                            .map(|line| {
                                div().px_2().h(px(20.)).whitespace_nowrap().child(
                                    Label::new(line.clone())
                                        .buffer_font(cx)
                                        .size(LabelSize::Small)
                                        .color(if is_error {
                                            Color::Error
                                        } else {
                                            Color::Default
                                        }),
                                )
                            })
                            .collect()
                    }),
                )
                .size_full()
                .track_scroll(&self.scroll)
                .with_width_from_item(Some(widest))
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained),
            )
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Both).tracked_scroll_handle(&self.scroll),
                window,
                cx,
            )
    }
}

impl Focusable for BuildPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<PanelEvent> for BuildPanel {}

impl Panel for BuildPanel {
    fn persistent_name() -> &'static str {
        "Build"
    }
    fn panel_key() -> &'static str {
        "android_build"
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
        Some("Build")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleBuild)
    }
    fn activation_priority(&self) -> u32 {
        104
    }
}

fn button(label: &'static str, icon: IconName) -> IconButton {
    IconButton::new(label, icon)
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

impl Render for BuildPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let busy = self.controls.read(cx).busy();
        let running = self
            .session
            .as_ref()
            .is_some_and(|session| session.result.is_none());
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .bg(colors.panel_background)
            .child(
                h_flex()
                    .h(px(32.))
                    .px_2()
                    .gap_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        Label::new("Build")
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .size(LabelSize::Small),
                    )
                    .when_some(self.session.as_ref(), |header, session| {
                        header.child(
                            h_flex()
                                .h_full()
                                .px_1()
                                .border_b_2()
                                .border_color(cx.theme().status().info)
                                .child(
                                    Label::new(if session.kind == BuildKind::Sync {
                                        "Sync"
                                    } else {
                                        "Build Output"
                                    })
                                    .size(LabelSize::Small),
                                ),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        button("Hide Build", IconName::Dash)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(
                        v_flex()
                            .items_center()
                            .w(px(32.))
                            .py_1()
                            .gap_1()
                            .child(
                                button("Build selected variant", IconName::ToolHammer)
                                    .disabled(busy)
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.controls.update(cx, RunControls::build)
                                    })),
                            )
                            .child(
                                button(
                                    "Sync project with Gradle files",
                                    IconName::StudioGradleSync,
                                )
                                .disabled(busy)
                                .on_click(cx.listener(
                                    |panel, _, _, cx| panel.controls.update(cx, RunControls::sync),
                                )),
                            )
                            .child(
                                button("Stop Gradle", IconName::Stop)
                                    .disabled(!running)
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.controls.update(cx, RunControls::stop)
                                    })),
                            ),
                    )
                    .when_some(self.session.as_ref(), |body, session| {
                        body.child(
                            div()
                                .w(gpui::relative(0.32))
                                .min_w_0()
                                .overflow_hidden()
                                .child(self.tree(session, window, cx)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .border_l_1()
                                .border_color(colors.border_variant)
                                .bg(colors.editor_background)
                                .child(self.details(session, window, cx)),
                        )
                        .child(
                            v_flex()
                                .py_1()
                                .w(px(30.))
                                .items_center()
                                .gap_1()
                                .child(button("Scroll to end", IconName::ArrowDown).on_click(
                                    cx.listener(|panel, _, _, cx| {
                                        panel.scroll.scroll_to_bottom();
                                        cx.notify();
                                    }),
                                ))
                                .child(button("Copy output", IconName::Copy).on_click(cx.listener(
                                    |panel, _, _, cx| {
                                        if let Some(session) = &panel.session {
                                            let text = session.lines
                                                [session.detail(panel.selected).0]
                                                .join("\n");
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                        }
                                    },
                                )))
                                .child(
                                    button("Clear build output", IconName::Trash)
                                        .disabled(running)
                                        .on_click(cx.listener(|panel, _, _, cx| {
                                            panel.session = None;
                                            panel.selected = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when(self.session.is_none(), |body| {
                        body.child(
                            h_flex()
                                .flex_1()
                                .justify_center()
                                .bg(colors.editor_background)
                                .child(
                                    Label::new(
                                        "Build a variant or sync the project to see Gradle output.",
                                    )
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                ),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_output_selects_the_cause_and_keeps_full_transcript() {
        let mut session = BuildSession::new(BuildKind::Build);
        for line in [
            "Downloading gradle.zip",
            "> Task :app:compileDebugKotlin FAILED",
            "e: Main.kt:10 Unresolved reference",
            "  details",
            "* What went wrong:",
            "Compilation failed",
        ] {
            session.append(line);
        }
        let error = session.failure("Gradle assemble failed (exit status: 1)");
        assert_eq!(session.detail(error).0, 2..4);
        assert_eq!(session.detail(None).0, 0..7);
    }

    #[test]
    fn build_output_includes_wrapper_start_errors() {
        let mut session = BuildSession::new(BuildKind::Sync);
        let error = session.failure("Could not start Gradle sync: Permission denied");
        assert_eq!(session.detail(error).0, 0..1);
    }
}
