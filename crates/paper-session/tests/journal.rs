use paper_core::{
    event::{Event, Outcome, Record},
    ids::SessionId,
};
use paper_session::Journal;

#[test]
fn fixture_round_trips_with_sequence_and_correlations() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(dir.path(), SessionId("ses_a".into())).unwrap();
    let fixture = include_str!("fixtures/m0.jsonl");
    for line in fixture.lines() {
        let expected: Record = serde_json::from_str(line).unwrap();
        let actual = journal
            .append(expected.turn_id.clone(), expected.event.clone())
            .unwrap();
        assert_eq!(actual.seq, expected.seq);
        let mut actual = serde_json::to_value(actual).unwrap();
        actual["at"] = serde_json::json!(expected.at);
        assert_eq!(
            actual,
            serde_json::from_str::<serde_json::Value>(line).unwrap()
        );
    }
    let all = journal.read_after(0).unwrap();
    assert_eq!(all.len(), 13);
    assert_eq!(all[5].turn_id, all[6].turn_id);
    match (&all[5].event, &all[6].event) {
        (Event::ToolStarted { call_id: a, .. }, Event::ToolCompleted { call_id: b, .. }) => {
            assert_eq!(a, b)
        }
        _ => panic!("missing tool exchange"),
    }
    let suffix = journal.read_after(11).unwrap();
    assert_eq!(suffix.iter().map(|r| r.seq).collect::<Vec<_>>(), [12, 13]);
    assert_eq!(suffix[0].turn_id, suffix[1].turn_id);
    assert!(
        matches!(&suffix[1].event, Event::TurnFailed(t) if t.interrupted && t.outcome == Outcome::Cancelled)
    );
    assert!(Journal::create(dir.path(), SessionId("ses_a".into())).is_err());
}
