use gpui::{div, prelude::*, Context, Div};
use tauri::{AppHandle, EventId, Listener, Manager};

use super::{control, theme::rgb, Workspace};
use crate::{
    reminders::{self, DeliveryPreferences, Reminder},
    session_store::now_millis,
};

#[derive(Default)]
pub(super) struct Reminders {
    rows: Vec<Reminder>,
    subscription: Option<(AppHandle, EventId)>,
}

impl Drop for Reminders {
    fn drop(&mut self) {
        if let Some((app, id)) = self.subscription.take() {
            app.unlisten(id);
        }
    }
}

impl Workspace {
    pub(super) fn watch_reminders(&mut self, cx: &mut Context<Self>) {
        let app = self.backend.clone();
        let (invalidate, updates) = async_channel::bounded(1);
        let _ = invalidate.try_send(());
        let listener = app.listen(reminders::CHANGED, move |_| {
            let _ = invalidate.try_send(());
        });
        self.reminders.subscription = Some((app.clone(), listener));
        let executor = cx.background_executor().clone();
        cx.spawn(async move |view, cx| {
            let setup = app.clone();
            let configured = executor
                .spawn(async move {
                    reminders::reminder_configure(
                        setup.state(),
                        DeliveryPreferences {
                            notifications_enabled: false,
                            sound: false,
                        },
                    )
                })
                .await;
            if let Err(error) = configured {
                let _ = view.update(cx, |view, cx| {
                    view.error = Some(error);
                    cx.notify();
                });
                return;
            }
            while updates.recv().await.is_ok() {
                let app = app.clone();
                let rows = executor
                    .spawn(async move { reminders::reminder_list(app.state()) })
                    .await;
                if view
                    .update(cx, |view, cx| {
                        match rows {
                            Ok(rows) => view.reminders.rows = rows,
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn reminder_controls(&self, id: &str, cx: &Context<Self>) -> Div {
        let set = id.to_owned();
        let current = self
            .reminders
            .rows
            .iter()
            .find(|reminder| reminder.session_id == id);
        let label = current.map_or_else(
            || "Remind me".to_owned(),
            |reminder| {
                if reminder.fired_at.is_some() {
                    "Reminder due".to_owned()
                } else {
                    let minutes = (reminder.due_at - now_millis()).max(0).div_euclid(60_000) + 1;
                    if minutes <= 60 {
                        format!("Reminder in {minutes} min")
                    } else {
                        format!("Reminder in {} h", minutes.div_euclid(60))
                    }
                }
            },
        );
        div()
            .flex()
            .items_center()
            .gap_1()
            .text_sm()
            .child(div().text_color(rgb(0xa1a1a1)).child(label))
            .children(
                [("1h", 1_i64), ("3h", 3), ("24h", 24)]
                    .into_iter()
                    .map(|(label, hours)| {
                        let id = set.clone();
                        control(format!("reminder-{label}-{id}"))
                            .p_1()
                            .child(label)
                            .aria_label(format!("Remind me in {hours} hours"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.schedule_reminder(&id, hours, cx);
                            }))
                    }),
            )
            .when_some(current, |row, reminder| {
                let id = set.clone();
                let due = reminder.due_at;
                row.child(
                    control(format!("remove-reminder-{id}"))
                        .p_1()
                        .child("Clear")
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.dismiss_reminder(&id, due, cx)),
                        ),
                )
            })
    }

    fn schedule_reminder(&mut self, id: &str, hours: i64, cx: &mut Context<Self>) {
        let id = id.to_owned();
        self.request(
            move |app| {
                reminders::reminder_set(
                    app.clone(),
                    app.state(),
                    vec![id],
                    now_millis() + hours * 3_600_000,
                )
            },
            |_, (), _| {},
            cx,
        );
    }

    fn dismiss_reminder(&mut self, id: &str, due: i64, cx: &mut Context<Self>) {
        let id = id.to_owned();
        self.request(
            move |app| reminders::reminder_clear(app.clone(), app.state(), vec![id], Some(due)),
            |_, (), _| {},
            cx,
        );
    }

    pub(super) fn reminder_notices(&self, cx: &Context<Self>) -> Option<Div> {
        let pending: Vec<_> = self
            .reminders
            .rows
            .iter()
            .filter(|reminder| reminder.fired_at.is_some())
            .take(3)
            .collect();
        if pending.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_1()
                .bg(rgb(0x403622))
                .children(pending.into_iter().map(|reminder| {
                    let id = reminder.session_id.clone();
                    let dismiss = id.clone();
                    let project = reminder.cwd.clone();
                    let due = reminder.due_at;
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .child(format!("Reminder · {}", reminder.title)),
                        )
                        .child(
                            control(format!("open-reminder-{id}"))
                                .p_1()
                                .child("Open")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.project == project {
                                        this.open_session(id.clone(), cx);
                                    } else {
                                        this.open_project(project.clone(), Some(id.clone()), cx);
                                    }
                                    this.dismiss_reminder(&id, due, cx);
                                })),
                        )
                        .child(
                            control(format!("dismiss-reminder-{dismiss}"))
                                .p_1()
                                .child("Dismiss")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dismiss_reminder(&dismiss, due, cx)
                                })),
                        )
                })),
        )
    }
}
