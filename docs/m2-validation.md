# M2 durability and validation

Paper holds an exclusive OS lock on the XDG state directory. Each activated session has one journal writer. The SQLite catalog stores session metadata and sparse byte offsets. Paper verifies the indexed journal prefix with BLAKE3 before reusing the catalog watermark and replays the suffix. It rebuilds an affected projection when the indexed prefix has changed. View preferences are keyed by session and block sequence in a separate table. They survive a projection rebuild.

## Crash behavior

- Paper synchronizes prompt acceptance, tool starts and results, round commits, terminal outcomes, and archive changes before acknowledging the corresponding operation. A synchronized start authorizes tool dispatch. A synchronized result supplies the observation used for subsequent rounds.
- Text and reasoning are appended as they stream. A process crash can lose provider data still in memory and an incomplete final line. The next daemon sets the incomplete bytes aside and repairs the suffix. Power loss can also discard unsynchronized writes since the last barrier. A journal barrier synchronizes earlier writes as well.
- Startup records one interrupted outcome for an accepted prompt or open turn. Startup leaves unfinished tools with outcome unknown and waits for new input. An external process that survived daemon death can still finish. An outcome stays unknown until there is an observation in the journal.
- Forks publish a synchronized copy of the selected prefix with a new session ID. A fork through a running turn gets its own interrupted outcome. Archived sessions stay readable and reopen on explicit resume.

## Replay protocol

Paged attach captures the baseline watermark and reader generation in one session operation. A client applies replay pages through that watermark and acknowledges readiness before live batches arrive. Each batch carries sequence coverage. The journal serves as the backlog, and a coalesced wake signal tells the connection to read again. A stalled socket cannot hold up journal commits. If the socket times out, the client reconnects at its last applied sequence with its cursor token. A rebuilt journal invalidates that token and causes a fresh baseline. The legacy attach shape remains available for histories that fit in one frame.

After the last reader disconnects or detaches, the daemon closes the idle journal writer. A live attachment or active turn keeps its session task available. Startup rebuilds unreadable per-session catalog entries from the journal and preserves their view preferences.

A local Ctrl+C in JSON output produces a terminal record with `source: "client"` and `daemon_outcome: null`. The `cancellation` field reports whether the daemon acknowledged the request, declined it, or left it unconfirmed.

The ordinary replay page budget is 256 KiB. Larger individual records travel alone. Newly written journal records are limited to 8 MiB. Legacy records beyond 30 MiB produce a compatibility error identifying the affected journal and offset.

## Acceptance coverage

- Imported the checked-in M0 fixture byte-for-byte across two startups and reopened it for append. Covered missing database creation, schema 1 and 2 upgrades, preservation of view preferences, invalid versions and sequence gaps, a damaged interior, a truncated suffix, and an indexed prefix replaced with the same byte length.
- Exercised recovery after prompt acceptance, before tool dispatch, after a tool result, and after the idle record but before the terminal record using journal fixtures. Killed the real daemon after a shell command wrote a marker and before Paper recorded the result. Restart preserved the partial transcript and marked the tool outcome unknown. Retrying the same submission returned the original turn ID. The marker was written once.
- Compared complete DeepSeek-compatible requests for continuous and restarted multi-round history. The fixture includes reasoning, a reused tool-call ID, malformed arguments, and recorded tool results. A tiny context window exercised compaction, memory reconstruction after restart, retention of a recent tool exchange, and forks before and after the summary record.
- Replayed a journal over 36 MiB through the compiled CLI. Stalled one subscriber while another cancelled a turn and verified the resumed sequence against the journal. Ran concurrent daemon starts and verified that a second runtime socket could not open the same state root.
- Ran two Paper sheets in real Veter and vmux against isolated XDG directories. Verified a disclosure toggle, pane maximize and restore with populated scrollback, and detach from both panes. After restarting paperd, reattached to the same transcript and submitted a follow-up. The loopback provider received the prior history and the new prompt.
