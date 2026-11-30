# Paper implementation plan

Paper’s first working release should let a user start a job, close the terminal, and return to a sheet that shows exactly what happened. The proposed MVP adds a second session working in the same repository, so users can exercise the reason to choose Paper early. Build both experiences on the daemon-owned event stream from the first headless turn. Product scope and terminology follow the [Draft 0.1 specification](spec.md).

## Delivery sequence

The estimates in §20 assume full-time work. M0 through M4 sum to 12–14.5 weeks of implementation. Use the spec’s 14–18 week MVP window to include integration and hands-on use. For the full Linux release, budget 5–6 months including provider validation, packaging, and fixes. These are planning ranges. Re-estimate after the first real VGE session and the first crash-recovery test.

| Milestone | Effort | Prerequisite | Demonstrable outcome |
|---|---|---|---|
| M0 Walking skeleton | 1–1.5 weeks | Rust workspace and provider fixtures | Headless DeepSeek turn edits a temporary repository through the daemon |
| M1 Sheet | 3–4 weeks | M0 event and turn contracts | User follows a streaming tool turn in Veter and can scroll back and cancel |
| M2 Durable sessions | 2–3 weeks | M0 journal and socket | Two clients detach and reconnect to the same recoverable session |
| M3 Tools and scheduling | 3 weeks | M2 durable inputs and wakeups | An unattended session wakes, runs a tool and waits for a user answer |
| M4 Agents and messaging | 3 weeks | M2 replay and M3 wakeups | Parent and child coordinate changes, exchange results and finish a goal |
| M5 Providers | 2–3 weeks | M0 provider contract and M2 replayable history | Users can select DeepSeek or GPT with an explicit auth and cost policy |
| M6 Release | 3–4 weeks | Integrated M0–M5 | A clean Linux installation passes the full workflow and upgrade tests |

M1 can use recorded M0 events while M2 develops against a headless client. Start the OpenAI eligibility check in M0, since external access can take longer than the adapter implementation. With one implementer, keep the numbered order and use these seams to test each milestone independently.

## M0 Walking skeleton

Use the [M0 code-level implementation handoff](m0-implementation.md) for crate interfaces, build order and executable acceptance checks.

1. Establish the eight-crate Cargo workspace from §7, the two binaries, and Linux CI for build, formatting and tests. Check attribution before copying Veter helpers.
2. In paper-core, define session, turn and tool-call IDs, sequenced events, config and structured errors. Implement a single writer per session in paper-session. Give tests a temporary state directory. Seed a transcript fixture with a prompt, text, tool call, result, usage and completion.
3. Implement the owner-only local socket, initialize handshake, session creation, prompt and event subscription in paperd. Drive these from paper -p. First run a scripted provider end to end, then add DeepSeek streaming, schema sanitization and tool-call argument assembly.
4. Implement read, atomic write, unique exact edit and bounded foreground shell. Resolve paths against the session cwd. Serialize mutations, propagate cancellation, preserve interrupted text, and enforce the 50-step default. Load credentials outside the transcript and redact diagnostic output.

**Exit test.** Run the CLI in a temporary repository, have the fixture provider read and edit a file and run a check, and compare the file, transcript and CLI result. Repeat with a cancelled shell and malformed tool arguments. Smoke-test a real DeepSeek turn with an explicitly configured account. Retain the fixture path for credential-free CI.

## M1 Interactive sheet

Use the [M1 code-level implementation handoff](m1-implementation.md) for the renderer, transcript projection, CLI integration and PTY acceptance checks.

Build paper-ui first against the transcript fixture. Implement a Veter probe, clipped sheet, paper style, Markdown layout and Unicode cell measurement. Establish wrapping, code plates, tables and image upload before optimizing streaming. Keep harness-specific projection in paper-blocks and input dispatch in paper-cli. Check the §7 dependency boundaries in CI and pin the compatible VGE protocol revision.

