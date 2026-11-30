# M3 implementation handoff for Sol

Deliver a session that can do useful work with every CLI detached. A user schedules a repository check, closes Paper, and returns to a checklist and a question about a failed check. Restarting paperd across the firing or while the question is waiting must preserve the work. The user can answer from either of two attached sheets and see the same outcome in both.

The [roadmap](implementation-plan.md) budgets three full-time weeks. Aim for a real one-shot firing through the M2 session path in week one, then a question that survives restart in week two. Integrate monitors, goals and the complete tool surface against those working paths. Re-estimate after the restartable question demo, where the current worker’s in-memory provider round needs its largest change. Product behavior follows [specification §§9–13](spec.md). Suggested schemas and defaults below are implementation decisions to pin with tests.

## 1. Deliver one durable input to the existing turn loop

Start with a one-shot prompt and a fake clock. The first runnable slice should cross SQLite, the journal and the provider fixture through the real daemon. Use paper-daemon/session.rs for serialized admission, storage.rs for recovery, and the existing durable submission ID for idempotency. Keep scheduling in a daemon service that can activate a retired session. A future firing should consume neither a Tokio task nor an open journal per sleeping session.

| Owner | Change |
|---|---|
| paper-core | Define schedule, input, question, goal and monitor IDs and versioned payloads. Extend events and status with waiting. Preserve M0–M2 journal decoding |
| paper-session | Migrate SQLite schema v3 transactionally. Add schedules and pending inputs with a unique occurrence key, a due-time index and per-session queue order. Expose short transaction methods |
| paper-daemon | Add a scheduler and input dispatcher. Route prompts through the same admission, journal barriers and provider loop used by session.prompt |
| paper-tools | Extend the static registry with typed schemas and execution class. Keep filesystem, HTTP and process I/O here. Route operations that modify session state to the daemon actor |
| paper-blocks and paper-cli | Project events for schedules, questions, todos, monitors and goals. Use the existing paged snapshot, sequenced deltas and reconnect path |

Store schedule ownership, trigger, timezone, catch-up choice, payload and next due instant. In one SQLite transaction, insert a queued input identified by schedule ID and intended occurrence, then advance cron or consume the one-shot. Persist the payload in the queue so removal of a one-shot cannot erase delivery information. Dispatch outside the transaction. Use the durable input ID as the M2 submission ID; mark delivery acknowledged only after the corresponding journal acceptance is synced. If paperd dies between the stores, reconcile by that ID before retrying. Make schedule creation by a model tool idempotent across its own SQLite/journal boundary using the originating session and tool-start sequence. Include source and intended time in replay so a scheduled prompt is distinguishable from a user prompt.

Queue accepted work in order while its session is busy or waiting on a question. Drain when eligible. On archive, disable future schedules and settle queued inputs without starting a new turn; serialize archive with admission. Fork the transcript at the requested sequence and leave the original session owning its schedules, queue, open questions and live processes. Preserve M2’s unknown-outcome rule for a tool interrupted after dispatch.

**Check.** Crash after inserting the firing, after journal acceptance, and before marking delivery acknowledged. Restart twice at each point. Count accepted prompts, turn IDs and shell markers. Each occurrence has one accepted turn; recovery may mark an interrupted turn, and must never silently repeat an external effect. Verify a busy session later consumes its queued input and that listing schedules does not activate dormant sessions.

## 2. Add cron, catch-up and self-paced wakes

Implement schedule.create, schedule.list, schedule.delete and schedule.wake plus §15 schedule RPCs. Use the same validation and transaction methods from the model tools and the sheet’s /cron command. Use flat schemas with an explicit trigger kind and validate the fields for cron versus one-shot in Rust. Enforce 50 active schedules per session inside the creation transaction. List IDs, prompt, timezone, next firing and catch-up choice. Make deletion by ID session-scoped and define a transactionally committed firing as already queued when deletion races it.

