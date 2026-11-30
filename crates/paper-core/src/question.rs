use crate::{
    event::RoundTool,
    ids::QuestionId,
    tool::{ToolCall, ToolResult},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MAX_FREE_TEXT_ANSWER_BYTES: usize = 16 * 1024;

pub fn validate_free_text(answer: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!answer.trim().is_empty(), "Enter an answer");
    anyhow::ensure!(
        answer.len() <= MAX_FREE_TEXT_ANSWER_BYTES,
        "Answer must be at most {MAX_FREE_TEXT_ANSWER_BYTES} bytes"
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerKind {
    SingleChoice,
    MultiSelect,
    FreeText,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub prompt: String,
    pub kind: AnswerKind,
    #[serde(default)]
    pub choices: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    pub questions: Vec<Question>,
    pub deadline: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitingQuestion {
    pub version: u32,
    pub id: QuestionId,
    pub questions: Vec<Question>,
    pub deadline: Option<DateTime<Utc>>,
    pub step: usize,
    pub completed: Vec<RoundTool>,
    pub asking: RoundTool,
    pub remaining: Vec<ToolCall>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Resolution {
    Answered { answers: Vec<Value> },
    TimedOut,
    Cancelled,
}

impl Resolution {
    pub fn result(&self) -> ToolResult {
        match self {
            Self::Answered { answers } => ToolResult::success(json!({"answers": answers})),
            Self::TimedOut => ToolResult::failure("timed_out", "Question deadline elapsed", None),
            Self::Cancelled => ToolResult::failure("cancelled", "Question cancelled", None),
        }
    }
}

impl AskRequest {
    pub fn validate(&self) -> anyhow::Result<()> {
        use anyhow::ensure;
        ensure!(
            (1..=3).contains(&self.questions.len()),
            "Expected one to three questions"
        );
        for q in &self.questions {
            ensure!(
                !q.prompt.trim().is_empty() && q.prompt.len() <= 4096,
                "Invalid question prompt"
            );
            match q.kind {
                AnswerKind::FreeText => {
                    ensure!(q.choices.is_empty(), "Free text cannot have choices")
                }
                _ => {
                    ensure!(
                        (2..=20).contains(&q.choices.len()),
                        "Expected two to twenty choices"
                    );
                    let unique: std::collections::HashSet<_> = q.choices.iter().collect();
                    ensure!(
                        unique.len() == q.choices.len()
                            && q.choices
                                .iter()
                                .all(|item| !item.trim().is_empty() && item.len() <= 512),
                        "Choices must be distinct and nonempty"
                    );
                }
            }
        }
        Ok(())
    }
}

impl WaitingQuestion {
    pub fn validate(&self, answers: &[Value]) -> anyhow::Result<()> {
        anyhow::ensure!(
            answers.len() == self.questions.len(),
            "Supply one answer per question"
        );
        for (question, answer) in self.questions.iter().zip(answers) {
            let choice = |value: &Value| {
                value
                    .as_str()
                    .is_some_and(|text| question.choices.iter().any(|choice| choice == text))
            };
            let valid = match question.kind {
                AnswerKind::FreeText => answer
                    .as_str()
                    .is_some_and(|text| validate_free_text(text).is_ok()),
                AnswerKind::SingleChoice => choice(answer),
                AnswerKind::MultiSelect => answer.as_array().is_some_and(|items| {
                    let chosen: std::collections::HashSet<_> =
                        items.iter().filter_map(Value::as_str).collect();
                    !items.is_empty() && chosen.len() == items.len() && items.iter().all(choice)
                }),
            };
            anyhow::ensure!(valid, "Invalid answer for {}", question.prompt);
        }
        Ok(())
    }
}
