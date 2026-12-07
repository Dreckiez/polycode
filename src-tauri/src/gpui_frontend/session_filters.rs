use std::collections::BTreeSet;

use gpui::{div, prelude::*, Context, Div, Stateful};
use serde::{Deserialize, Serialize};

use super::{control, navigation::provider_name, theme::rgb, Workspace};
use crate::session_store::{now_millis, SessionSummary};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Time {
    Today,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
    #[default]
    #[serde(other)]
    All,
}

const TIMES: [(Time, &str); 4] = [
    (Time::All, "All time"),
    (Time::Today, "Today"),
    (Time::Week, "Last 7 days"),
    (Time::Month, "Last 30 days"),
];

#[derive(Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Status {
    working: bool,
    needs_approval: bool,
    done: bool,
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Filters {
    pub(super) show_archived: bool,
    hidden_harnesses: BTreeSet<String>,
    time: Time,
    status: Status,
}

impl Filters {
    pub(super) fn legacy(show_archived: bool) -> Self {
        Self {
            show_archived,
            ..Self::default()
        }
    }

    pub(super) fn active(&self) -> bool {
        *self != Self::default()
    }

    pub(super) fn from_timestamp(&self) -> i64 {
        const DAY: i64 = 86_400_000;
        match self.time {
            Time::All => 0,
            Time::Today => local_midnight().unwrap_or_else(|| now_millis().div_euclid(DAY) * DAY),
            Time::Week => now_millis() - 7 * DAY,
            Time::Month => now_millis() - 30 * DAY,
        }
    }

    pub(super) fn includes(&self, workspace: &Workspace, row: &SessionSummary, since: i64) -> bool {
        if row.archived != self.show_archived
            || row.updated_at < since
            || self.hidden_harnesses.contains(&row.harness)
        {
            return false;
        }
        let status = &self.status;
        !status.working && !status.needs_approval && !status.done
            || status.working && workspace.turns.contains_key(&row.id)
            || status.needs_approval
                && workspace
                    .turns
                    .get(&row.id)
                    .is_some_and(super::conversation::ActiveTurn::needs_input)
            || status.done && workspace.finished_turns.contains_key(&row.id)
    }
}

impl Workspace {
    pub(super) fn session_filters_view(&self, cx: &Context<Self>) -> Div {
        let filters = &self.settings.general().session_filters;
        let harnesses: BTreeSet<_> = self
            .sessions
            .iter()
            .map(|row| row.harness.as_str())
            .collect();
        let options: [(&str, fn(&mut Status) -> &mut bool, bool); 3] = [
            (
                "Working",
                |status| &mut status.working,
                filters.status.working,
            ),
            (
                "Needs approval",
                |status| &mut status.needs_approval,
                filters.status.needs_approval,
            ),
            ("Done", |status| &mut status.done, filters.status.done),
        ];
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(0x252525))
            .rounded_md()
            .text_xs()
            .child(
                option("Archived", filters.show_archived).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.close_session_filters();
                        this.update_session_filters(
                            |filters| filters.show_archived = !filters.show_archived,
                            cx,
                        );
                    },
                )),
            )
            .child(label("Status"))
            .child(div().flex().flex_wrap().gap_1().children(options.map(
                |(name, field, enabled)| {
                    option(name, enabled).on_click(cx.listener(move |this, _, _, cx| {
                        this.update_session_filters(
                            |filters| {
                                let toggle = field(&mut filters.status);
                                *toggle = !*toggle;
                            },
                            cx,
                        );
                    }))
                },
            )))
            .child(label("Time"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(TIMES.map(|(time, name)| {
                        option(name, filters.time == time).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.update_session_filters(|filters| filters.time = time, cx);
                            },
                        ))
                    })),
            )
            .when(!harnesses.is_empty(), |view| {
                view.child(label("Provider"))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(harnesses.into_iter().map(|harness| {
                                let enabled = !filters.hidden_harnesses.contains(harness);
                                let id = harness.to_owned();
                                option(provider_name(harness), enabled).on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.update_session_filters(
                                            |filters| {
                                                if !filters.hidden_harnesses.remove(&id) {
                                                    filters.hidden_harnesses.insert(id.clone());
                                                }
                                            },
                                            cx,
                                        );
                                    },
                                ))
                            })),
                    )
            })
            .when(filters.active(), |view| {
                view.child(
                    control("clear-session-filters")
                        .p_1()
                        .child("Clear filters")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.update_session_filters(
                                |filters| *filters = Filters::default(),
                                cx,
                            );
                        })),
                )
            })
    }
}

fn option(name: &str, enabled: bool) -> Stateful<Div> {
    control(format!("session-filter-{name}"))
        .p_1()
        .child(name.to_owned())
        .when(enabled, |item| item.bg(rgb(0x324159)))
}

fn label(text: &'static str) -> Div {
    div().text_color(rgb(0xa0a0a0)).child(text)
}

fn local_midnight() -> Option<i64> {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::{
            SystemInformation::GetLocalTime,
            Time::{
                GetDynamicTimeZoneInformation, SystemTimeToFileTime,
                TzSpecificLocalTimeToSystemTimeEx, DYNAMIC_TIME_ZONE_INFORMATION,
                TIME_ZONE_ID_INVALID,
            },
        },
    };

    let mut local = SYSTEMTIME::default();
    let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
    // The Windows APIs populate these initialized system time structures in place.
    unsafe { GetLocalTime(&mut local) };
    if unsafe { GetDynamicTimeZoneInformation(&mut zone) } == TIME_ZONE_ID_INVALID {
        return None;
    }
    local.wHour = 0;
    local.wMinute = 0;
    local.wSecond = 0;
    local.wMilliseconds = 0;
    let mut utc = SYSTEMTIME::default();
    let mut file = FILETIME::default();
    if unsafe { TzSpecificLocalTimeToSystemTimeEx(&zone, &local, &mut utc) } == 0
        || unsafe { SystemTimeToFileTime(&utc, &mut file) } == 0
    {
        return None;
    }
    let ticks = (i64::from(file.dwHighDateTime) << 32) | i64::from(file.dwLowDateTime);
    // FILETIME counts 100 ns ticks since 1601. Session timestamps use Unix milliseconds.
    Some(ticks / 10_000 - 11_644_473_600_000)
}
