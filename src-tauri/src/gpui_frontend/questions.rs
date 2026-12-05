use std::collections::{HashMap, HashSet};

use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, Entity};
use serde_json::Value;

use super::{control, input::Input, Workspace};

#[derive(Clone)]
pub(super) struct Question {
    pub(super) id: String,
    pub(super) prompt: String,
    pub(super) multiple: bool,
    pub(super) custom: bool,
    pub(super) options: Vec<OptionItem>,
}

#[derive(Clone)]
pub(super) struct OptionItem {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) description: Option<String>,
}

pub(super) struct Answer {
    pub(super) id: String,
    pub(super) selected: Vec<String>,
    pub(super) labels: Vec<String>,
}

impl Question {
    pub(super) fn parse(value: &Value) -> Vec<Self> {
        let raw = value.as_array().or_else(|| {
            [
                "/questions",
                "/input/questions",
                "/params/questions",
                "/question/questions",
            ]
            .into_iter()
            .find_map(|path| value.pointer(path).and_then(Value::as_array))
        });
        let mut ids = HashSet::new();
        raw.into_iter()
            .flatten()
            .filter_map(|raw| {
                if raw["isSecret"] == true || raw["secret"] == true {
                    return None;
                }
                let prompt = field(raw, &["question", "prompt", "text", "header"])?.to_owned();
                let id = unique(field(raw, &["id"]).unwrap_or(&prompt), &mut ids);
                let mut option_ids = HashSet::new();
                let options: Vec<_> = raw["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| {
                        let label = option
                            .as_str()
                            .or_else(|| field(option, &["label", "value", "text", "id"]))?;
                        let id = unique(
                            field(option, &["id", "optionId", "value"]).unwrap_or(label),
                            &mut option_ids,
                        );
                        Some(OptionItem {
                            id,
                            label: label.to_owned(),
                            description: field(option, &["description", "detail"])
                                .map(str::to_owned),
                        })
                    })
                    .collect();
                let multiple = ["multiSelect", "allowMultiple", "multiple"]
                    .into_iter()
                    .any(|key| raw[key] == true);
                let custom = raw["allowCustom"]
                    .as_bool()
                    .or_else(|| raw["custom"].as_bool())
                    .unwrap_or_else(|| {
                        options.is_empty()
                            || raw["isOther"] == true
                            || raw["question"].is_string()
                            || options
                                .iter()
                                .any(|option| option.label.eq_ignore_ascii_case("other"))
                    });
                Some(Self {
                    id,
                    prompt,
                    multiple,
                    custom,
                    options,
                })
            })
            .collect()
    }
}

fn unique(base: &str, used: &mut HashSet<String>) -> String {
    let mut id = base.to_owned();
    let mut suffix = 2;
    while !used.insert(id.clone()) {
        id = format!("{base}:{suffix}");
        suffix += 1;
    }
    id
}

fn field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        value[*key]
            .as_str()
            .map(str::trim)
            .filter(|field| !field.is_empty())
    })
}

pub(super) struct QuestionForm {
    pub(super) id: Value,
    questions: Vec<Question>,
    selected: HashMap<String, Vec<String>>,
    custom: HashMap<String, Entity<Input>>,
}

impl QuestionForm {
    pub(super) fn new(id: Value, questions: Vec<Question>, cx: &mut Context<Workspace>) -> Self {
        let custom = questions
            .iter()
            .filter(|question| question.custom)
            .map(|question| {
                (
                    question.id.clone(),
                    cx.new(|cx| Input::new(String::new(), cx)),
                )
            })
            .collect();
        Self {
            id,
            questions,
            selected: HashMap::new(),
            custom,
        }
    }

    fn choose(&mut self, question: &str, option: &str, multiple: bool) {
        let values = self.selected.entry(question.to_owned()).or_default();
        if let Some(index) = values.iter().position(|value| value == option) {
            values.remove(index);
        } else {
            if !multiple {
                values.clear();
            }
            values.push(option.to_owned());
        }
    }