Add stable block IDs, lazy layout, collapsible tool results, error expansion, reader anchors and sticky-bottom scrolling. Batch updates to the active block at 30–60 Hz. Wire the composer, history, multiline entry, keyboard and mouse navigation, cancellation, themes and OSC 52 block/code copy. Bind pickers, slash commands and completions as their daemon operations land.

**Exit test.** Replay a fixture on a PTY with the VGE probe answered. Scroll above a streaming reply, resize, collapse a preceding tool result, and verify the same text stays anchored. Check representative VGE command goldens, wide glyph boundaries, cleanup on exit and a live prompt in Veter.

## M2 Durable sessions

Use the [M2 code-level implementation handoff](m2-implementation.md) for journal recovery, bounded attach, fork semantics and the release acceptance scenario.

Implement session listing, attach/detach, resume, fork at a sequence, close/archive and daemon lifecycle commands. Finish headless text, JSON and stream-JSON output and model/provider/cwd selection. Build snapshot plus delta attach around one sequence watermark. Bound subscriber queues and resnapshot lagging clients. Persist UI collapse preferences separately from model history.

Use JSONL for conversation history and SQLite for discovery, indexes and durable work. Track the last indexed sequence and replay the journal suffix after a crash. Define handling for a partial trailing record and surface earlier corruption. Mark incomplete turns interrupted on startup. Preserve tool-call identity and surface ambiguous side effects after a crash for user inspection. Add versioned migrations and fixtures from the first persisted format.

Introduce model-aware token accounting and compaction at the configurable threshold (default 70%). Persist the summary, covered sequence range and memory file. Preserve recent tool call/result pairs. A fork gets independent subsequent history and a summary valid at its fork point.

**Exit test.** Disconnect during a turn, attach two readers, stall one, kill the daemon during indexing and restart. Compare recovered history against committed events by sequence. Verify bounded queues, independent fork histories and that recovery never silently repeats a shell command.

## M3 Tools and scheduling

Use the [M3 code-level implementation handoff](m3-implementation.md) for durable input delivery, restartable questions, monitor supervision and goal budgets.

Complete the static file registry, parallel safe reads, structured tool failures, configurable web search and capped Markdown fetch. Add named shell monitors with bounded line/output storage, backoff and cancellation. Record monitor interruption on daemon loss. Persist todos and pending questions, with multiple-choice, multi-select, free text and timeout handling across detach. Wire tool cards and the question modal to those events.

Build a durable input queue shared by schedules and later peer messages. Key each firing by schedule and intended time. Commit the firing and queued input in one SQLite transaction, consuming a one-shot in that transaction. Link the input ID to its session event so recovery can reconcile delivery. Add five-field cron, timezone overrides, the 50-schedule limit, list/delete and self-paced wakeups. Implement goal state, token budgets and completion checks before starting another turn.

**Exit test.** Use a fake clock across downtime and a daylight-saving transition. Verify default skip, single catch-up, one-shot delivery across a crash, and budget exhaustion. Detach during a question and answer it after restart. Cancel a noisy monitor while another session remains responsive.

## M4 Peer sessions and MVP

Use the [M4 code-level implementation handoff](m4-implementation.md) for inbox delivery, child sessions, idle notifications, claims and the MVP acceptance scenario.

Implement filtered session discovery, durable inboxes, reply IDs and delivery at safe turn boundaries. Idle recipients wake once, busy recipients receive messages between tool calls, and recipients waiting for a user retain queued messages. Apply §12.6 size, queue, deduplication and rate limits before accepting a message. Carry message identity through replay.

Add child sessions with independent cwd, model and tool subset, optional sibling messaging, one-shot idle notifications and child completion delivered to the parent. Register waits against current status and turn identity so a completion racing with subscription is observed. Add directory and file claims, including automatic write/edit claims, overlap warnings, expiry and release. Expose discovery, claims, agent messages and mentions in the CLI.

