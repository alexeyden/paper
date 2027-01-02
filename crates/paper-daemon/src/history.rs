use paper_core::{
    event::{Event, OpenAiReplay, Outcome, Record},
    ids::{ToolCallId, TurnId},
    tool::{ToolCall, ToolResult},
};
use paper_providers::Message;
use std::collections::HashMap;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Memory {
    pub through: u64,
    pub summary: String,
}

const TOOL_MARKUP: &[&str] = &[
    "<｜｜DSML｜｜",
    "</｜｜DSML｜｜",
    "<|tool_calls|>",
    "</|tool_calls|>",
    "<tool_calls>",
    "<function_call>",
    "<|python_tag|>",
];

pub(crate) fn usable_report(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty() && !TOOL_MARKUP.iter().any(|marker| text.starts_with(marker))
}

pub(crate) fn usable_summary(summary: &str) -> bool {
    let summary = summary.trim();
    !summary.is_empty() && !TOOL_MARKUP.iter().any(|marker| summary.contains(marker))
}

/// Keep draining the stream for usage and completion after reaching the cap.
pub(crate) struct SummaryBuffer {
    limit: usize,
    text: String,
    truncated: bool,
}

impl SummaryBuffer {
    pub fn new(max_tokens: usize) -> Self {
        Self {
            limit: max_tokens * 4,
            text: String::new(),
            truncated: false,
        }
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn push(&mut self, delta: &str) {
        if self.truncated {
            return;
        }
        let remaining = self.limit - self.text.len();
        if delta.len() <= remaining {
            self.text.push_str(delta);
            return;
        }
        self.text
            .push_str(&delta[..delta.floor_char_boundary(remaining)]);
        self.truncated = true;
    }

    pub fn finish(mut self, fallback: String) -> String {
        let limit = self.limit;
        if !usable_summary(&self.text) {
            self.text = fallback;
            self.truncated = self.text.len() > limit;
        }
        if self.truncated {
            const NOTICE: &str = "\n[Summary truncated]";
            self.text.truncate(
                self.text
                    .floor_char_boundary(limit.saturating_sub(NOTICE.len())),
            );
            self.text.push_str(NOTICE);
        }
        self.text
    }
}

/// Build a bounded memory from conversation text when the model returns
/// tool-call markup instead of a summary.
pub(crate) fn fallback_summary(messages: &[Message]) -> String {
    fn excerpt(text: &str, limit: usize) -> String {
        if text.chars().count() <= limit {
            text.to_owned()
        } else {
            let mut excerpt: String = text.chars().take(limit).collect();
            excerpt.push('…');
            excerpt
        }
    }
    fn append_bounded(target: &mut Vec<String>, used: &mut usize, limit: usize, line: String) {
        if *used >= limit {
            return;
        }
        let line = excerpt(&line, 1_000);
        *used += line.chars().count();
        target.push(line);
    }

    let mut requests = Vec::new();
    let mut recent = Vec::new();
    let mut request_bytes = 0;
    let mut recent_bytes = 0;
    for message in messages {
        match message {
            Message::User(text) | Message::UserImages { text, .. } => {
                append_bounded(
                    &mut requests,
                    &mut request_bytes,
                    4_096,
                    format!("User: {}", excerpt(text, 600)),
                );
            }
            Message::Assistant { text, calls, .. } => {
                if !text.trim().is_empty() {
                    append_bounded(
                        &mut recent,
                        &mut recent_bytes,
                        6_000,
                        format!("Assistant: {}", excerpt(text, 400)),
                    );
                }
                if !calls.is_empty() {
                    let names = calls
                        .iter()
                        .map(|call| call.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    append_bounded(
                        &mut recent,
                        &mut recent_bytes,
                        6_000,
                        format!("Tool calls: {names}"),
                    );
                }
            }
            Message::Tool { call, result } => {
                let outcome = match &result.error {
                    Some(error) => format!("Tool {} failed: {}", call.name, error.message),
                    None => format!("Tool {} completed", call.name),
                };
                append_bounded(&mut recent, &mut recent_bytes, 6_000, outcome);
            }
        }
    }
    let mut summary =
        String::from("Automatic fallback memory. The model did not produce a usable summary.\n");
    if !requests.is_empty() {
        summary.push_str("\nUser requests:\n");
        summary.push_str(&requests.join("\n"));
    }
    if !recent.is_empty() {
        summary.push_str("\n\nRecent work:\n");
        summary.push_str(&recent.join("\n"));
    }
    if requests.is_empty() && recent.is_empty() {
        summary.push_str("\nNo usable conversation details were available.");
    }
    summary
}

#[derive(Default)]
pub(crate) struct History {
    pub exchanges: Vec<(u64, Vec<Message>)>,
    pub memory: Option<Memory>,
    current: Option<Exchange>,
    pub prompt_ratio: Option<f64>,
}

#[derive(Default)]
struct Exchange {
    id: Option<TurnId>,
    messages: Vec<Message>,
    unknown: HashMap<ToolCallId, (u64, String)>,
    text: String,
    reasoning: String,
    tools_seen: bool,
    replay: Option<OpenAiReplay>,
    results: HashMap<u64, (ToolCallId, String, ToolResult)>,
    committed: bool,
    rounds: Vec<(u64, usize)>,
}

pub(crate) fn round(
    text: String,
    reasoning: String,
    tools: &[(ToolCall, ToolResult)],
    replay: Option<OpenAiReplay>,
) -> Vec<Message> {
    let mut messages = vec![Message::Assistant {
        text,
        reasoning,
        replay,
        calls: tools.iter().map(|(call, _)| call.clone()).collect(),
    }];
    messages.extend(tools.iter().map(|(call, result)| Message::Tool {
        call: call.clone(),
        result: result.clone(),
    }));
    messages
}

impl History {
    pub fn continuation(
        &mut self,
        tools: &[paper_core::event::RoundTool],
    ) -> std::io::Result<Continuation> {
        let exchange = self
            .current
            .take()
            .ok_or_else(|| std::io::Error::other("Missing waiting exchange"))?;
        let mut results = Vec::new();
        for tool in tools {
            let (_, _, result) = exchange
                .results
                .get(&tool.start_seq)
                .filter(|(id, name, _)| *id == tool.call.id && *name == tool.call.name)
                .ok_or_else(|| std::io::Error::other("Missing completed tool result"))?;
            results.push((tool.call.clone(), result.clone()));
        }
        Ok(Continuation {
            messages: exchange.messages,
            text: exchange.text,
            reasoning: exchange.reasoning,
            results,
            replay: exchange.replay,
            rounds: exchange.rounds,
        })
    }

    pub fn apply(&mut self, record: &Record) {
        match &record.event {
            Event::UserPrompt { text }
            | Event::PromptAccepted { text, .. }
            | Event::InputAccepted { text, .. } => {
                self.current = Some(Exchange {
                    id: record.turn_id.clone(),
                    messages: vec![Message::User(text.clone())],
                    ..Exchange::default()
                });
                return;
            }
            Event::TurnStarted {} => {
                self.current.get_or_insert_with(|| Exchange {
                    id: record.turn_id.clone(),
                    ..Exchange::default()
                });
                return;
            }
            _ => {}
        }

        if self.current.is_none()
            && matches!(
                &record.event,
                Event::PeerIncorporated { .. }
                    | Event::TextDelta { .. }
                    | Event::ReasoningDelta { .. }
                    | Event::ToolStarted { .. }
                    | Event::ToolCompleted { .. }
                    | Event::OpenAiReplay { .. }
                    | Event::RoundCommitted { .. }
                    | Event::TurnCompleted(_)
                    | Event::TurnFailed(_)
            )
        {
            // A saved summary can cover the beginning of this turn. Rebuild its
            // remaining rounds even though the original prompt precedes `through`.
            self.current = Some(Exchange {
                id: record.turn_id.clone(),
                ..Exchange::default()
            });
        }
        let Some(exchange) = self
            .current
            .as_mut()
            .filter(|turn| turn.id == record.turn_id)
        else {
            return;
        };
        match &record.event {
            Event::PeerIncorporated { text, .. } => {
                exchange.messages.push(Message::User(text.clone()))
            }
            Event::TextDelta { text } => exchange.text.push_str(text),
            Event::ReasoningDelta { text } => exchange.reasoning.push_str(text),
            Event::ToolStarted { call_id, name, .. } => {
                exchange.tools_seen = true;
                exchange
                    .unknown
                    .insert(call_id.clone(), (record.seq, name.clone()));
            }
            Event::ToolCompleted {
                call_id, result, ..
            } => {
                if let Some((start, name)) = exchange.unknown.remove(call_id) {
                    exchange
                        .results
                        .insert(start, (call_id.clone(), name, result.clone()));
                }
            }
            Event::OpenAiReplay { replay } => exchange.replay.clone_from(replay),
            Event::RoundCommitted { version: 1, tools } => {
                let resolved: Option<Vec<_>> = tools
                    .iter()
                    .map(|tool| {
                        exchange
                            .results
                            .get(&tool.start_seq)
                            .filter(|(id, name, _)| *id == tool.call.id && *name == tool.call.name)
                            .map(|(_, _, result)| (tool.call.clone(), result.clone()))
                    })
                    .collect();
                if let Some(resolved) = resolved {
                    for tool in tools {
                        exchange.results.remove(&tool.start_seq);
                    }
                    exchange.messages.extend(round(
                        std::mem::take(&mut exchange.text),
                        std::mem::take(&mut exchange.reasoning),
                        &resolved,
                        exchange.replay.take(),
                    ));
                    exchange.rounds.push((record.seq, exchange.messages.len()));
                    exchange.committed = true;
                    exchange.tools_seen =
                        !exchange.results.is_empty() || !exchange.unknown.is_empty();
                }
            }
            Event::TurnCompleted(terminal) | Event::TurnFailed(terminal) => {
                let mut exchange = self.current.take().expect("current exchange");
                if !exchange.committed
                    && !exchange.tools_seen
                    && terminal.outcome == Outcome::Success
                {
                    exchange.messages.extend(round(
                        exchange.text,
                        exchange.reasoning,
                        &[],
                        exchange.replay,
                    ));
                } else if terminal.outcome != Outcome::Success || exchange.tools_seen {
                    let mut note = format!(
                        "Paper observation: {}",
                        terminal.message.as_deref().unwrap_or(
                            "Some legacy tool round boundaries could not be reconstructed."
                        )
                    );
                    let mut observed: Vec<_> = exchange.results.into_iter().collect();
                    observed.sort_unstable_by_key(|(seq, _)| *seq);
                    for (seq, (_, name, result)) in observed {
                        let status = if result.ok { "success" } else { "failure" };
                        let details = serde_json::to_string(&result).unwrap_or_default();
                        let excerpt: String = details.chars().take(512).collect();
                        note.push_str(&format!(" Tool {name} started at sequence {seq} and recorded {status}: {excerpt}."));
                    }
                    let mut unknown: Vec<_> = exchange.unknown.values().collect();
                    unknown.sort_unstable_by_key(|(seq, _)| *seq);
                    for (seq, name) in unknown {
                        note.push_str(&format!(
                            " Tool {name} started at sequence {seq}. Outcome unknown."
                        ));
                    }
                    if !exchange.text.is_empty() {
                        let excerpt: String = exchange.text.chars().take(2048).collect();
                        note.push_str(&format!(" Uncommitted assistant text: {excerpt}"));
                    }
                    exchange.messages.push(Message::User(note));
                }
                let mut chunks = Vec::new();
                let mut start = 0;
                for (seq, end) in exchange.rounds {
                    if end <= start || end > exchange.messages.len() {
                        continue;
                    }
                    chunks.push((seq, exchange.messages[start..end].to_vec()));
                    start = end;
                }
                if start < exchange.messages.len() {
                    chunks.push((record.seq, exchange.messages[start..].to_vec()));
                }
                if chunks.is_empty() && !exchange.messages.is_empty() {
                    chunks.push((record.seq, exchange.messages));
                }
                self.exchanges.extend(chunks);
            }
            _ => {}
        }
    }
}

pub(crate) struct Continuation {
    pub messages: Vec<Message>,
    pub text: String,
    pub reasoning: String,
    pub results: Vec<(ToolCall, ToolResult)>,
    pub replay: Option<OpenAiReplay>,
    pub rounds: Vec<(u64, usize)>,
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use paper_core::{ids::ToolCallId, tool::ToolResult};

    #[test]
    fn rejects_tool_call_markup_from_summary_models() {
        assert!(usable_summary("User wants systemd unit generation."));
        assert!(!usable_summary(""));
        assert!(!usable_summary(
            "I'll inspect the model.\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"shell.run\">"
        ));
        assert!(!usable_summary("<|tool_calls|>fs.read</|tool_calls|>"));
    }

    #[test]
    fn fallback_memory_keeps_requests_and_recent_work() {
        let messages = vec![
            Message::User("Generate the systemd units and keep the deb layout".into()),
            Message::Assistant {
                text: "I added the unit builder.".into(),
                reasoning: String::new(),
                calls: vec![ToolCall {
                    id: ToolCallId("call".into()),
                    name: "fs.edit".into(),
                    arguments: "{}".into(),
                }],
                replay: None,
            },
            Message::Tool {
                call: ToolCall {
                    id: ToolCallId("call".into()),
                    name: "shell.run".into(),
                    arguments: "{}".into(),
                },
                result: ToolResult::failure("exit", "pytest failed", None),
            },
        ];
        let summary = fallback_summary(&messages);
        assert!(summary.starts_with("Automatic fallback memory."));
        assert!(summary.contains("Generate the systemd units"));
        assert!(summary.contains("I added the unit builder."));
        assert!(summary.contains("Tool calls: fs.edit"));
        assert!(summary.contains("Tool shell.run failed: pytest failed"));
        assert!(!summary.contains("<｜｜DSML｜｜"));
    }
}
