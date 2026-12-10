use gpui::{Animation, AnimationExt, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable};
use std::time::Duration;
use ui::{ProgressBar, Tooltip, prelude::*};

use crate::{ActivityIndicator, PendingWork};

/// Displays the work counted by the status bar while language servers report progress.
pub(super) struct ProcessesPopover {
    /// Shares the status bar's live source of pending work.
    indicator: Entity<ActivityIndicator>,
    /// Routes Escape to the popover while it is open.
    focus_handle: FocusHandle,
}

impl ProcessesPopover {
    /// Observes the indicator only for the lifetime of the open popover.
    pub(super) fn new(indicator: Entity<ActivityIndicator>, cx: &mut Context<Self>) -> Self {
        cx.observe(&indicator, |_, indicator, cx| {
            if indicator
                .read(cx)
                .pending_language_server_work(cx)
                .next()
                .is_none()
            {
                cx.emit(DismissEvent);
            } else {
                cx.notify();
            }
        })
        .detach();
        Self {
            indicator,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Keeps the cancel action bound to the server and token even when other tasks finish.
    fn process_row(work: PendingWork<'_>, cx: &Context<Self>) -> impl IntoElement + use<> {
        let server_id = work.language_server_id;
        let token = work.progress_token.clone();
        let row_id = SharedString::from(format!("process-{}-{token:?}", server_id.0));
        let title = work.title();
        let percentage = work.progress.percentage;

        h_flex()
            .debug_selector(|| format!("process-row-{token}"))
            .id(row_id)
            .w_full()
            .gap_2()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(title).size(LabelSize::Small))
                    .when_some(work.progress.message.as_ref(), |this, message| {
                        this.child(
                            Label::new(message.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .child(match percentage {
                        Some(value) => {
                            ProgressBar::new("progress", value.min(100) as f32, 100., cx)
                                .into_any_element()
                        }
                        None => div()
                            .relative()
                            .w_full()
                            .h(px(4.))
                            .my_0p5()
                            .rounded_full()
                            .overflow_hidden()
                            .bg(cx.theme().colors().element_background)
                            .child(
                                div()
                                    .absolute()
                                    .h_full()
                                    .w(relative(0.35))
                                    .rounded_full()
                                    .bg(cx.theme().status().info)
                                    .with_animation(
                                        "indeterminate",
                                        Animation::new(Duration::from_millis(1500)).repeat(),
                                        |bar, delta| bar.left(relative(delta * 1.35 - 0.35)),
                                    ),
                            )
                            .into_any_element(),
                    }),
            )
            .child(
                IconButton::new("cancel", IconName::Close)
                    .icon_size(IconSize::Small)
                    .disabled(!work.progress.is_cancellable)
                    .tooltip(Tooltip::text("Cancel process"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.indicator
                            .read(cx)
                            .project
                            .clone()
                            .update(cx, |project, cx| {
                                project.cancel_language_server_work(
                                    server_id,
                                    Some(token.clone()),
                                    cx,
                                );
                            });
                    })),
            )
    }
}

impl EventEmitter<DismissEvent> for ProcessesPopover {}

impl Focusable for ProcessesPopover {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ProcessesPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let indicator = self.indicator.read(cx);
        let mut work = indicator
            .pending_language_server_work(cx)
            .collect::<Vec<_>>();
        // Progress reports reorder the summary, but should not move a cancel button under the pointer.
        work.sort_by(|a, b| {
            (a.language_server_id, a.progress_token).cmp(&(b.language_server_id, b.progress_token))
        });
        v_flex()
            .id("processes-popover")
            .track_focus(&self.focus_handle)
            .key_context("menu")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .elevation_2(cx)
            .w(rems(21.))
            .max_w(vw(0.95, window))
            .p_2()
            .gap_2()
            .child(
                h_flex()
                    .relative()
                    .justify_center()
                    .child(Label::new("Processes").weight(gpui::FontWeight::SEMIBOLD))
                    .child(
                        div().absolute().right_0().child(
                            IconButton::new("hide-processes", IconName::Dash)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Hide processes"))
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .id("process-list")
                    .min_h(rems(4.))
                    .max_h(vh(0.5, window))
                    .overflow_y_scroll()
                    .gap_2()
                    .p_1()
                    .children(work.into_iter().map(|work| Self::process_row(work, cx))),
            )
    }
}
