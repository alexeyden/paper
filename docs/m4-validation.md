# M4 validation — cooperating Linux sessions

## Using the sheet and RPC

Open `/agents` in a sheet, or type `@agent:name` and press Tab to filter by name. Enter selects the stable recipient ID and leaves the composer open. Type the message and press Enter to send. Esc closes the picker with the draft intact. On a received message, select its block in the sheet and press **r** to address a threaded reply. File mentions in an addressed message supply the paths for claim checks.

The six local RPC methods are `agent.list`, `agent.send`, `agent.spawn`, `agent.wait`, `agent.claim` and `agent.release`. Each takes the calling `session_id`. RPC clients provide a stable `operation_id` for send, spawn and wait. Model calls use their journaled tool-start sequence. A threaded send uses parameters like these.

```json
{
  "session_id": "ses_sender",
  "operation_id": "review-reply-1",
  "to": "ses_recipient",
  "replyTo": "msg_original",
  "summary": "Review finished",
  "body": "The migration is ready.",
  "paths": ["src/catalog.rs"]
}
```

Discovery returns `agents` and a nullable `next` cursor. Pass the cursor as `after`. The default page size is 50 and the maximum is 100. Rows are ordered by stable session ID. The five filters can be combined. The `name` filter matches a substring. The `repo` filter takes the full worktree root, discovered from the canonical cwd and its nearest ancestor with a Git marker. `repoName` supplies the basename for display. Non-repository directories have a null repo.

## Delivery and recovery

The v6 migration retains v5 schedules, preferences and pending inputs. SQLite commits a send receipt, its redacted envelope and a reference-sized queue entry in one transaction. The recipient owns the journal write. Idle delivery uses a stable submission and turn ID derived from the message. Recovery checks durable acceptance before acknowledging the queue row.

Schedules, child tasks and peer messages share FIFO order per recipient. An older schedule stays ahead of a message during a busy turn. Between serial tools and after parallel reads join, the worker can display the head message as a synced `agent.received` event. After committing the tool round, it incorporates up to four messages before building the next request. Each synced `agent.incorporated` event records the excerpt used to rebuild provider history. A question leaves the inbox queued. A final text-only response leaves pending work for idle admission.

A crash after display and before incorporation leaves the displayed identity in the journal projection. The next eligible turn can admit that input while the sheet retains one card. After incorporation, the excerpt belongs to durable conversation history. The provider transport has no exactly-once request guarantee across a process crash.

Spawn reserves a child ID, persists its tool grants and publishes a synced journal before submitting its initial task. An omitted subset inherits the parent's grants. Sibling sends default to disabled and can be enabled with the spawn argument `siblings`. A fork retains its effective grants and starts with independent parentage, inbox, claims and subscriptions.

Wait subscriptions bind to the observed turn. A reserved initial task already has a stable turn ID. Completion notices carry the outcome, finish time and satisfied wait IDs. A parent waiting on its own delegated task can receive the result and wait in one delivery. An immediate idle notice is display-only. An inbox at capacity leaves completion obligations pending. Goal-bound results remain visible after their goal ends, and idle admission checks the originating goal before starting a worker.

## Limits and defaults

| Setting | Implemented behavior |
|---|---|
| Message size | 1,000,000 UTF-8 bytes across redacted summary, body and explicit path strings, with at most 100 paths. The send frame limit is 7 MiB to accommodate JSON escaping. Other RPC methods retain the 1 MiB frame limit. |
| Provider context | The excerpt uses one eighth of the configured context-window number as a byte budget, clamped to 64–8,192 bytes and clipped at a UTF-8 boundary. The full envelope is available in the journal, disclosure and paged log. |
| Inbox | At most 100 queued peer messages per recipient. |
| Duplicate and retry | Within five seconds the same sender, recipient, reply target, trimmed summary and body, and path list return the original message ID. A replay of the same operation returns its recorded disposition beyond the duplicate window. |
| Rate and loop | Up to 30 accepted sends per sender per rolling minute. A pair can make eight consecutive model sends before loop drop. The counters survive restart. A user prompt or answer resets the session's conversation counters. A user send resets its pair. |
| Claims | The default expiry is 900 seconds after publication or refresh. Set `PAPER_CLAIM_TTL_SECONDS` on paperd to choose 1–86,400 seconds. Component-wise comparisons cover directory descendants and canonical symlink aliases. Warnings identify the conflicting owner and path. |