Use five calendar fields and minute resolution. Resolve the local timezone at creation and persist its identifier, with a per-schedule override. Store due instants in UTC. Proposed clock policy: skip nonexistent local minutes during the spring transition and fire once per matching wall-clock minute during the autumn repeat. Give the unique occurrence key the same semantics. Separate wall-clock computation from the wake timer. Recheck due work after clock jumps and signal the scheduler when a new earlier deadline is inserted. Use a bounded scan so a burst of due sessions cannot starve interactive requests.

At startup, skip missed occurrences by default. With catch_up enabled, enqueue at most one missed occurrence per schedule and compute the next future deadline. Consume expired one-shots according to the same policy. Keep already-queued inputs even when catch_up is false. Use schedule.wake for one pending self-paced wake per goal, replacing its prior deadline idempotently.

**Check.** With an injected clock, cover ordinary cron, both DST transitions, backward and forward jumps, a week of downtime, and the difference between a missed firing and one already committed. Race creation of schedules 50 and 51, deletion against firing, and a nearer wake against an already sleeping scheduler. Inspect actual RPC results and journal events.

## 3. Complete the file and web tools

Extend paper-tools definitions and dispatch. Keep the existing structured result envelope and schema sanitizer. Define timeouts, result-count and byte caps in one place per tool and return truncation explicitly. Preserve the daemon’s configured shell PATH and credential redaction. For read-only batches, bound concurrency, correlate results to tool-start sequences and emit the provider’s results in call order. Treat every mutation or session-state change as a barrier: a read after an edit in one provider round must see the edited file.

| Tool | Contract and acceptance check |
|---|---|
| fs.list | Resolve path against session cwd, return sorted names and entry kinds. Exercise empty directories, unreadable entries and a capped listing |
| fs.glob | Accept pattern and optional base path. Walk incrementally with cancellation, deterministic ordering and an explicit symlink policy. Test nested matches and a directory symlink cycle |
| fs.grep | Return path, line number and bounded matching text. Document literal or regex semantics in the schema; if regex is supported, report invalid expressions as tool errors. Test binary files and a very long line |
| web.fetch | Stream HTTP(S) responses with timeout, redirect and decoded-byte limits. Extract readable Markdown, title and final source URL. Test redirects, unsupported content, non-success status and oversized chunked responses with a local server |
| web.search | Put provider selection and credential lookup in daemon configuration. Deliver one selectable backend end to end first; Brave is the proposed first backend. Normalize title, snippet and source URL. Test missing credentials, throttling and malformed responses without live keys |

**Check.** Drive these tools through a mocked provider round with two reads, an edit and a final read. Verify overlap only for independent reads, stable correlations under reversed completion order, and cancellation while walking files or reading a response. Inspect the second provider request and the replayed tool cards.

## 4. Persist todos and suspend a turn for a question

Implement todo.write, todo.update and todo.list with stable item IDs and validated statuses. Journal updates through the owning actor before acknowledging them. Render one current checklist per session, updating the existing block on deltas. Make replay from an M2 snapshot plus a live update equivalent to straight journal replay.

Implement ask_user for 1–3 questions, supporting single choice, multi-select and free text. Journal the question ID, tool-start sequence, choices, optional absolute deadline and enough **redacted continuation state** to complete the interrupted provider round. Today turn.rs assembles that round on the worker stack, and storage.rs marks open turns interrupted on startup. Introduce an explicit durable waiting state into both paths. Before publishing the question, checkpoint the assistant’s ordered calls, completed results and remaining undispatched calls. Suspend at the question barrier. Allow the idle session actor to retire once its waiting state is durable.

Use session.answer(session, question_id, answers) for both user interfaces and test clients. Validate all answers before consuming the question. Route submitted answers, timeout and cancellation through one actor transition. Accept a matching retry idempotently, reject a conflicting second answer, and report the winning resolution to all attached clients. A timeout produces an explicit timed-out tool result. Sync the resolution before waking the worker. Complete the original call, commit the round and continue the original turn with its remaining step allowance. Preserve committed earlier tool results. If recovery finds a dispatched mutation without a result, apply M2 interruption semantics. Avoid re-running earlier calls while rebuilding the continuation.

