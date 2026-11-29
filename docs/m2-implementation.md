# M2 implementation handoff for Sol

Deliver one durable Linux workflow. Start a turn, close the sheet, and attach from a second terminal while the daemon keeps working. Restart paperd, resume the same conversation, then fork it at an earlier event. The original and fork must continue independently. If the daemon died during a shell command, the transcript must say what Paper observed and leave the decision to run it again to the user.

The [roadmap](implementation-plan.md) budgets 2–3 full-time weeks. Implement the slices in order. Aim to demonstrate restart and a history-aware follow-up by the end of week one, then two-reader attach and fork. Re-estimate after the crash and large-transcript tests, before committing to the CLI and compaction release date. The [specification](spec.md) §§9, 11, 15 and 16 defines the product contract.

## 1. Reopen an existing journal and rebuild discovery

Today paper-session can create and append a v1 JSONL journal. It cannot reopen one for writing. Its suffix reader parses from byte zero, and the session registry in paperd is process-local. Start by making an existing M0/M1 transcript show up in a newly started daemon without modifying the original records.

| Owner | Proposed change |
|---|---|
| paper-core | Add shared session metadata, archive and interruption outcomes, lookup and cursor types. Keep existing v1 fixtures readable |
| paper-session | Extend journal.rs with validated open-for-append and bounded range reads. Add catalog.rs for SQLite migrations, session listing and indexing |
| paper-daemon | Acquire exclusive ownership of the state directory before recovery. Discover journals, reconcile the catalog, and activate session tasks on demand |
| paper-cli | Split handshake, create, resolve and attach in client.rs. Bare paper and paper -p still create a session by default |

Use the §11.5 XDG layout. Add SQLite to paper-session, with versioned migrations and a sessions table keyed by session ID. Store cwd, model, provider, name, lifecycle state, timestamps, indexed sequence and indexed byte offset. Index common listing fields. Keep sparse sequence-to-offset checkpoints for bounded replay. Derive meta.json by atomic replacement from journal metadata. Use a separate SQLite table for view preferences keyed by session and stable block ID. These preferences survive an index rebuild. Later milestones add their own schedule and inbox migrations.

Validate session ID, record version and contiguous sequence on import. On a crash-truncated final line, retain the truncated bytes for diagnosis and repair only that suffix before appending. Treat malformed newline-terminated records, gaps and unknown versions as per-session errors. Surface the affected ID and offset while allowing healthy sessions to start. Import legacy sessions without metadata using session.created, timestamps and a deterministic display name. Accept an explicit name at creation. Resolve exact ID first, then an unambiguous name; return candidate IDs on ambiguity.

Append journal records before advancing SQLite’s watermark. Commit metadata, index offsets and the watermark in one SQLite transaction. A restart replays from the last verified offset or rebuilds the affected projection if the offset no longer matches the journal. Keep one writer per session, including simultaneous resume requests. Use an OS-held lock so concurrent starts, including daemons using different runtime sockets for the same state root, cannot both write. A stale socket may be reclaimed after establishing exclusive ownership and checking that the endpoint has no live owner.

**Check.** Start from a copy of the checked-in M0 fixture, list it, reopen it and append the next sequence. Repeat import twice. Exercise a missing database, a schema upgrade, a partial tail, damaged interior data, a stale socket and simultaneous starts. Verify archived metadata is rebuildable and healthy journals remain byte-identical through import.

## 2. Recover a turn without repeating its effects

Separate conversation history from the running worker in paper-daemon/session.rs and turn.rs. The current worker constructs provider messages in memory, including assistant rounds, reasoning and tool-call/result pairs. A sheet block is a presentation object. Reconstructing provider requests requires the round boundaries and ordered calls that produced those blocks.

