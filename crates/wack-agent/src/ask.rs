//! `ask_user_question`: a structured question the model can put to the user mid-task.
//!
//! Ported from version 2 (itself adapted from `@narumitw/pi-plan-mode` v0.58.3, MIT).
//!
//! - A run owns one append-only card at a time. Its revision guards submission while new
//!   tabs arrive. A lone blocking call gets the result directly. Every other submission
//!   becomes one note after the tool results, with a range for each call for replay.
//! - Every outcome is an ordinary result, never an error: an invalid call, nobody to ask, and a
//!   dismissed card each tell the model what to do instead.
//! - In Plan mode the card also offers "Finalize plan now". Once the user presses it, every
//!   later call in the same run gets the wrap-up instruction back without a card, so an eager
//!   model cannot keep interviewing. A run's tools are built fresh, so the next message lifts it.
//! - The transcript marks the user's picks from the result text (`parse_answers`), so
//!   `format_answers` and `parse_answers` must stay each other's inverse. A multi-line
//!   custom answer is written as an indented block under `Other:` so no line can be mistaken
//!   for an option or the next question; legacy unindented answers still parse.

use std::{collections::HashSet, sync::{Arc, Mutex}};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{session::Note, tool::{Loading, Tool, ToolContext, ToolOutput, ToolSpec}};

pub const ASK_USER_QUESTION: &str = "ask_user_question";
/// The longest free-form answer the card accepts.
pub const MAX_ANSWER_LENGTH: usize = 4_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    /// A short label for the question's tab.
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

/// One question's answer. A free-form answer replaces the preset choices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionAnswer {
    pub question_id: String,
    /// The labels of the chosen options.
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

/// What came back from the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Answered(Vec<QuestionAnswer>),
    /// Dismissed without answering, or the run was stopped.
    Cancelled,
    /// Plan mode's "Finalize plan now".
    WrapUp,
}

const CANCEL_ADVICE: &str = "Ask concisely in plain text or proceed only with a clearly stated low-risk assumption.";
const WRAP_UP_INSTRUCTION: &str = "The user clicked Finalize plan now to stop answering questions and review the plan. Do not call ask_user_question again this turn. Update PLAN.md (with plan_edit/plan_write) to resolve every open decision using your recommended answers listed as explicit assumptions, then call plan_mode_complete alone.";

