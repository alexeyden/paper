# M4 implementation handoff for Sol

Deliver the Linux MVP for cooperating Paper sessions. Two independent sessions in one repository can discover each other, see overlapping work, exchange a threaded message and keep working after both sheets detach. A parent can delegate a task to a child, receive its result once and finish its goal. All participants use the same local paperd socket. The product contract is in [specification §§10, 12 and 15](spec.md). The [roadmap](implementation-plan.md) budgets three full-time weeks.

| Target | Runnable checkpoint |
|---|---|
| Week 1 | Two real sessions discover each other. A send to a detached idle peer survives a daemon restart and produces one accepted turn. |
| Week 2 | A busy peer sees a reply at a tool boundary. A parent spawns a restricted child, subscribes to completion and receives the result. |
| Week 3 | Claims, mentions and the agent picker work in the sheet. Run the paired-session crash, contention and upgrade scenarios below. |

The first integration risk is busy delivery. Exercise it as soon as idle delivery works, before building the picker. The protocol details and numeric defaults identified as proposals below can be adjusted during implementation. Capture the choices in M4 validation notes.

## 1. Extend the catalog and land a two-root vertical slice

Start in paper-core with typed message, claim and wait IDs, a message envelope, peer summary, child policy and additive event variants. Include stable sender and recipient session IDs, summary, body, optional replyTo, origin kind and daemon timestamp. Keep spawn parentage separate from SessionMeta.provenance, which currently records a fork and sequence. Older journals must decode with root-session defaults.

In paper-session, add a transactional v5-to-v6 migration in catalog.rs and a peer-specific module alongside schedule.rs. Store messages by ID, ordered pending delivery by recipient, durable operation receipts by caller and operation key, and indexed projections for discovery. Add claims and wait subscriptions as their slices land. Keep authoritative queue rows independent of the rebuildable session projection. The M3 migration already uses v5 for failed schedules and startup catch-up. Exercise a populated v5 upgrade and repeated opens.

Expose agent.list and agent.send first through server.rs, then via the static tool definitions in paper-tools and Session::operation. Derive the sender from the calling session. Resolve names to IDs once, with ambiguity errors. Validate replyTo against the reverse conversation endpoints. Redact before persistence, duplicate comparison or publication. Return a stable message ID and disposition to the caller. Use the tool-start sequence for model operation retries and a client-generated operation ID for RPC retries after a lost response.

Use one SQLite transaction to accept a send, record its receipt and enqueue the recipient's work. Wake the dispatcher after commit. Keep the body once in durable message storage and queue a reference with a stable M3 input ID. Extend InputSource with message identity while preserving the existing Session and Schedule variants. The recipient actor owns journal acceptance. Sync the receipt of the message before acknowledging delivery in SQLite. On restart reconcile by message/input ID and journal sequence. A replayed operation must return its original result even if the five-second duplicate window has expired. Never await a recipient actor while holding the sender actor or catalog lock. Simultaneous A-to-B and B-to-A sends must make progress.

For discovery, project cwd, repo, parent, status, current tool, last activity and live claims. Update from durable session/tool transitions, clear finished tools on recovery, and page agent.list in stable order without opening a journal per peer. Support all five §12.1 filters together. Proposed repo identity is the canonical worktree root discovered from the session cwd, with a display name and a null value for non-repo directories. Test two checkouts with the same basename, a nested cwd and an ambiguous session name.

## 2. Deliver at the correct turn boundary

Today State::dispatch_inputs selects idle sessions, Session handles Command::Input, Worker::dispatch_round owns the in-flight tool batch, and History::apply rebuilds provider context. Extend all four paths. A busy worker cannot see a peer message by merely appending a transcript block.