**MVP acceptance.** Give a parent a budgeted goal and spawn a child in the same repository. Exercise overlapping claims and a queued reply while the parent is busy. Detach both clients, restart the daemon after the result is queued, then reconnect. Verify the result appears once, the parent can finish, claims expire, and the goal stops waking. Run the scenario with two independent root sessions for peer discovery and reply routing as well.

## M5 Provider expansion

Use the [M5 code-level implementation handoff](m5-implementation.md) for provider selection, Responses streaming, ChatGPT sign-in, billing controls and release checks.

Implement OpenAI Responses API-key streaming against the existing normalized event contract. Exercise fragmented arguments, reasoning, usage, cancellation, idle timeouts and transient failures with local SSE fixtures. Apply bounded jittered retries to eligible errors and prevent replay of executed tools after partial responses.

Validate SIWC eligibility, supported request fields and available model IDs against official provider documentation and an authorized test account. Implement browser login with loopback callback, state, nonce and PKCE validation, owner-only credential storage, atomic refresh rotation and account/plan display. Build plan-mode requests from an allowed field set with full compacted history. Treat plan usage limits as terminal for that request. Keep API-key mode independently releasable if plan access is pending.

Implement configurable task routing, explicit model override, capability checks and usage reporting. Use the spec’s Flash default provisionally. Date model and price data and validate them before release. Keep users in control of switching billing modes.

**Exit test.** Run the same multi-tool transcript through each adapter. Check outgoing request fixtures per auth mode, concurrent refresh, revoked tokens, usage limits and deterministic schema failures. Smoke-test each advertised login mode against its service before enabling it for release.

## M6 Linux release

Use the [M6 code-level implementation handoff](m6-implementation.md) for GitHub repository setup, the Make installer, first-run interactive login, built-in Markdown help and publication of the tested source release.

Finish paper doctor, config commands, session management, slash commands and non-VGE headless behavior. Exercise installation on a clean machine with an isolated home and no sibling Veter checkout. Provide reproducible dependency resolution, license notices, install and upgrade instructions, and recovery guidance for interrupted turns and pending work.

Run the §19 suite in CI, including PTY host replay, mocked providers and OAuth, crash injection, fake-clock schedules and multi-session races. Soak-test long transcripts, repeated attachment and noisy monitors. Measure visible-sheet update time, daemon memory, queue sizes and reconnect time against a recorded workload. Set regression thresholds using the M1/M2 baselines. Check socket and credential modes and scan fixtures, logs and transcripts for injected test secrets.

**Release acceptance.** Clone the published release tag from [alexeyden/paper](https://github.com/alexeyden/paper), verify its commit matches the tested SHA, install both binaries with `make install`, upgrade a populated prior-format state directory, and run the MVP scenario plus provider switching, headless output and a real Veter session. Publish supported versions, limitations and recovery behavior with the release.

## Decisions to record in the specification

| Decide by | Proposed working assumption | Evidence or decision needed |
|---|---|---|
| M0 | Apache-2.0, paper-ui in the workspace | Attribution review and usable VGE dependency source |
| M1–M2 | Plain text/JSON outside VGE, prompt-derived session names with explicit override | Try a piped job and two similarly named sessions. Define ambiguity handling before stabilizing CLI lookup |
| M3 | Local timezone by default | Specify repeated/skipped local times and monitor restart behavior, then encode fake-clock and restart fixtures |
| M4 | Advisory claims for v1 | Verify warnings on file/directory overlap without blocking independent work |
| M5 | Flash by default with per-session model selection | Confirm model availability, routing policy and SIWC access. Record any deferred provider mode |
| M6 | Source checkout with `make install` for both Linux binaries | Verify user-local install, reinstall and populated-state upgrade on clean Linux |
| After v1 | Revisit native Windows, Anthropic, hard locks, text-range selection and a paper-ui repo split | Prioritize from observed usage and maintenance cost |

Start with one reviewable change that creates the workspace and runs a scripted prompt through paper -p, the local socket and the JSONL writer. That fixture becomes the common input for the provider, renderer and recovery work.