fn schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["questions"],
        "properties": {
            "wait_for_answer": {
                "type": "boolean",
                "description": "Prefer false to continue independent work. True (default) waits for the entire open card."
            },
            "questions": {
                "type": "array",
                "minItems": 1,
                "maxItems": 3,
                "description": "Questions to ask the user. Prefer 1 and do not exceed 3.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "header", "question", "options"],
                    "properties": {
                        "id": { "type": "string", "description": "Stable snake_case identifier for mapping answers." },
                        "header": { "type": "string", "description": "Short tab label shown in the UI (12 or fewer characters)." },
                        "question": { "type": "string", "description": "Single-sentence question shown to the user." },
                        "multiSelect": { "type": "boolean", "description": "Allow selecting several options instead of exactly one. Default false." },
                        "options": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 4,
                            "description": "Provide 2-4 mutually exclusive choices. Put the recommended option first when there is a clear default. The user can always pick a free-form Other answer instead.",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["label", "description"],
                                "properties": {
                                    "label": { "type": "string", "description": "User-facing label (1-5 words)." },
                                    "description": { "type": "string", "description": "One short sentence explaining impact/tradeoff if selected." }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

fn text_field(value: &Value) -> String {
    value.as_str().map(str::trim).unwrap_or_default().to_string()
}

/// Checks a call's input and reads its questions. The error is a phrase the model is shown.
pub fn normalize(input: &Value) -> Result<Vec<Question>, String> {
    let Some(raw) = input.get("questions").and_then(Value::as_array) else {
        return Err("questions must be an array".to_string());
    };
    if raw.is_empty() || raw.len() > 3 {
        return Err("questions must contain 1-3 items".to_string());
    }
    let mut questions = Vec::with_capacity(raw.len());
    for (index, entry) in raw.iter().enumerate() {
        let number = index + 1;
        if !entry.is_object() {
            return Err(format!("question {number} must be an object"));
        }
        let (id, header, question) = (text_field(&entry["id"]), text_field(&entry["header"]), text_field(&entry["question"]));
        if id.is_empty() || header.is_empty() || question.is_empty() {
            return Err(format!("question {number} requires non-empty id, header, and question"));
        }
        let Some(raw_options) = entry["options"].as_array() else {
            return Err(format!("question {number} options must be an array"));
        };
        if raw_options.len() < 2 || raw_options.len() > 4 {
            return Err(format!("question {number} options must contain 2-4 items"));
        }
        let mut options = Vec::with_capacity(raw_options.len());
        for (option_index, option) in raw_options.iter().enumerate() {
            let option_number = option_index + 1;
            if !option.is_object() {
                return Err(format!("question {number} option {option_number} must be an object"));
            }
            let (label, description) = (text_field(&option["label"]), text_field(&option["description"]));
            if label.is_empty() || description.is_empty() {
                return Err(format!("question {number} option {option_number} requires a label and a description"));
            }
            options.push(QuestionOption { label, description });
        }
        questions.push(Question { id, header, question, options, multi_select: entry["multiSelect"] == true });
    }
    Ok(questions)
}

/// The result the model reads once the user has answered.
pub fn format_answers(questions: &[Question], answers: &[QuestionAnswer]) -> String {
    let mut lines = vec!["The user answered your questions:".to_string()];
    for question in questions {
        let Some(answer) = answers.iter().find(|answer| answer.question_id == question.id) else {
            continue;
        };
        lines.push(String::new());
        lines.push(format!("**{}** — {}", question.header, question.question));
        lines.extend(answer.selected.iter().map(|selected| format!("- {selected}")));
        if let Some(custom) = &answer.custom {
            if custom.contains('\n') {
                lines.push("- Other:".to_string());
                lines.extend(custom.split('\n').map(|line| format!("  {line}")));
            } else {
                lines.push(format!("- Other: {custom}"));
            }
        }
    }
    lines.join("\n")
}

/// Reads a result written by [`format_answers`] back into answers, for the transcript's record of
/// what was asked. `None` when the result is not an answer (cancelled, wrapped up).
pub fn parse_answers(questions: &[Question], result: &str) -> Option<Vec<QuestionAnswer>> {
    let mut lines = result.lines();
    if lines.next()? != "The user answered your questions:" {
        return None;
    }
    let mut answers: Vec<QuestionAnswer> = Vec::new();
    let mut current: Option<&Question> = None;
    let mut indented_custom = false;
    let mut lines = lines.peekable();
    while let Some(line) = lines.next() {
        if let Some(question) = questions.iter().find(|question| line == format!("**{}** — {}", question.header, question.question)) {
            answers.push(QuestionAnswer { question_id: question.id.clone(), ..QuestionAnswer::default() });
            current = Some(question);
            indented_custom = false;
            continue;
        }
        let (Some(question), Some(answer)) = (current, answers.last_mut()) else {
            continue;
        };
        if indented_custom {
            let part = line.strip_prefix("  ").unwrap_or(line);
            if let Some(custom) = &mut answer.custom {
                push_custom_line(custom, part);
            }
        } else if let Some(custom) = &mut answer.custom {
            // A legacy free-form answer runs over unindented lines up to the next question.
            push_custom_line(custom, line);
        } else if let Some(item) = line.strip_prefix("- ") {
            let indented_block = item == "Other:" && lines.peek().is_some_and(|next| next.starts_with("  "));
            if indented_block {
                answer.custom = Some(String::new());
                indented_custom = true;
            } else if question.options.iter().any(|option| option.label == item) {
                answer.selected.push(item.to_string());
            } else if item == "Other:" {
                answer.custom = Some(String::new());
                indented_custom = true;
            } else if let Some(custom) = item.strip_prefix("Other: ") {
                answer.custom = Some(custom.to_string());
            }
        }
    }
    for answer in &mut answers {
        if let Some(custom) = &mut answer.custom {
            custom.truncate(custom.trim_end().len());
        }
    }
    Some(answers)
}

fn push_custom_line(custom: &mut String, line: &str) {
    if !custom.is_empty() {
        custom.push('\n');
    }
    custom.push_str(line);
}

fn cancelled(message: &str) -> String {
    format!("{message} {CANCEL_ADVICE}")
}

pub struct AskUserQuestion {
    /// Whether Plan mode is on, which offers the "Finalize plan now" wrap-up button.
    interviewing: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl AskUserQuestion {
    pub fn new(interviewing: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self { interviewing }
    }
}

#[async_trait]
impl Tool for AskUserQuestion {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: ASK_USER_QUESTION.into(),
            description: "Ask the user 1-3 structured questions with meaningful preset options when a preference, tradeoff, or missing detail materially changes what you would do. Do not ask about facts you can discover from the repository or system.".into(),
            input_schema: schema(),
            loading: Loading::Always,
            // Appends must reach the card in call order.
            parallel_safe: false,
            hint: "ask the user structured multiple-choice questions when a decision is ambiguous".into(),
            guidelines: vec![
                "Prefer wait_for_answer=false whenever you can continue useful work. In Plan mode keep researching or updating supporting docs; in Build you may also make independent changes. Never act on an unresolved choice. Ask 1 focused question for major product/architecture forks, or 1–3 concise independent questions together when they do not depend on each other.".into(),
                "Answers arrive together automatically. When blocked, call wait_for_user_answer alone. Never poll, finish or submit a plan before incorporating the answers.".into(),
                "Ask about decisions the code cannot resolve, with 2–4 options and your recommendation first. Never ask whether an agreed plan is OK.".into(),
                "Use ask_user_question for important choices the codebase cannot answer: approach, scope, UX preferences. Each question needs 2-4 mutually exclusive options and must stand on its own, since the user may see only the question card rather than earlier text or tool output; the user can always answer with free-form text instead.".into(),
                "Do not use ask_user_question for facts discoverable from the repository, trivial decisions, or confirmations of an obvious next step.".into(),
            ],
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, context: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let questions = match normalize(&input) {
            Ok(questions) => questions,
            Err(error) => return Ok(cancelled(&format!("Error: {error}.")).into()),
        };
        let offer_wrap_up = (self.interviewing)();
        if !context.user.present() {
            return Ok(cancelled("Interactive UI is not available, so the questions could not be shown.").into());
        }
        let wait = input["wait_for_answer"] != false;
        let user = &context.user;
        let queue = &user.control.questions;
        let Some((id, added)) = queue.append(&context.call_id, questions, offer_wrap_up) else {
            return Ok(WRAP_UP_INSTRUCTION.to_string().into());
        };
        user.emit(crate::Event::Question { id, questions: added, wrap_up: offer_wrap_up });
        if wait {
            user.wait_for_answers().await;
            if let Some((questions, answer)) = queue.take_single(&context.call_id) {
                return Ok(result(&questions, &answer).into());
            }
        }
        Ok(PENDING.to_string().into())
    }
}

pub const WAIT_FOR_USER_ANSWER: &str = "wait_for_user_answer";
pub const PENDING: &str = "Questions shown. Answers will arrive together automatically. Continue independent work, then call wait_for_user_answer if blocked.";
pub const ANSWER_PREFIX: &str = "answers:";

pub struct WaitForUserAnswer;

#[async_trait]
impl Tool for WaitForUserAnswer {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: WAIT_FOR_USER_ANSWER.into(),
            description: "Wait for all outstanding questions when a decision blocks progress. Returns immediately if none are open.".into(),
            input_schema: json!({"type":"object","properties":{"question_id":{"type":"string","description":"Optional ID of the blocking decision."}},"additionalProperties":false}),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "wait for outstanding user answers when blocked".into(),
            guidelines: vec![],
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, _: Value, context: &ToolContext<'_>) -> Result<ToolOutput, String> {
        context.user.wait_for_answers().await;
        Ok("No questions remain open. Use the submitted answers, if any.".to_string().into())
    }
}

#[derive(Default)]
pub(crate) struct Questions {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    revision: u64,
    open: Vec<Group>,
    ready: Vec<(Vec<Group>, Answer)>,
    wrapped: bool,
    ultra: bool,
}

struct Group {
    call: String,
    questions: Vec<Question>,
}

impl Questions {
    // Each append invalidates submissions made from an older snapshot of the card.
    pub(crate) fn append(&self, call: &str, mut questions: Vec<Question>, ultra: bool) -> Option<(String, Vec<Question>)> {
        let mut state = self.state.lock().unwrap();
        if state.wrapped {
            return None;
        }
        state.revision += 1;
        let id = format!("q{}", state.revision);
        state.ultra |= ultra;
        let mut used: HashSet<_> = state.open.iter()
            .flat_map(|group| group.questions.iter().map(|q| q.id.clone())).collect();
        for (index, question) in questions.iter_mut().enumerate() {
            while !used.insert(question.id.clone()) {
                question.id = format!("{id}_{index}_{}", question.id);
            }
        }
        state.open.push(Group { call: call.into(), questions: questions.clone() });
        Some((id, questions))
    }

    pub(crate) fn answer(&self, id: &str, answer: Answer) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.open.is_empty() || id != format!("q{}", state.revision) {
            return false;
        }
        if let Answer::Answered(answers) = &answer {
            let answered: HashSet<_> = answers.iter()
                .filter(|a| !a.selected.is_empty() || a.custom.as_ref().is_some_and(|s| !s.trim().is_empty()))
                .map(|a| &a.question_id)
                .collect();
            let mut questions = state.open.iter().flat_map(|g| &g.questions);
            if questions.clone().count() != answers.len() || !questions.all(|q| answered.contains(&q.id)) {
                return false;
            }
        }
        if answer == Answer::WrapUp {
            if !state.ultra { return false; }
            state.wrapped = true;
        }
        state.ultra = false;
        let groups = std::mem::take(&mut state.open);
        state.ready.push((groups, answer));
        self.changed.notify_waiters();
        true
    }

    pub(crate) fn open(&self) -> bool {
        !self.state.lock().unwrap().open.is_empty()
    }

    pub(crate) fn pending(&self) -> bool {
        let state = self.state.lock().unwrap();
        !state.open.is_empty() || !state.ready.is_empty()
    }

    pub(crate) async fn wait(&self) {
        loop {
            let notified = self.changed.notified();
            if !self.open() { return; }
            notified.await;
        }
    }

    pub(crate) async fn submitted(&self) {
        loop {
            let notified = self.changed.notified();
            if !self.state.lock().unwrap().ready.is_empty() { return; }
            notified.await;
        }
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        *state = State { revision: state.revision, ..State::default() };
        self.changed.notify_waiters();
    }

    pub(crate) fn take_single(&self, call: &str) -> Option<(Vec<Question>, Answer)> {
        let mut state = self.state.lock().unwrap();
        let (groups, _) = state.ready.last()?;
        if groups.len() != 1 || groups[0].call != call { return None; }
        let (groups, answer) = state.ready.pop()?;
        Some((groups.into_iter().next()?.questions, answer))
    }

    pub(crate) fn reminder(&self) -> Option<Note> {
        let state = self.state.lock().unwrap();
        if state.open.is_empty() { return None; }
        let questions = state.open.iter().flat_map(|g| &g.questions).map(|q| {
            let labels = q.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>().join(", ");
            format!("{}: {} ({labels})", q.id, q.question)
        }).collect::<Vec<_>>().join("\n");
        Some(Note { tag: "questions:pending".into(), text: format!("Already asked, still pending. Wait before finishing:\n{questions}") })
    }

    pub(crate) fn notes(&self) -> Vec<Note> {
        let ready = std::mem::take(&mut self.state.lock().unwrap().ready);
        ready.into_iter().map(|(groups, answer)| {
            // Store byte ranges in the hidden tag so replay can recover each call's
            // own result even for identical prompts or free text containing headings.
            let mut text = String::new();
            let mut ranges = Vec::new();
            for group in groups {
                let start = if matches!(answer, Answer::Answered(_)) || text.is_empty() {
                    if !text.is_empty() { text.push_str("\n\n"); }
                    let start = text.len();
                    text.push_str(&result(&group.questions, &answer));
                    start
                } else { 0 };
                ranges.push((group.call, start, text.len()));
            }
            Note { tag: format!("{ANSWER_PREFIX}{}", json!(ranges)), text }
        }).collect()
    }
}

fn result(questions: &[Question], answer: &Answer) -> String {
    match answer {
        Answer::WrapUp => WRAP_UP_INSTRUCTION.into(),
        Answer::Cancelled => cancelled("The user dismissed the questions without answering."),
        Answer::Answered(answers) => format_answers(questions, answers),
    }
}

pub fn answer_results<'a>(tag: &str, text: &'a str) -> Vec<(String, &'a str)> {
    let Some(raw) = tag.strip_prefix(ANSWER_PREFIX) else { return vec![]; };
    serde_json::from_str::<Vec<(String, usize, usize)>>(raw).unwrap_or_default().into_iter()
        .filter_map(|(id, start, end)| Some((id, text.get(start..end)?))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Value {
        json!({ "questions": [
            {
                "id": "scope", "header": " Scope ", "question": "How far should this go?",
                "options": [
                    { "label": "Just the bug", "description": "Smallest change." },
                    { "label": "Bug and tests", "description": "Adds coverage." }
                ]
            },
            {
                "id": "targets", "header": "Targets", "question": "Which platforms?", "multiSelect": true,
                "options": [
                    { "label": "macOS", "description": "The app." },
                    { "label": "CLI", "description": "The command." },
                    { "label": "Both later", "description": "Decide after." }
                ]
            }
        ] })
    }

    #[test]
    fn questions_are_trimmed_and_checked() {
        let questions = normalize(&input()).unwrap();
        assert_eq!(questions[0].header, "Scope");
        assert!(!questions[0].multi_select);
        assert!(questions[1].multi_select);
        assert_eq!(questions[1].options.len(), 3);

        assert_eq!(normalize(&json!({})).unwrap_err(), "questions must be an array");
        assert_eq!(normalize(&json!({ "questions": [] })).unwrap_err(), "questions must contain 1-3 items");
        let four = json!({ "questions": [input()["questions"][0], input()["questions"][0], input()["questions"][0], input()["questions"][0]] });
        assert_eq!(normalize(&four).unwrap_err(), "questions must contain 1-3 items");
        let mut one_option = input();
        one_option["questions"][0]["options"].as_array_mut().unwrap().pop();
        assert_eq!(normalize(&one_option).unwrap_err(), "question 1 options must contain 2-4 items");
        let mut blank = input();
        blank["questions"][1]["options"][2]["description"] = json!("  ");
        assert_eq!(normalize(&blank).unwrap_err(), "question 2 option 3 requires a label and a description");
        let mut no_header = input();
        no_header["questions"][0]["header"] = json!("");
        assert_eq!(normalize(&no_header).unwrap_err(), "question 1 requires non-empty id, header, and question");
    }

    #[test]
    fn answers_read_back_as_they_were_written() {
        let questions = normalize(&input()).unwrap();
        let answers = vec![
            QuestionAnswer { question_id: "scope".into(), selected: vec![], custom: Some("Only the parser,\nnot the lexer".into()) },
            QuestionAnswer { question_id: "targets".into(), selected: vec!["macOS".into(), "CLI".into()], custom: None },
        ];
        let text = format_answers(&questions, &answers);
        assert_eq!(
            text,
            "The user answered your questions:\n\n**Scope** — How far should this go?\n- Other:\n  Only the parser,\n  not the lexer\n\n**Targets** — Which platforms?\n- macOS\n- CLI"
        );
        let parsed = parse_answers(&questions, &text).unwrap();
        assert_eq!(parsed, answers);
        assert_eq!(parse_answers(&questions, WRAP_UP_INSTRUCTION), None);
    }

    #[test]
    fn single_line_custom_answers_keep_their_wire_format() {
        let questions = normalize(&input()).unwrap();
        let answers = vec![
            QuestionAnswer { question_id: "scope".into(), selected: vec![], custom: Some("Only the parser".into()) },
            QuestionAnswer { question_id: "targets".into(), selected: vec!["CLI".into()], custom: None },
        ];
        let text = format_answers(&questions, &answers);
        assert_eq!(
            text,
            "The user answered your questions:\n\n**Scope** — How far should this go?\n- Other: Only the parser\n\n**Targets** — Which platforms?\n- CLI"
        );
        assert_eq!(parse_answers(&questions, &text), Some(answers));
    }

    #[test]
    fn multi_line_custom_answers_keep_every_line_verbatim() {
        let questions = normalize(&input()).unwrap();
        let custom = "First line\n\n  indented line\n- bullet\nmacOS\n**Targets** — Which platforms?\nlast";
        let answers = vec![
            QuestionAnswer { question_id: "scope".into(), selected: vec![], custom: Some(custom.into()) },
            QuestionAnswer { question_id: "targets".into(), selected: vec!["CLI".into()], custom: None },
        ];
        let text = format_answers(&questions, &answers);
        assert!(text.contains("- Other:\n  First line\n  \n    indented line\n  - bullet\n  macOS\n  **Targets** — Which platforms?\n  last"));
        let parsed = parse_answers(&questions, &text).unwrap();
        assert_eq!(parsed, answers);
        assert!(parsed[0].selected.is_empty(), "a custom answer never picks a preset");
    }

    #[test]
    fn legacy_custom_answers_keep_continuation_lines_after_other_starts() {
        let questions = normalize(&input()).unwrap();
        let text = "The user answered your questions:\n\n**Scope** — How far should this go?\n- Other: First line\n- second line\nmacOS\nThird line\n\n**Targets** — Which platforms?\n- CLI";
        let parsed = parse_answers(&questions, text).unwrap();
        assert_eq!(parsed[0].custom.as_deref(), Some("First line\n- second line\nmacOS\nThird line"));
        assert!(parsed[0].selected.is_empty());
        assert_eq!(parsed[1].selected, ["CLI"]);
    }

    #[test]
    fn an_option_named_other_is_distinct_from_a_multiline_custom_block() {
        let mut data = input();
        data["questions"][0]["options"][0]["label"] = json!("Other:");
        let questions = normalize(&data).unwrap();
        let picked = vec![
            QuestionAnswer { question_id: "scope".into(), selected: vec!["Other:".into()], custom: None },
            QuestionAnswer { question_id: "targets".into(), selected: vec!["CLI".into()], custom: None },
        ];
        let text = format_answers(&questions, &picked);
        assert_eq!(parse_answers(&questions, &text), Some(picked));

        let custom = "line one\nline two";
        let answered = vec![
            QuestionAnswer { question_id: "scope".into(), selected: vec![], custom: Some(custom.into()) },
            QuestionAnswer { question_id: "targets".into(), selected: vec!["CLI".into()], custom: None },
        ];
        let text = format_answers(&questions, &answered);
        assert_eq!(parse_answers(&questions, &text), Some(answered));
    }

    #[tokio::test]
    async fn with_nobody_to_ask_the_model_is_told_to_carry_on() {
        let tool = AskUserQuestion::new(Arc::new(|| false));
        let context = ToolContext::detached("/tmp");
        let result = tool.run(input(), &context).await.unwrap().text;
        assert!(result.starts_with("Interactive UI is not available"));
        let result = tool.run(json!({ "questions": "x" }), &context).await.unwrap().text;
        assert_eq!(result, format!("Error: questions must be an array. {CANCEL_ADVICE}"));
    }
}