    fn answers(&self, cx: &mut Context<Workspace>) -> Vec<Answer> {
        self.questions
            .iter()
            .filter_map(|question| {
                let custom = self
                    .custom
                    .get(&question.id)
                    .map(|input| input.read(cx).text().trim())
                    .filter(|text| !text.is_empty());
                let choices = self
                    .selected
                    .get(&question.id)
                    .map_or(&[][..], Vec::as_slice);
                let mut selected = Vec::new();
                let mut labels = Vec::new();
                for option in question
                    .options
                    .iter()
                    .filter(|option| choices.contains(&option.id))
                {
                    if question.custom && option.label.eq_ignore_ascii_case("other") {
                        continue;
                    }
                    selected.push(option.id.clone());
                    labels.push(option.label.clone());
                }
                if let Some(custom) = custom {
                    if !question.multiple {
                        selected.clear();
                        labels.clear();
                    }
                    labels.push(custom.to_owned());
                }
                (!labels.is_empty()).then(|| Answer {
                    id: question.id.clone(),
                    selected,
                    labels,
                })
            })
            .collect()
    }

    pub(super) fn render(&self, session: &str, cx: &mut Context<Workspace>) -> Div {
        let answer_session = session.to_owned();
        let skip_session = session.to_owned();
        let answer_id = self.id.clone();
        let skip_id = self.id.clone();
        div().child(
            div()
                .id("provider-questions")
                .flex()
                .flex_col()
                .gap_2()
                .max_h(px(330.))
                .overflow_y_scroll()
                .rounded_md()
                .bg(rgb(0x232323))
                .p_3()
                .children(self.questions.iter().map(|question| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(question.prompt.clone())
                        .children(
                            question
                                .options
                                .iter()
                                .filter(|option| {
                                    !question.custom || !option.label.eq_ignore_ascii_case("other")
                                })
                                .map(|option| {
                                    let session = session.to_owned();
                                    let request = self.id.clone();
                                    let question_id = question.id.clone();
                                    let option_id = option.id.clone();
                                    let multiple = question.multiple;
                                    let selected = self
                                        .selected
                                        .get(&question.id)
                                        .is_some_and(|ids| ids.contains(&option.id));
                                    control(format!("question-{}-{}", question.id, option.id))
                                        .when(selected, |row| row.bg(rgb(0x394b64)))
                                        .child(option.label.clone())
                                        .when_some(
                                            option.description.clone(),
                                            |row, description| {
                                                row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(0xa7a7a7))
                                                        .child(description),
                                                )
                                            },
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(form) =
                                                this.turns.get_mut(&session).and_then(|turn| {
                                                    turn.questions
                                                        .iter_mut()
                                                        .find(|form| form.id == request)
                                                })
                                            {
                                                form.choose(&question_id, &option_id, multiple);
                                                cx.notify();
                                            }
                                        }))
                                }),
                        )
                        .when_some(self.custom.get(&question.id).cloned(), |group, input| {
                            group
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0xa7a7a7))
                                        .child("Your answer"),
                                )
                                .child(
                                    div()
                                        .border_1()
                                        .border_color(rgb(0x434343))
                                        .rounded_md()
                                        .p_1()
                                        .child(input),
                                )
                        })
                }))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(control("question-submit").child("Send answers").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.reply_question(&answer_session, &answer_id, false, cx)
                            }),
                        ))
                        .child(control("question-skip").child("Skip").on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.reply_question(&skip_session, &skip_id, true, cx)
                            },
                        ))),
                ),
        )
    }
}

impl Workspace {
    fn reply_question(&mut self, session: &str, id: &Value, skip: bool, cx: &mut Context<Self>) {
        let Some(turn) = self.turns.get_mut(session) else {
            return;
        };
        let Some(index) = turn.questions.iter().position(|form| &form.id == id) else {
            return;
        };
        let answers = if skip {
            Vec::new()
        } else {
            turn.questions[index].answers(cx)
        };
        if !skip && answers.is_empty() {
            return;
        }
        turn.questions.remove(index);
        turn.process.answer(id.clone(), answers);
        cx.notify();
    }
}