Render the card on the M1 sheet when attached, or on next attach when detached. Preserve a draft typed into the normal composer. For headless use, expose waiting and the question ID in stream JSON; another attached client can answer. Make cancel and archive settle the question, release the wait and reject stale answers. A fork of a waiting session shows the historical question and starts independently.

**Check.** Make a single provider response request a file edit, a question, and another tool. Detach all clients, restart paperd, attach two clients and race their answers. Inspect the next provider request for one correctly paired answer, one earlier edit and ordered remaining results. Repeat with a timeout while paperd is down and a crash after answer persistence but before provider continuation.

## 5. Supervise named monitors

Implement shell.monitor with start, list and cancel actions usable by both the model and the sheet. Return a stable monitor ID promptly so the initiating turn can finish. Support a local command or WebSocket source per §13.3. Reuse shell.run’s process group, environment filtering and cancellation. Give the daemon supervisor ownership across client detach and worker completion. Reap children on cancellation and graceful shutdown. Record interruption on daemon loss; reconcile recorded monitor state before accepting new work and never signal a PID based only on a pre-crash record.

Drain stdout and stderr concurrently. Bound each line, retained bytes per monitor and queued UI updates. Coalesce sequenced output batches; after the retention cap, continue draining with a truncation notice and counters. Cap journaled output as well as in-memory output so a days-long monitor cannot grow the transcript indefinitely. Apply capped backoff to configured retries or WebSocket reconnects. Make explicit cancellation terminal even during backoff. Show running, exited, failed, interrupted and cancelled states and expose cancellation by monitor ID. Let the supervisor persist events without pinning an unrelated session actor forever.

**Check.** Use a noisy command with a child process, a line without a newline, and a loopback WebSocket that repeatedly disconnects. Detach, reattach, cancel during backoff, then kill and restart the daemon. Assert bounded buffers and journal growth, correct terminal status, and responsive prompting and cancellation in another session.

## 6. Enforce goals and token budgets at admission

Expose session.info and session.goal for reading, setting and clearing a goal and optional token budget. Add /goal and a visible state for active, completed, cleared and budget-exhausted goals. Give each new goal an identity; associate its self-wakes and usage with that identity. Persist goal changes and usage through the session actor. Restore them from the journal independently of context compaction. Include current goal and remaining budget when building context for a goal-driven turn.

Check eligibility before accepting a goal wake and before issuing another provider request, including additional tool rounds and summaries. Account for provider-reported usage once per request, including compaction calls; a cumulative usage update must not double-charge the goal. If exact usage is missing after interruption, persist a labeled conservative estimate. An already-streaming response may exceed the remaining budget unless the provider enforces an output limit. Report that overrun and suppress subsequent autonomous requests. Completing, clearing or exhausting a goal invalidates its pending wakes, including any already queued. Independent reminders and explicit user prompts remain usable. M4 can submit peer messages and child completions through the same admission boundary.

**Check.** Use tiny budgets and a scripted provider. Exercise exact exhaustion, one-response overrun, a summary request, missing usage on interruption and a stale wake after goal replacement. Restart and verify stable accounting, no further autonomous request for a terminal goal, and a successful explicit user prompt.

## Release acceptance

Run a complete scenario with real paper and paperd binaries, isolated XDG directories, a controllable clock and a local provider fixture. Schedule a repository check, detach, restart at a firing boundary and inspect the accepted turn. Have the turn update a todo, start a monitor and ask a question. Restart while waiting, answer from a newly attached sheet, then verify the result and goal usage after another reconnect. Count journal records, provider requests and filesystem side effects separately. Kill a noisy monitor while a second session is working. Confirm archive and fork never duplicate the background work.

Run the locked workspace suite, all-targets build, formatting and existing PTY/host replay. Include upgrades from a populated v3 database, the M2 damaged-projection repair, actor retirement, two-reader replay and the vmux maximize-with-scrollback case. Record clock policies, tested crash points, chosen search backend and monitor limits in M3 validation notes. The deliverable for M4 is a durable, deduplicated input API that wakes a session and records whether the input was queued, accepted or settled.
