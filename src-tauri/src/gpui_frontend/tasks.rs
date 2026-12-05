use gpui::{div, prelude::*, Div};
use serde_json::{json, Value};

use super::{provider::Event, theme::rgb};

pub(super) fn snapshot(key: &str, rows: &Value, explanation: Option<&str>) -> Option<Event> {
    let items: Vec<Value> = rows
        .as_array()?
        .iter()
        .take(200)
        .filter_map(|row| {
            let text = ["text", "step", "content", "activeForm", "title"]
                .into_iter()
                .filter_map(|field| row[field].as_str().map(str::trim))
                .find(|text| !text.is_empty())?;
            let mut item =
                json!({"text":text, "status":status(row["status"].as_str().unwrap_or_default())});
            if let Some(id) = row["id"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| row["id"].as_i64().map(|id| id.to_string()))
            {
                item["id"] = json!(id);
            }
            Some(item)
        })
        .collect();
    if items.is_empty() && rows.as_array().is_some_and(|rows| !rows.is_empty()) {
        return None;
    }
    let mut tasks = json!({"key":key, "items":items});
    if let Some(explanation) = explanation.filter(|text| !text.is_empty()) {
        tasks["explanation"] = json!(explanation);
    }
    Some(Event::Tasks(tasks))
}

pub(super) fn from_tool(name: &str, input: &Value) -> Option<Event> {
    let name: String = name
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '_' && *ch != '-')
        .flat_map(char::to_lowercase)
        .collect();
    if ["todowrite", "writetodos", "updatetodos"]
        .iter()
        .any(|tool| name.ends_with(*tool))
    {
        snapshot("todos", &input["todos"], None)
    } else {
        None
    }
}

fn status(raw: &str) -> &'static str {
    let normalized: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '_' && *ch != '-')
        .flat_map(char::to_lowercase)
        .collect();
    match normalized.as_str() {
        "completed" | "complete" | "done" => "completed",
        "inprogress" | "active" | "running" => "in_progress",
        "cancelled" | "canceled" | "skipped" | "failed" => "cancelled",
        _ => "pending",
    }
}

fn mark(status: &Value) -> (&'static str, &'static str, u32) {
    match status.as_str() {
        Some("completed") => ("✓", "Completed", 0x86efac),
        Some("in_progress") => ("◔", "In progress", 0x7dd3fc),
        Some("cancelled") => ("−", "Stopped", 0xa1a1a1),
        _ => ("○", "Pending", 0xa1a1a1),
    }
}

pub(super) fn text(tasks: &Value) -> String {
    tasks["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            Some(format!(
                "{} {}",
                mark(&item["status"]).0,
                item["text"].as_str()?
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn render(tasks: &Value) -> Option<Div> {
    let items = tasks["items"]
        .as_array()
        .filter(|items| !items.is_empty())?;
    let done = items
        .iter()
        .filter(|item| item["status"] == "completed")
        .count();
    Some(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(0x202020))
            .rounded_md()
            .child(
                div()
                    .text_sm()
                    .child(format!("Tasks · {done}/{} complete", items.len())),
            )
            .children(tasks["explanation"].as_str().map(|value| {
                div()
                    .text_xs()
                    .text_color(rgb(0xb6b6b6))
                    .child(value.to_owned())
            }))
            .children(items.iter().filter_map(|item| {
                let value = item["text"].as_str()?.to_owned();
                let (mark, description, color) = mark(&item["status"]);
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .child(div().text_color(rgb(color)).child(mark))
                        .child(div().flex_1().min_w_0().child(value))
                        .child(div().text_xs().text_color(rgb(0xa1a1a1)).child(description)),
                )
            })),
    )
}