For newly written sessions, persist a versioned, redacted round-commit record containing the normalized history or references sufficient to rebuild it. Identify each tool invocation by its start sequence as well as its provider call ID; IDs can recur in later rounds. Use one history builder for continuous operation and resume. Keep provider wire structs out of paper-session. For legacy logs, rebuild complete exchanges conservatively. When a boundary or result is unknowable, keep the visible transcript and supply a factual interruption note in the next model context. Never invent a successful result. Teach the transcript reducer to consume new metadata records and advance its sequence even when they create no leaf.

Define durable barriers explicitly. Sync the tool-start record before dispatching a side effect, record its result before the next round, and commit the terminal outcome before reporting completion. Coalesce ordinary text writes between barriers. Document what can be lost in a process crash versus power loss. On startup, reconcile any accepted prompt or open turn missing a terminal outcome, including a crash between idle status and turn.completed. Append one interrupted outcome; a second restart must add none. Show an unfinished tool as “outcome unknown”, even if an edited file exists. Resume returns the session to a promptable state and waits for explicit new input. Closing an active session cancels and settles its worker before persisting archive status.

**Check.** With a local provider fixture, compare the next outgoing normalized request before and after a restart for a completed multi-round turn. Include reused call IDs, reasoning and malformed arguments. Inject failure before dispatch, after a shell command writes a marker, after its result is journaled, and before the terminal record. Restart twice. Verify that the marker is never written twice, partial output remains visible, and interrupted turns are identifiable in logs and the sheet.

## 3. Attach two readers without losing or duplicating events

Retain the M0 session task’s serialized attach boundary. Today the daemon reads the entire requested suffix into one response and disconnects a lagging subscriber. The M1 reducer starts at zero and checks every sequence. Changing only the daemon to return the last few events would break reattach.

Use a negotiated attach format. Register the reader and capture an immutable high watermark H in the same session operation. Return metadata, active turn ID, view preferences and replay bounds. Transfer records through H in byte-bounded pages; for a reconnect with a validated local cursor, begin at cursor + 1. For a cold client, replay from the beginning in pages or seed a versioned projection checkpoint with its covered sequence. A checkpoint must include unfinished passages and tool identities. Reuse Transcript::apply for the remaining records. Send live events above H only after the reader has applied the baseline. Keep the old attach shape for small histories with compatible clients or return an explicit protocol-version error.

Use a bounded subscription queue and stream generation per reader. On lag, invalidate that generation, discard stale queued notifications and initiate a fresh snapshot at a new watermark. Give the reset signal a path that works when the data queue is full. A writer blocked on the socket must never stall journal commits. Keep memory bounded while replaying a journal larger than the 32 MiB RPC frame limit. Batch contiguous deltas with sequence coverage preserved. Bound individual newly written records and define chunked transfer or a clear compatibility error for an oversized legacy record.

Persist collapse changes as individual preference updates through paperd. Two clients changing different blocks must not overwrite each other’s choices. Preserve the local reading anchor and draft on reconnect. Reconcile an unacknowledged prompt by a client-generated submission ID saved with its accepted event. A retry with that same ID returns the original turn ID. Give the CLI an explicit unknown-acceptance state until reconciliation succeeds.

**Check.** Attach during a tool call, drop the connection before prompt acknowledgement, reconnect twice and verify one accepted prompt. Stall one of two clients during replay and during live streaming. Compare both recovered projections and terminal sequence against straight journal replay. Verify bounded queue/page sizes, responsive cancellation from the fast reader, and stable disclosure IDs after reconnect.

## 4. Fork a point in time and compact context

Implement session.fork(source_id, through_seq). Capture an immutable prefix of the source even if a worker is appending. Build the fork in a staging directory, assign a fresh session ID, rewrite session identity in copied records and preserve original sequence order. Record source ID and fork sequence in durable provenance metadata. Publish by atomic rename and register in SQLite afterward. Recovery must discover a published fork if catalog insertion was interrupted. Ignore incomplete staging directories. A fork at a mid-turn boundary gets the copied partial transcript and an interrupted outcome scoped to the fork. It starts with its own cwd/model metadata, independent memory and no running worker. Reject out-of-range sequences with the valid range.

