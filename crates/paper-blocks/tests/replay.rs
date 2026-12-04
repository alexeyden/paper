use paper_blocks::Transcript;
use paper_core::{
    event::{Event, Record, Status},
    rpc::Attached,
};
use paper_ui::sheet::{Content, ToolStatus};
use serde_json::json;

fn records(jsonl: &str) -> Vec<Record> {
    jsonl
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn live_projection_discards_old_blocks_and_preserves_a_streaming_reply() {
    let template = records(include_str!("../../paper-session/tests/fixtures/m0.jsonl")).remove(0);
    let mut view = Transcript::new(template.session_id.clone());
    let mut seq = 0;
    for i in 0..400 {
        let turn = paper_core::ids::TurnId(format!("turn_window_{i}"));
        for event in [
            Event::TurnStarted {},
            Event::TextDelta {
                text: format!("Reply {i}"),
            },
            Event::TurnCompleted(paper_core::event::Terminal {
                outcome: paper_core::event::Outcome::Success,
                failure: None,
                interrupted: false,
                message: None,
            }),
        ] {
            seq += 1;
            view.apply(&Record {
                seq,
                turn_id: Some(turn.clone()),
                event,
                ..template.clone()
            })
            .unwrap();
        }
        if seq % 96 == 0 {
            view.trim_before(seq - 96);
        }
        assert!(view.blocks().len() <= 64);
    }
    let turn = paper_core::ids::TurnId("turn_active".into());
    for event in [
        Event::TurnStarted {},
        Event::TextDelta {
            text: "Still ".into(),
        },
    ] {
        seq += 1;
        view.apply(&Record {
            seq,
            turn_id: Some(turn.clone()),
            event,
            ..template.clone()
        })
        .unwrap();
    }
    view.trim_before(seq);
    view.apply(&Record {
        seq: seq + 1,
        turn_id: Some(turn),
        event: Event::TextDelta {
            text: "writing".into(),
        },
        ..template
    })
    .unwrap();
    assert_eq!(view.blocks().len(), 1);
    assert_eq!(view.blocks()[0].content.text(), "Still writing");
    assert_eq!(view.sequence, seq + 1);
}

#[test]
fn snapshot_and_live_split_at_every_watermark() {
    for fixture in [
        include_str!("../../paper-session/tests/fixtures/m0.jsonl"),
        include_str!("fixtures/post-tool-error.jsonl"),
    ] {
        let events = records(fixture);
        let session = events[0].session_id.clone();
        let mut whole = Transcript::new(session.clone());
        for record in &events {
            whole.apply(record).unwrap();
        }
        for split in 0..=events.len() {
            let snapshot = events[..split].to_vec();
            let status = snapshot
                .iter()
                .rev()
                .find_map(|record| match record.event {
                    Event::SessionStatus { status } => Some(status),
                    _ => None,
                })
                .unwrap_or(Status::Idle);
            let mut view = Transcript::from_attach(Attached {
                session_id: session.clone(),
                watermark: split as u64,
                status,
                events: snapshot,
            })
            .unwrap();
            // A live notification can arrive for any record already in the snapshot.
            for record in &events {
                view.apply(record).unwrap();
            }
            assert_eq!(view.blocks(), whole.blocks(), "watermark {split}");
            assert_eq!(view.sequence, events.len() as u64);
            assert_eq!(view.status, whole.status);
            assert_eq!(view.active, whole.active);
            assert_eq!(
                view.usage.as_ref().map(|usage| usage.total_tokens),
                whole.usage.as_ref().map(|usage| usage.total_tokens)
            );
            assert_eq!(view.cwd, whole.cwd);
            assert_eq!(view.model, whole.model);
        }
    }
}

#[test]
fn preserves_passages_tool_identity_and_pending_terminal_record() {
    let events = records(include_str!("fixtures/post-tool-error.jsonl"));
    let mut view = Transcript::new(events[0].session_id.clone());
    assert_eq!(view.apply(&events[1]).unwrap_err().expected, 1);
    for record in &events[..events.len() - 1] {
        view.apply(record).unwrap();
    }
    assert_eq!(view.status, Status::Idle);
    assert_eq!(
        view.active.as_ref(),
        events.last().unwrap().turn_id.as_ref()
    );
    let blocks = view.blocks();
    assert_eq!(
        blocks
            .iter()
            .map(|block| block.id.sequence)
            .collect::<Vec<_>>(),
        [3, 5, 6, 8, 9, 11]
    );
    // The next provider round reused call_a after the read completed.
    assert!(blocks[2].content.text().contains("note.txt"));
    assert!(blocks[4].content.text().contains("other.txt"));
    assert_eq!(blocks[2].revision, 7);
    assert_eq!(blocks[4].revision, 10);
    assert!(
        matches!(&blocks[2].content, Content::ToolGroup(group) if group.calls[0].status == ToolStatus::Completed)
    );
    assert!(
        matches!(&blocks[4].content, Content::ToolGroup(group) if group.calls[0].status == ToolStatus::Failed && group.calls[0].details().contains("File changed"))
    );
    view.apply(events.last().unwrap()).unwrap();
    assert!(view.active.is_none());
    assert!(view.blocks()[5]
        .content
        .text()
        .contains("kept the original"));
    assert_eq!(view.blocks()[6].content.text(), "Provider disconnected");
}

#[test]
fn activity_summary_uses_observed_thinking_time_and_distinct_file_paths() {
    let session = paper_core::ids::SessionId("ses_summary".into());
    let mut view = Transcript::new(session.clone());
    let mut append = |second: u8, kind: &str, data: serde_json::Value| {
        let record = serde_json::from_value(json!({
            "v":1, "at":format!("2026-11-28T10:00:{second:02}Z"), "seq":view.sequence + 1,
            "session_id":session, "turn_id":"turn_summary", "type":kind, "data":data
        }))
        .unwrap();
        view.apply(&record).unwrap();
    };
    append(1, "reasoning.delta", json!({"text":"First"}));
    append(14, "reasoning.delta", json!({"text":" thought"}));
    for (i, path) in ["one", "two", "one", "three"].into_iter().enumerate() {
        append(
            15 + i as u8 * 2,
            "tool.started",
            json!({"call_id":"read","name":"fs.read","arguments":{"path":path}}),
        );
        append(
            16 + i as u8 * 2,
            "tool.completed",
            json!({"call_id":"read","name":"fs.read","result":{"ok":true}}),
        );
    }
    append(
        23,
        "tool.started",
        json!({"call_id":"sh","name":"shell.run","arguments":{"command":"ls"}}),
    );
    append(
        40,
        "tool.completed",
        json!({"call_id":"sh","name":"shell.run","result":{"ok":true}}),
    );
    assert_eq!(view.blocks().len(), 1);
    let Content::ToolGroup(group) = &view.blocks()[0].content else {
        panic!("expected tool group")
    };
    let reasoning = group.reasoning.as_ref().expect("folded reasoning");
    assert_eq!(reasoning.text, "First thought");
    assert_eq!(reasoning.title(), "Thought for 13s");
    assert_eq!(
        group.finished_summary().unwrap().0,
        "Thought for 13s, read 3 files, ran 1 shell command"
    );
}

#[test]
fn each_tool_round_keeps_its_own_reasoning() {
    let session = paper_core::ids::SessionId("ses_rounds".into());
    let mut view = Transcript::new(session.clone());
    let events = [
        ("reasoning.delta", json!({"text":"Read first"})),
        (
            "tool.started",
            json!({"call_id":"read","name":"fs.read","arguments":{"path":"one.txt"}}),
        ),
        (
            "tool.completed",
            json!({"call_id":"read","name":"fs.read","result":{"ok":true}}),
        ),
        ("reasoning.delta", json!({"text":"Now write"})),
        (
            "tool.started",
            json!({"call_id":"write","name":"fs.write","arguments":{"path":"two.txt"}}),
        ),
        (
            "tool.completed",
            json!({"call_id":"write","name":"fs.write","result":{"ok":true}}),
        ),
    ];
    for (index, (kind, data)) in events.into_iter().enumerate() {
        let record = serde_json::from_value(json!({"v":1,"at":"2026-11-28T10:00:01Z",
            "seq":index+1,"session_id":session,"turn_id":"turn_rounds","type":kind,"data":data}))
        .unwrap();
        view.apply(&record).unwrap();
    }
    let [first, second] = view.blocks() else {
        panic!("expected one tool group per round")
    };
    let Content::ToolGroup(first) = &first.content else {
        panic!("expected the first group")
    };
    let Content::ToolGroup(second) = &second.content else {
        panic!("expected the second group")
    };
    assert_eq!(first.calls[0].name, "fs.read");
    assert_eq!(
        first
            .reasoning
            .as_ref()
            .map(|reasoning| reasoning.text.as_str()),
        Some("Read first")
    );
    assert_eq!(second.calls[0].name, "fs.write");
    assert_eq!(
        second
            .reasoning
            .as_ref()
            .map(|reasoning| reasoning.text.as_str()),
        Some("Now write")
    );
}

#[test]
fn reasoning_stays_a_disclosure_when_no_tool_call_follows() {
    let session = paper_core::ids::SessionId("ses_reasoning".into());
    let mut view = Transcript::new(session.clone());
    let mut append = |second: u8, kind: &str, data: serde_json::Value| {
        let record = serde_json::from_value(json!({
            "v":1, "at":format!("2026-11-28T10:00:{second:02}Z"), "seq":view.sequence + 1,
            "session_id":session, "turn_id":"turn_reasoning", "type":kind, "data":data
        }))
        .unwrap();
        view.apply(&record).unwrap();
    };
    append(1, "reasoning.delta", json!({"text":"Consider the options"}));
    append(2, "text.delta", json!({"text":"The answer."}));
    assert!(matches!(
        &view.blocks()[0].content,
        Content::Disclosure { title, text, .. }
            if title == "Reasoning" && text == "Consider the options"
    ));
    assert_eq!(view.blocks()[1].content.text(), "The answer.");
}

#[test]
fn groups_consecutive_calls_without_moving_late_results_after_conversation() {
    let session = paper_core::ids::SessionId("ses_tools".into());
    let mut view = Transcript::new(session.clone());
    let events = [
        (
            "tool.started",
            json!({"call_id":"shell","name":"shell.run","arguments":{"command":format!("git diff --stat [REDACTED] {}", "long ".repeat(20))}}),
        ),
        (
            "tool.started",
            json!({"call_id":"read","name":"fs.read","arguments":{"path":"note.txt"}}),
        ),
        (
            "tool.completed",
            json!({"call_id":"read","name":"fs.read","result":{"ok":true,"data":{"lines":["before"]}}}),
        ),
        ("text.delta", json!({"text":"Intervening reply"})),
        (
            "tool.started",
            json!({"call_id":"edit","name":"fs.edit","arguments":{"path":"other.txt"}}),
        ),
        (
            "tool.completed",
            json!({"call_id":"shell","name":"shell.run","result":{"ok":true,"data":{"stdout":"shell result"}}}),
        ),
        (
            "turn.failed",
            json!({"outcome":"provider_failure","interrupted":false,"message":"Stopped"}),
        ),
    ];
    for (index, (kind, data)) in events.into_iter().enumerate() {
        let record = serde_json::from_value(json!({"v":1,"at":"2026-11-28T10:00:01Z",
            "seq":index+1,"session_id":session,"turn_id":"turn_tools","type":kind,"data":data}))
        .unwrap();
        view.apply(&record).unwrap();
        if index == 2 {
            let Content::ToolGroup(group) = &view.blocks()[0].content else {
                panic!("expected a group")
            };
            assert_eq!(group.finished_summary().unwrap().0, "Read 1 file");
            assert_eq!(group.calls[0].status, ToolStatus::Running);
        }
    }
    let [first, conversation, second, _] = view.blocks() else {
        panic!("expected two separate groups")
    };
    let Content::ToolGroup(first) = &first.content else {
        panic!("expected first group")
    };
    assert_eq!(
        first
            .calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        ["shell.run", "fs.read"]
    );
    let preview = first.calls[0].preview.as_deref().unwrap();
    assert!(preview.starts_with("git diff --stat [REDACTED]") && preview.ends_with('…'));
    assert!(first.calls[0].details().contains("shell result"));
    assert_eq!(conversation.content.text(), "Intervening reply");
    let Content::ToolGroup(second) = &second.content else {
        panic!("expected second group")
    };
    assert_eq!(second.calls[0].status, ToolStatus::Unknown);
    assert_eq!(second.calls[0].preview.as_deref(), Some("other.txt"));
}

#[test]
fn monitor_wake_updates_the_task_without_showing_an_agent_prompt() {
    let template = records(include_str!("../../paper-session/tests/fixtures/m0.jsonl")).remove(0);
    for signal in [false, true] {
        let mut view = Transcript::new(template.session_id.clone());
        let id = "mon_fixture";
        let mut task = json!({"version":1,"id":id,"name":"Stage recovery","status":"running",
            "completion":if signal {"signal"} else {"exit"}, "dropped_bytes":0,"dropped_lines":0});
        let apply = |view: &mut Transcript, kind, data| {
            let event = serde_json::from_value(json!({"type":kind,"data":data})).unwrap();
            view.apply(&Record {
                seq: view.sequence + 1,
                event,
                ..template.clone()
            })
            .unwrap();
        };
        apply(&mut view, "monitor.changed", task.clone());
        if signal {
            apply(
                &mut view,
                "monitor.finished",
                json!({"id":id,"outcome":{"ok":true,"detail":"ready"}}),
            );
            // The watcher process can exit with its own status after reporting success.
            task["status"] = json!("failed");
        } else {
            task["status"] = json!("exited");
        }
        apply(&mut view, "monitor.changed", task);
        apply(
            &mut view,
            "input.accepted",
            json!({"submission_id":"wake","text":"internal wake instructions",
            "source":{"kind":"monitor","id":id,"intended_at":template.at}}),
        );
        assert_eq!(view.blocks().len(), 1);
        assert!(
            matches!(&view.blocks()[0].content, Content::Activity { title, .. } if title == "Stage recovery · Completed")
        );
    }
}