| Recipient state | Actor and worker behavior |
|---|---|
| Idle | Admit the ordered input through the M3 submission path. Tie the received message and the new turn to the same ID. A durable acceptance suppresses a second wake after restart. |
| Busy | At a serial tool boundary, or after an in-flight parallel read group joins, ask the actor for pending peer messages. Sync delivery against the active turn and expose it to attached sheets there. Include peer context in the next provider request after all assistant tool calls have matching results. Keep tool result order intact. |
| Waiting on ask_user | Leave incoming messages queued. Preserve the question checkpoint. Resume the original round on resolution and drain at the next eligible boundary. |
| Completing, cancelled or archived | Serialize delivery against turn termination. If the turn ends before incorporating a queued message, route it through idle admission. Settle outstanding work on archive and reject new sends to archived targets with a visible disposition. |

Define a durable distinction between displaying a busy delivery and incorporating it in provider context. Reconcile a crash between the two so the next eligible turn can consume the message without creating a second card or repeating a dispatched mutation. Update turn.rs, history.rs, storage.rs and the transcript projection together. A message arriving in a final text-only response needs an idle wake if the worker has no further provider request. Test both sides of that race. Bound each drain so sustained peer traffic still allows tool progress. Preserve FIFO within each inbox and define the interaction with older queued schedule inputs.

Enforce §12.6 during acceptance. The hard limits are 100 queued messages per recipient, a five-second identical-message window per sender, and a 1 MB message cap. Define the byte unit and fields counted. The present RPC frame limit is 1 MiB and M3 pending text is limited to 128 KiB. Give the envelope sufficient bounded transport headroom for JSON escaping and use reference-sized queue entries. Verify a legal large body through send, delivery, journal replay and paged attach. Bound the excerpt supplied to the model according to the context window, retaining the full message for the user. Keep existing prompt and schedule limits.

Proposed throttle defaults are 30 accepted sends per sender per rolling minute and eight consecutive automated exchanges per conversation without new user input. Persist enough state that a restart cannot reset an active loop. Include sender, recipient, reply target and normalized content in duplicate matching. Return the original ID for a duplicate, and explicit dispositions for rate rejection, queue full and loop drop. Delivery receipts must never generate automatic replies. Use a fake clock and race the 100th and 101st sends, concurrent duplicates and reciprocal model-generated replies.

## 3. Spawn a child and subscribe to completion

Implement agent.spawn(prompt, model, cwd, optional tool subset) using Session::create and the existing provider selection path. Resolve relative cwd against the parent, validate the directory and model, then persist the child ID, parent, effective tool names and initial task ID. Reuse supported M3 models. A child gets its own journal, worker, cwd, usage and session lifecycle. Detaching or closing the parent's sheet must allow its child to finish.

Persist a spawn receipt with a reserved child ID before creating the journal. Complete initialization and submit the initial prompt under a stable ID. Recovery must finish a partially initialized spawn or report a terminal failure against the same receipt. Publish the child in discovery once it is attachable. Test crashes after reservation, journal creation and initial acceptance. A retry must return the same child and produce one initial task.

Filter Worker::request tool definitions and enforce the same effective subset at dispatch, including resumed question rounds and nested spawn. Limit descendants to the spawning session's grants. Cover a fabricated disallowed tool call from the fixture provider. Resolve parent/sibling messaging permissions in the daemon for both tool and RPC paths. Proposed default is sibling messaging off, with an explicit spawn-family setting to enable it. Preserve ordinary root-to-root messaging and child-to-parent replies. A fork starts without copying live subscriptions, inbox entries, claims or child ownership. Preserve effective tool restrictions across fork.

On the initial child task's terminal event, durably enqueue a bounded result message to its parent keyed by child ID and task turn ID. Include outcome, final text or failure summary, and finish time. Recover the terminal-to-enqueue gap from the journal. A follow-up chat in the child must not reissue the original spawn result. Use the receiving event as the visible completion card. Bind goal-driven delegations to the originating goal ID so a late result remains readable after its goal is completed, replaced or exhausted, without restarting that goal or bypassing its request budget.

