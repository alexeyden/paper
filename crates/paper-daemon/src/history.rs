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