## Verification evidence

The compiled-binary fixtures use isolated XDG directories and a loopback scripted provider. Clock-sensitive fixtures inject the daemon clock or pass explicit timestamps to the catalog. Assertions inspect journal identities, SQLite rows, provider request order, terminal rendering and filesystem side effects separately.

- Root messaging exercises reciprocal sends, a lost RPC response, a model send followed by a threaded reply during a shell tool, and arrival during a final text response. The next provider request preserves all tool-result IDs in order.
- An exact-limit message queued behind a question survives a daemon restart. Its bounded excerpt follows the resumed tool results. Paged attach and the structured CLI log reproduce the full body.
- A hard kill after a busy delivery card and two filesystem markers leaves one card, one subsequent idle admission and one copy of each marker. Separate restart fixtures reconstruct a reserved spawn, a published child journal, synced initial acceptance, a synced child terminal and a missing SQLite acknowledgement.
- A restricted child writes a claimed file and receives an overlap warning. The provider sees the child's granted tool and a fabricated shell call fails at dispatch. The parent's result carries the satisfied wait, and its goal-directed follow-up completes the goal. A separate fixture holds the result behind a parent question across two restarts.
- Discovery tests cover nested cwd, equal repository basenames, ambiguous names, combined filters, stable paging and 105 sessions with no peer journal descriptors held open. Claim tests cover aliases, component boundaries, owner-only release, clock expiry and an archive race.
- Catalog contention tests race duplicate sends and the final inbox slot, retain a wait obligation while full, and drop an automated exchange after repeated reopens. Upgrade tests reopen a populated v5 database twice. A damaged input row is settled while healthy peers and a scheduled reminder run.
- Two attached PTYs exercise recipient selection, picker cancellation, incoming delivery with a draft, question editing and resizing. The host replay uses Veter revision `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1`.

Release checks passed for `cargo fmt --all -- --check`, `cargo build --locked --workspace --all-targets`, `cargo test --locked --workspace` and `sh tools/test-veter-replay.sh /path/to/veter`. The build and tests used a target directory under `/tmp`. The workspace suite passed 76 tests, including 50 daemon integration tests. All six pinned Veter replay checks passed.

A separate run launched real Veter and vmux on an isolated 1,400 × 900 Xvfb display. Two Paper sheets attached to independent sessions after each pane accumulated 140 lines of shell scrollback. One sheet held an unsent draft while a peer message arrived during pane zoom, window resize and pane restore. The rendered screen showed both the message and the original draft. The recipient journal contained one receive event and one accepted input. Physical GPU/display behavior and the production provider remain unverified.

## M4 review regressions

- Spawn accepts canonical tool names and DeepSeek wire aliases. The fixture requests both spellings of one grant, checks the exact advertised tool set, and exercises unknown names and an ungranted alias on a nested spawn. Child provider requests include the remaining round count and prompt for a final report on the last round.
- Repeated active waits by one caller on the same peer turn return one subscription ID. Each operation key retains its own receipt after restart. The tool tells the caller to end its turn so completion can wake it. Tests distinguish subsequent turns and independent callers, and cover duplicate subscriptions from older catalogs.
- Dispatch handles each completion notice in its own transaction. A restart fixture mixes a healthy notice with malformed JSON, a mismatched recipient, an invalid queue ID, and a non-text envelope. Two reopens leave four failed notices, one healthy queued input, and one message envelope.