Implement agent.wait as the one-shot notify_when_idle subscription. Return a subscription ID promptly. Observe the target's status and turn ID and register atomically with respect to completion. An already idle target returns an immediate notice. For an active or question-waiting turn, deliver one notice on terminal outcome or exit, even if the peer is busy again by delivery time. Include observed turn, finished_at and a one-line status. Use stable delivery keys across retry/restart. A parent that both spawned and waited for the same child should see the result and the satisfied wait with one autonomous wake. Keep pending completion obligations durable if the inbox is full, and settle them explicitly if the recipient archives.

## 4. Publish advisory file and directory claims

Add agent.claim and agent.release to the tool registry and §15 RPC surface. Store owner, canonical path, file/directory kind, mode, last activity and expiry. Resolve paths against session cwd using the same target as the filesystem tool. For a new file, resolve the nearest existing ancestor and normalize the suffix. Compare path components so a claim on src covers src/lib.rs while src-old remains independent. Include symlink aliases and directory ancestors in overlap tests.

Intercept fs.write and fs.edit before filesystem dispatch in turn.rs. Publish or refresh the owner's claim and return any peer overlaps to the acting session as a sequenced warning with owner and path. Let the write proceed. Check path-bearing tool calls and explicit path references in messages against live claims. Proposed message extension is an optional paths array, populated by file mentions or model arguments, resolved against the sender's cwd. Show conflicting owners to the message sender. Keep automatic and explicit claims discoverable via agent.list. Release by owner, expire after a configurable idle interval using the daemon clock, and discard archived owners and expired claims at restart. Proposed initial idle interval is 15 minutes. Test two concurrent edits, owner-only release, fake-clock expiry and an archive racing a claim.

## 5. Put discovery, messages and warnings on the sheet

Extend paper-blocks/transcript.rs with stable message and notice blocks keyed by durable identity. Show sender, summary, reply target and completion outcome. Keep large bodies collapsible and render the same content after reconnect. Extend paper-cli's interactive.rs, live.rs and composer.rs with /agents, an agent picker backed by filtered discovery, @agent completion and a reply action that carries the original message ID. Make the recipient visible before sending, preserve unsent drafts on picker cancel and disambiguate identical display names. Show current tool, parent and live claims in discovery. Reuse the existing snapshot-plus-deltas path for incoming messages and overlap warnings. Check the structured headless event stream as well as the sheet.

Use two attached PTYs to test messages arriving while typing, while answering a question, and during vmux resize with scrollback. Assert one card per message after delta replay, snapshot fallback and reconnect. Verify that opening the picker across many retired sessions does not hold their writers open.

## MVP acceptance and evidence

Run compiled paper and paperd with isolated XDG directories, an injected clock and the local scripted provider. Extend paper-daemon/tests/support beside m3.rs. Use separate assertions for journal identities, SQLite delivery state, provider requests and file markers.

1. Give a parent a budgeted goal. Spawn a child in the same repo with a restricted tool set. Observe each session through agent.list. Edit overlapping paths and verify that both the warning and the intended successful write are visible.
2. Send a threaded reply while the parent is in a tool round. Inspect the next provider request for stable tool ordering and a single peer message. Repeat with the parent waiting on a question. Detach both clients, finish the child and stop paperd after the result is queued. Restart twice, reattach and verify one child, one result, one satisfied wait and no duplicate side effect. Complete the goal and advance the clock past claim expiry.
3. Repeat discovery, send and reply with independent roots. Exercise the delivery/terminal race, lost RPC response, archive, fork, denied sibling send, queue overflow, loop throttling and one damaged inbox row alongside a healthy recipient. Verify schedules and question timeouts keep progressing.
4. Run cargo fmt --all -- --check, cargo build --locked --workspace --all-targets and cargo test --locked --workspace, plus the existing PTY/host replay checks. Record tested crash points, limit units, throttle/expiry defaults, busy-delivery semantics and any unverified live-host behavior in docs/m4-validation.md.
