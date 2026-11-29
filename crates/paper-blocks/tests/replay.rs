use paper_blocks::Transcript;
use paper_core::{
    event::{Event, Record, Status},
    rpc::Attached,
};
use paper_ui::sheet::{Content, Tone};

fn records(jsonl: &str) -> Vec<Record> {
    jsonl
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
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
    assert!(matches!(
        &blocks[2].content,
        Content::Disclosure { open: false, .. }
    ));
    assert!(
        matches!(&blocks[4].content, Content::Disclosure{open:true, tone:Tone::Error, text, ..} if text.contains("File changed"))
    );
    view.apply(events.last().unwrap()).unwrap();
    assert!(view.active.is_none());
    assert!(view.blocks()[5]
        .content
        .text()
        .contains("kept the original"));
    assert_eq!(view.blocks()[6].content.text(), "Provider disconnected");
}