Implement context compaction against the model’s configured window and the spec’s default 70% threshold. Count instructions, tools and history for the next request, using provider usage to calibrate a model-aware estimate where exact counts are unavailable. At a complete exchange boundary, summarize an older prefix with tools disabled, retain recent exchanges intact, and persist a redacted summary with model, version and covered sequence. Commit it before using it in a new request. Derive memory.md by atomic replacement from the committed summary. Keep the original journal available for display and forks. A summary is eligible only when its entire covered range is in the selected history. If summarization fails, keep the previous memory and history valid; surface a clear error if the request cannot fit the window.

**Check.** Force compaction using a tiny configured window and a mocked summarizer. Compare requests across restart, including the recent tool exchange. Fork before and after the summary boundary and in the middle of a tool call. Prompt the fork and original independently. Verify their histories, memory files, open-tool state and future appends remain isolated.

## 5. Expose operations through the CLI and sheet

| Entry point | Required behavior |
|---|---|
| paper ls, paper attach ID-or-name, /resume | List active and stored sessions, select by ID or name, attach to the same live task or load stored state. The picker shows cwd, model, status and last activity |
| paper logs ID-or-name | Print sequenced transcript output without VGE. Support a bounded tail and follow through the replay/live boundary |
| paper kill ID-or-name | Cancel active work, settle tools and archive the session. Keep its transcript readable. Proposed policy: explicit resume reopens an archived session |
| paper fork ID --at SEQ | Create an independent fork and print its ID. This is the proposed CLI spelling for the specified RPC |
| paper -p PROMPT --resume ID | Start one new turn against restored history. Retain M0 stdout, cancellation and exit codes. An already busy session returns a structured busy error |
| --output-format text, json, stream-json | Text stays compatible. JSON emits one terminal result with session/turn IDs, outcome, text and usage. Stream-JSON emits one record per line with a terminal record. Send diagnostics to stderr |
| --cwd, --model, --provider | Apply validated selections at creation. For resume, inherit stored settings and reject conflicting overrides explicitly. M2 supports the implemented DeepSeek adapter |
| paper daemon start, stop, status | Start the installed sibling paperd, wait for a bounded handshake, report live state, and stop gracefully. Foreground paperd remains supported. Stop targets the verified owner of the local socket |

Implement list, resume, fork, close and explicit detach RPCs in server.rs. Detach unsubscribes only that reader. Separate loading a stored session from starting a turn so attaching or listing can never trigger provider work. Distinguish a missing session, ambiguous name, unsupported provider, storage corruption and a daemon connection error in both output modes. Keep /new, /quit, clipboard, pane resize and headless startup interruption in the regression suite.

**Check.** In isolated XDG directories run the actual binaries through daemon start, two concurrent starts, ls, attach, logs, resume, fork, kill, status and stop. Parse both JSON formats in a test process. Verify piping output sends no VGE bytes, log following terminates or detaches cleanly, and a graceful daemon stop leaves the next start able to recover.

## Release acceptance

Use one real paperd, two compiled clients, a temporary repository, and a local provider fixture. Start a multi-round edit from one client, detach, attach the other, and verify the file and transcript. Interrupt paperd at the shell-result boundary and restart with the same state directory. Resume, inspect the unknown outcome, issue a new prompt, compact the session and fork it. Compare the resulting journals, sheet projections and model requests. Run the sequence against a directory created by M0/M1 as well as one created by M2.

Run formatting, the locked all-targets build, workspace tests and the existing Veter host replay. Manually attach in two vmux panes, change a disclosure, maximize and restore with scrollback, detach both clients, then resume after restarting paperd. Record which crash points, migration versions and replay sizes were exercised. M3 can build its durable wake queue once session activation, accepted-input identity and restart reconciliation pass these checks.
