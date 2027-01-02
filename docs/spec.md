# Paper — Specification

**Status:** Draft 0.1  
**Date:** 2026-11-28  
**Repository:** `~/Dev/paper`  
**License:** Apache-2.0\
**Tagline:** *Veter is the wind. Paper is the sheet.*

---

## 1. Summary

Paper is an open-source, local-first AI agent harness for [Veter](../veter). It is a Claude-like CLI that renders its conversation as a **paper-like sheet** using the VGE protocol, backed by a long-lived **session daemon** (`paperd`). It supports GPT, DeepSeek, and Kimi K3.1 Pro models, background sessions, durable scheduling, and first-class inter-session messaging and subagents.

Paper is designed for a single technical user who runs many parallel agent sessions, often against the same repositories, and wants them to coordinate directly instead of through copy-paste.

---

## 2. Goals

- A Claude-like terminal harness with a fast, keyboard-driven workflow.
- A conversation rendered as a **paper sheet**: rendered Markdown, code plates, tables, images, collapsible blocks, soft shadows, minimal chrome.
- A **daemon-first** architecture: sessions keep running when the CLI detaches; the CLI is a thin view.
- **No interactive permission prompts.** Trusted-workspace model.
- Standard tools: file editing, shell, web fetch/search, user questions, todos, scheduling (session cron, one-shots, monitors, long-horizon work).
- **Subagents and inter-session messaging as a first-class feature**, including discovery of other sessions and awareness of overlapping file work.
- **GPT, DeepSeek, and Kimi** providers, including OpenAI's sanctioned ChatGPT plan usage for open-source apps.
- **Open source from day one.**
- A UI layer **independent of `vge-ui` and `vmd`**: code may be copied and adapted, but `paper-ui` must not depend on those crates.

## 3. Non-goals (v1)

- MCP support.
- Implementing PRT or VSS in the harness; terminal persistence is delegated to `vsd` if desired.
- A permission/sandbox UI. (Tool timeouts, output caps, and advisory path warnings remain.)
- Cloud sync, multi-user hosting, or a web UI.
- Windows first-class support (Linux first).
- IDE integration.
- Replacing Codex or Claude Code for fully interactive coding sessions.
- A general-purpose plugin system.

---

## 4. Decisions

| Decision | Value |
|---|---|
| Product name | **Paper** |
| CLI binary | `paper` |
| Session daemon | `paperd` |
| UI framework | `paper-ui` (independent, reusable) |
| Harness blocks | `paper-blocks` |
| Core crate | `paper-core` |
| Providers | `paper-providers` |
| Tools | `paper-tools` |
| Session store | `paper-session` |
| License | Apache-2.0 |
| Architecture | Daemon-first; CLI attaches |
| Permissions | None in v1; trusted workspace |
| MCP | Not supported |
| PRT / VSS | Not implemented; `vsd` handles terminal persistence |
| Rendering | VGE only; paper sheet style |
| Default model | DeepSeek V4.1 Flash |
| Hard-reasoning model | DeepSeek V4 Pro / GPT-6.1 Sol |
| Open source | Yes, from the first commit |

---

## 5. Naming and vocabulary

- **Paper** — the product and the sheet metaphor.
- **paper** — the CLI.
- **paperd** — the session daemon.
- **paper-ui** — the generic sheet/block UI framework.
- **paper-blocks** — harness-specific blocks (assistant Markdown, tool call, question, todo, agent message).
- **sheet** — the scrolling canvas.
- **leaf** — a block on the sheet.
- **ream** — a group of sessions (collective noun for paper).
- **quire** — a gathering of sheets; also the internal name for a subagent team.
- **deckle** — the soft, ragged paper edge; the name of the paper style's shadow/edge treatment.

---

## 6. Architecture

```
┌──────────────────────────────┐
│ paper (CLI)                  │
│  - VGE sheet renderer        │
│  - composer / modals         │
│  - attach / detach           │
└──────────────┬───────────────┘
               │ Unix socket, JSON-RPC
┌──────────────▼───────────────┐
│ paperd (daemon)              │
│  ├── session A (agent loop)  │
│  ├── session B (subagent)    │
│  ├── session C (idle/cron)   │
│  ├── scheduler               │
│  ├── message bus             │
│  ├── claims registry         │
│  └── SQLite + JSONL store    │
└──────────────────────────────┘
```

**Daemon-first.** All session state, transcripts, tool state, schedules, messages, and claims live in `paperd`. The CLI can exit at any time; sessions keep running. Attaching replays a snapshot and subscribes to deltas.

**Per-session task.** Each session is a Tokio task with its own provider stream, tool dispatcher, inbox, and event log. The daemon schedules across sessions but keeps their state isolated.

**VGE only.** Paper writes VGE envelopes to its own PTY. It does not implement PRT or VSS, and it does not embed `veter-host`. If terminal persistence is needed, run the whole pane under `vsd`.

---

## 7. Repository and crates

```
paper/
├── Cargo.toml
├── docs/
│   └── spec.md
├── crates/
│   ├── paper-core/       # ids, events, config, errors, shared types
│   ├── paper-providers/  # Provider trait; OpenAI, DeepSeek, Kimi, OAuth
│   ├── paper-tools/      # tool registry and implementations
│   ├── paper-session/    # event log, store, compaction
│   ├── paper-daemon/     # paperd binary, IPC, scheduler, bus
│   ├── paper-ui/         # canvas, text, style, sheet, viewport, input
│   ├── paper-blocks/     # harness block types
│   └── paper-cli/        # paper binary
└── README.md
```

### Dependency rules

- `paper-ui` may depend on:
  - `vge-protocol` (wire types only)
  - `pulldown-cmark`
  - `unicode-width`
  - `image`
  - `serde` / `serde_json`
- `paper-ui` **must not** depend on `vge-ui`, `vmd`, or `veter-host`.
- `paper-ui` may copy and adapt code from `vge-ui` and `vmd` with attribution. It may copy the small TTY/probe/upload helpers from `vge-render` rather than depending on it.
- `paper-blocks` depends on `paper-ui` and `paper-core`.
- `paper-cli` depends on `paper-core`, `paper-ui`, `paper-blocks`, and `vge-protocol`.
- `paper-providers` depends only on `paper-core` and HTTP/SSE libraries.
- `paper-daemon` depends on `paper-core`, `paper-providers`, `paper-tools`, and `paper-session`.

---

## 8. Provider layer

### 8.1 Normalized event model

All providers normalize into one internal stream:

```rust
enum ProviderEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
    Done(StopReason),
    Error(ProviderError),
}
```

The agent loop and UI never see provider-specific wire formats.

### 8.2 Provider trait

```rust
#[async_trait]
pub trait Provider {
    async fn models(&self) -> Result<Vec<ModelInfo>>;
    async fn stream(&self, req: CompletionRequest) -> Result<EventStream>;
}
```

`CompletionRequest` contains the system/developer instructions, the full input history, tool definitions, model, optional reasoning effort, and provider-specific options. `/effort` reads or changes the per-session setting (`default`, `low`, `medium`, `high`, or `max`). Explicit values are journaled as `session.effort`; `default` omits the provider field. Changes require an idle session and survive daemon restart and fork.

### 8.3 OpenAI — API key

- Endpoint: `POST https://api.openai.com/v1/responses`
- Auth: `Authorization: Bearer $OPENAI_API_KEY`
- Default model: `gpt-6.1-sol` for hard tasks, `gpt-6-luna` for cheap work.
- Explicit session effort is sent as `reasoning.effort`; supported values and defaults remain model-dependent and server-validated.
- Full Responses API surface is available: `previous_response_id`, `temperature`, `max_output_tokens`, hosted tools, etc.
- Billing is separate from ChatGPT Pro. The API key is stored outside the global shell environment (see §17).

### 8.4 OpenAI — ChatGPT plan (SIWC OAuth)

Paper is intended to be open source, so it can use OpenAI's **Sign in with ChatGPT** program for ChatGPT plan usage in open-source apps.

**Flow:**

1. Generate and persist an `ext_agent_host_id` (UUIDv4 with `urn:uuid:` prefix, or a JWK thumbprint URI).
2. Open the system browser to `https://auth.openai.com/api/accounts/authorize` with:
   - `client_id=dynamic_agent_client` (first registration only)
   - `agent_name_hint=Paper`
   - `ext_agent_host_id=<host-id>`
   - `scope=openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`
   - `resource=https://api.openai.com/v1`
   - `response_type=code`
   - `redirect_uri=http://127.0.0.1:<port>/auth/callback`
   - `state`, `nonce`, `code_challenge`, `code_challenge_method=S256`
3. Receive the loopback callback, validate `state`, and exchange the code at `https://auth.openai.com/api/accounts/oauth/token`.
4. Persist the issued `client_id`, `id_token`, `access_token`, `refresh_token`, granted scopes, and expiry in `~/.config/paper/credentials.json` (mode 0600).
5. Call `POST https://api.openai.com/v1/responses` with:
   - `Authorization: Bearer <access_token>`
   - `store: false`
   - `stream: true`
   - the full `input` history on every request
6. Refresh tokens with the rotating refresh token; restart the stream on expiry.

**Plan-usage restrictions:**

- No `previous_response_id`; send the full input history.
- Omit `background`, `conversation`, `max_output_tokens`, `max_tool_calls`, `metadata`, `moderation`, `multi_agent`, `prompt`, `prompt_cache_retention`, `safety_identifier`, `temperature`, `top_logprobs`, `top_p`, `truncation`, `user`.
- No `tool_search`, hosted MCP/connectors, file search, Code Interpreter, image generation, native computer use, audio/video input.
- Function/custom tools are supported; group them in namespaces or supply them through `additional_tools` input items.
- Errors: `response.failed` with `subscription_sharing_usage_limit_exceeded` or `subscription_sharing_usage_unavailable`; handle as a usage limit, not a transport error.
- Follow OpenAI's UI/UX guidelines: a **Continue with ChatGPT** sign-in button, account/plan display, and clear plan-usage messaging.

**Eligibility:** OpenAI states that ChatGPT plan usage is available to all open-source partners and selected private clients. If Paper is public and open source, this is the intended path. If it is private, use an API key or apply through OpenAI's interest form.

### 8.5 DeepSeek

- Endpoint: `https://api.deepseek.com` (OpenAI-compatible) or `https://api.deepseek.com/anthropic`.
- Auth: `Authorization: Bearer $DEEPSEEK_API_KEY`.
- Models:
  - `deepseek-flash` — DeepSeek V4.1 Flash 1017; 1M context; default.
  - `deepseek-v4-pro` — DeepSeek V4 Pro; harder reasoning.
- Peak/off-peak pricing; cache hits are extremely cheap. Use off-peak for long jobs.
- Thinking mode is supported; reasoning content is normalized into `ReasoningDelta`.
- Explicit session effort is sent as top-level `reasoning_effort`. DeepSeek accepts the shared level names and maps `medium` to `high`; omission uses its default.

### 8.6 Kimi

- Default endpoint: `POST https://api.kimi.ai/coding/v1/chat/completions` for Kimi Pro/Coding subscriptions (OpenAI-compatible). Use `https://api.kimi.com/coding/v1` for the domestic console.
- Auth: `Authorization: Bearer $KIMI_API_KEY`.
- Default model: `k3.1-pro`; selecting the `kimi` provider without a model chooses it.
- Paper's compaction window defaults to 1,048,576 tokens for this model and can be overridden under `[defaults.model_context_windows]`.
- For the pay-as-you-go developer API, configure `https://api.moonshot.ai/v1` and select `kimi/kimi-k3.1-pro` explicitly.
- Reasoning content and tool calls use the shared chat-completions adapter and are replayed in subsequent tool rounds.
- Explicit session effort is sent as top-level `reasoning_effort` (`low`, `high`, or `max`). Paper maps the shared `medium` setting to `high`; omission uses Kimi's default.
- Cached usage is normalized from `usage.prompt_tokens_details.cached_tokens` when returned. Developer-platform prefix caching is automatic and needs no session cache key.
- The base URL and credential environment variable are configurable under `[providers.kimi]`.

### 8.7 Routing and cost policy

| Task | Default |
|---|---|
| Bulk edits, file work, subagents, parallel sessions | `deepseek-flash` |
| Hard reasoning / debugging | `deepseek-v4-pro` |
| Planning, architecture, review | `gpt-6.1-sol` (plan OAuth or API key) |
| Cheap GPT behavior | `gpt-6-luna` |
| Very long context | `deepseek-flash` (1M, no long-context surcharge) |

Pricing snapshot (2026-11-28, per 1M tokens, standard speed):

| Model | Input | Output | Cached input |
|---|---:|---:|---:|
| GPT-6.1 Sol / GPT-6.2 Sol | $2.00 | $10.00 | $0.10 |
| GPT-6 Sol | $2.00 | $10.00 | $0.20 |
| GPT-6.1 Terra | $1.00 | $5.00 | $0.05 |
| GPT-6 Luna | $0.10 | $0.50 | $0.01 |
| DeepSeek V4.1 Flash — off-peak | $0.15 | $0.60 | $0.003 |
| DeepSeek V4.1 Flash — peak | $0.30 | $1.20 | $0.006 |
| DeepSeek V4 Pro — off-peak | $0.66 | $1.98 | $0.022 |
| DeepSeek V4 Pro — peak | $1.32 | $3.96 | $0.044 |

Sol long context (above 272K input): $4.00 input / $15.00 output / $0.20 cached. DeepSeek has no long-context surcharge.

### 8.8 Schema sanitizer

A provider-agnostic sanitizer runs before every request:

- Flatten `oneOf` / `anyOf` / `$ref` where possible.
- Remove or rewrite unsupported `pattern` values (notably `\0`).
- Drop unsupported `format` values.
- Set `additionalProperties: false`.
- Cap description lengths and total tool payload size.
- Never let provider-specific quirks leak into the tool registry.

This exists because DeepSeek's JSON-Schema validator is stricter than OpenAI's, and Claude Code's `Artifact` regression showed how a single `pattern` can break a whole request.

---

## 9. Agent loop

### 9.1 Turn lifecycle

1. User input (or scheduled/message input) is appended to the session.
2. Build the model context: system/developer instructions, compacted history, tool definitions.
3. Stream the provider response.
4. If the model emits tool calls, execute them (parallel where safe), append results, and loop.
5. Stop on `Done`, the configured round limit (none by default), cancellation, or a terminal error.
6. Persist every event; emit UI events; update usage.

### 9.2 Tool dispatch

- Tools are executed by `paper-tools` in the daemon.
- Read-only tools may run in parallel; mutating tools are serialized per session.
- Every tool call has a timeout, output cap, and cancellation token.
- Tool errors are returned to the model as structured results, not crashes.

### 9.3 Streaming and cancellation

- The daemon streams normalized events over IPC. Connections emit a lightweight
  heartbeat every 15 seconds; a client that receives no frame for 45 seconds
  reconnects and replays from its last committed sequence. A changed attachment
  generation is an error that triggers the same recovery, never a silent filter.
- A session can be cancelled at any time; cancellation propagates to the provider stream and running tools.
- Partial text is preserved and marked interrupted.

### 9.4 Context management

- Track tokens per model.
- Compact at a configurable fraction of the context window (default 70%).
- Compact once more while the session is idle after a completed turn when the
  estimated context exceeds the same threshold. The daemon summarizes older
  completed exchanges in the background, records its usage, and appends
  `context.compacted`; a new prompt cancels the job. Disable it with
  `[defaults] idle_compaction = false`.
- Summaries are validated. Model output containing tool-call or DSML markup is
  rejected; a bounded fallback memory built from user requests, assistant text
  and tool outcomes is stored instead. Recovery ignores summaries that contain
  such markup, so an earlier poisoned summary cannot replace the session's
  context.
- Summarize older turns and older committed rounds of the current turn into a
  memory block; keep recent rounds and their tool results together.
- A failed oversized turn is reconstructed from the journal as committed-round
  chunks, so later turns can summarize it instead of inheriting an
  unsplittable exchange. Replay can resume within a turn after a mid-turn
  memory boundary.
- Persist memory per session and optionally per repository.
- Long-horizon sessions can set a goal and token budget; the daemon wakes them on schedule or message until the goal is complete.

---

## 10. Tools

### 10.1 Tool registry

No MCP. A static registry with hand-written, simple schemas.

| Tool | Purpose |
|---|---|
| `fs.read` | Read a file or a line range. |
| `fs.write` | Write a whole file. |
| `fs.edit` | Exact string replacement. |
| `fs.glob` | Find files by glob. |
| `fs.grep` | Search file contents. |
| `fs.list` | List a directory. |
| `shell.run` | Run a command with timeout and output cap. |
| `shell.monitor` | Run a long-lived command and stream lines. |
| `web.fetch` | Fetch a URL and convert to Markdown. |
| `web.search` | Search the web through a configurable provider. |
| `ask_user` | Ask a multiple-choice/free-text question. |
| `todo.write` | Create/replace the session task list. |
| `todo.update` | Update one task. |
| `todo.list` | List tasks. |
| `schedule.create` | Create a cron or one-shot prompt. |
| `schedule.list` | List schedules. |
| `schedule.delete` | Delete a schedule. |
| `schedule.wake` | Schedule the next self-paced wakeup. |
| `agent.spawn` | Delegate a task using the configured child budget. |
| `agent.list` | Discover sessions and claims. |
| `agent.send` | Send a message to another session. |
| `agent.wait` | Wait for a child or peer to go idle. |
| `agent.claim` | Claim paths for advisory ownership. |
| `agent.release` | Release claims. |
| `session.info` | Current session metadata and usage. |
| `session.goal` | Set/read/clear a long-horizon goal. |

### 10.2 Tool schema rules

- Flat object schemas; no `oneOf`, no `$ref`.
- `additionalProperties: false`.
- No `pattern` unless strictly necessary; no `\0`.
- Short descriptions; examples in the description, not in the schema.
- All paths are absolute or resolved against the session `cwd`.
- Every tool returns a structured result with `ok` plus either `data` or `error`; absent fields are omitted.

### 10.3 File tools

- `fs.edit` uses exact string replacement with a uniqueness check.
- Reads are line-numbered; large files are truncated with a clear notice.
- `fs.read` returns `{start_line, lines}` where `lines` is `cat -n`-style text
  (`<number>\t<line>`), not one JSON object per line.
- `fs.grep` groups matches per file and returns the full line, falling back to a
  bounded window around the match for very long lines. `fs.list` groups names by
  kind; `fs.glob` returns a path list with directories marked by a trailing `/`.
  Tool output becomes model context, so keep its shape compact.
- Writes are atomic (temp file + rename).
- `fs.edit`/`fs.write` publish advisory claims (§12.5).

### 10.4 Shell

- `shell.run` defaults to a 2-minute timeout and a 30K-character output readback cap.
- `shell.monitor` runs a background command and streams each line; the daemon can keep it alive indefinitely.
- Background jobs are named, listable, and cancellable.

### 10.5 Web

- `web.fetch` uses a readability/markdown converter and a size cap.
- `web.search` uses a configurable provider (Brave/Serper/Tavily/DuckDuckGo); API keys live in config.
- Search results are summarized with source URLs.

### 10.6 User questions

- `ask_user` renders a paper-card modal with 1–3 questions.
- Supports multiple choice, multi-select, and free text.
- If the CLI is detached, the question is queued and the session waits; an optional timeout can auto-continue.

### 10.7 Todos

- A session-local checklist, persisted with the session.
- Rendered as a collapsible block or a fixed side section.
- Updates stream to the UI.

### 10.8 Scheduling

See §13.

### 10.9 Agent tools

See §12.

---

## 11. Sessions and persistence

### 11.1 Session model

```rust
struct Session {
    id: SessionId,
    name: String,
    cwd: PathBuf,
    repo: Option<String>,
    model: ModelId,
    status: SessionStatus,   // idle, busy, waiting, error, stopped
    parent: Option<SessionId>,
    goal: Option<Goal>,
    created_at: Timestamp,
    updated_at: Timestamp,
}
```

### 11.2 Event log

- Append-only JSONL per session: `~/.local/state/paper/sessions/<id>/events.jsonl`.
- SQLite index: `~/.local/state/paper/paper.db` for listing, search, schedules, messages, claims.
- Every event has a monotonic `seq`.
- Events are the source of truth for resume, fork, and replay.

### 11.3 Attach / detach

- `session.attach` sends a snapshot (metadata + recent events) and subscribes to deltas.
- The client sends `lastEventId`; the daemon replays missing events.
- Detaching does not stop the session.
- Slow clients fall back to a fresh snapshot rather than unbounded buffering.

### 11.4 Resume / fork

- Resume by session id, replaying the event log.
- Fork from a specific event, creating a new session id with copied history.
- Compaction snapshots are stored alongside the event log.

### 11.5 Storage layout

```
~/.config/paper/config.toml
~/.config/paper/credentials.json        # 0600
~/.local/state/paper/paper.db
~/.local/state/paper/sessions/<id>/events.jsonl
~/.local/state/paper/sessions/<id>/meta.json
~/.local/state/paper/sessions/<id>/memory.md
```

### 11.6 Crash recovery

- On daemon start, sessions with a running turn are marked `interrupted`.
- Schedules are reloaded from SQLite.
- Messages are reloaded; undelivered messages remain queued.
- Claims are reloaded with expiry.

---

## 12. Subagents and messaging

This is the most important differentiator. Every session — root or child — is a peer.

### 12.1 Discovery

`agent.list` returns:

```json
[
  {
    "id": "ses_...",
    "name": "uefi-stall",
    "cwd": "/mnt/dev/Dev/pulsar",
    "repo": "pulsar",
    "status": "busy",
    "parent": null,
    "currentTool": "fs.edit",
    "claims": ["modules/video-source/src/..."],
    "lastActivity": "2026-11-28T19:45:00Z"
  }
]
```

Filters: `cwd`, `repo`, `parent`, `status`, `name`.

### 12.2 Message delivery

```json
{
  "from": "ses_a",
  "to": "ses_b",
  "summary": "schema migration finished",
  "body": "The new column is tenant_id; rebasing on main is safe now.",
  "replyTo": "msg_..."
}
```

- If the target is **busy**, the message is queued and delivered between tool calls.
- If the target is **idle**, the daemon starts a new turn with the message.
- If the target is **waiting on a question**, the message is queued.
- The receiver can reply with `agent.send` to the sender’s id.
- Messages are persisted; daemon restarts do not lose them.

### 12.3 Subagents

- `agent.spawn` creates a child session with a prompt, model, cwd, and optional tool subset.
- The child runs independently; the parent can continue or `agent.wait`.
- The child’s final result is delivered as a message and an event. A direct
  message from the parent that starts another child turn also receives a
  threaded result. A manual prompt in the child or an automatic completion
  notice triggers no such reply.
- For a final report at the budget or round limit, Paper provides the task,
  progress and tool evidence as a transcript without callable tools. An empty
  child report or a bare tool invocation in the response text counts as a
  failed report. Paper never executes tool markup from ordinary text.
- Children can message their parent and, if enabled, siblings.
- A group of children is a **quire**; a group of sessions is a **ream**.

### 12.4 Idle notifications

`agent.wait` / `notify_when_idle` subscribes to a one-shot notice when a peer finishes its turn or exits. The notice includes the finish time and a one-line status.

### 12.5 Claims (same-area work)

- `fs.edit` and `fs.write` publish an advisory claim `(path, session, mode, timestamp)`.
- `agent.claim` / `agent.release` allow explicit claims on files or directories.
- `agent.list` shows claims.
- When a message or tool would touch a claimed path, the daemon emits a warning; it does not block by default.
- Claims expire after a configurable idle period.
- Optional future mode: hard locks per path.

### 12.6 Loop prevention and limits

- Max 100 queued messages per session.
- Deduplicate identical messages from the same sender within 5 seconds.
- Max message size: 1 MB.
- Per-sender rate limit.
- No automatic replies to automatic messages; the model must decide.
- Message loops are throttled and eventually dropped.

### 12.7 Scope

- v1 is **same-machine only**, over the local daemon socket.
- Cross-machine messaging is out of scope.

---

## 13. Scheduling and long-horizon work

### 13.1 Session cron

- 5-field cron (`minute hour day-of-month month day-of-week`), 1-minute granularity.
- Timezone: local by default; per-schedule override.
- Stored in SQLite; survives daemon restart.
- Max 50 schedules per session.

### 13.2 One-shots

- “Remind me at 15:00…” creates a single-fire schedule that deletes itself.
- One-shot reminders are delivered as messages/events.

### 13.3 Monitors

- `shell.monitor` runs a long-lived command or WebSocket and streams lines.
- No 30-minute cap (the daemon is long-lived).
- Backoff on repeated failures; max line size; max total output.
- Cancellable from the UI or by the model.

### 13.4 Catch-up

- Missed runs are skipped by default.
- A per-schedule `catch_up` option can run once on daemon start.
- No per-interval catch-up storms.

### 13.5 Long-horizon

- A session can set a **goal** with an optional token budget.
- The daemon wakes the session on schedule, message, or completion of a child.
- Context compaction preserves a memory file and a compacted summary.
- Sessions can sleep for days and resume from the event log.

---

## 14. UI — Paper UI

### 14.1 Independence

`paper-ui` is a standalone, reusable sheet/block framework. It must not depend on `vge-ui` or `vmd`. It may copy and adapt:

- `vmd/src/doc.rs` — Markdown → block tree (pulldown-cmark).
- `vmd/src/layout.rs` — blocks → rows in em units.
- `vmd/src/render.rs` — geometry ideas only; the style mapping is rewritten.
- `vge-ui/src/measure.rs` — `unicode-width` cell measurement.
- `vge-ui/src/paint.rs` — `Px`, rounded rects, text, gradients.
- `vge-ui/src/input.rs` — key/mouse parser.
- `vge-render` — small TTY/probe/upload helpers (copy if needed).

The new style system is **paper**, not `vge-ui::style`.

### 14.2 Sheet and block model

```rust
enum BlockKind {
    User,
    AssistantMarkdown,
    ToolCall,
    ToolResult,
    Notice,
    Question,
    TodoList,
    AgentMessage,
    Summary,
}

struct Block {
    id: BlockId,
    kind: BlockKind,
    collapse: CollapseState,
    content: BlockContent,
    layout: OnceCell<BlockLayout>,
}
```

- The sheet is a virtualized vertical list of blocks.
- Total height = sum of laid-out block heights + gaps.
- Only the visible range is painted. Markdown layout and VGE draw data are
  prepared for the visible range plus two viewport heights beyond each edge.
- Block ids are stable across re-renders and reattach.

### 14.3 Collapsible blocks

- A collapsible block has a one-line header: chevron, title, summary, status.
- Blocks have no selection, mouse toggle, keyboard toggle, or inspector actions.
- Collapsed height is one row; expanded height is computed lazily.
- Collapse state is keyed by block id and persisted in session UI state.
- Tool results start collapsed (`Bash: cargo test — 42 lines, 1.2 s`).
- Consecutive reasoning and tool rounds between visible replies share one
  collapsed activity group. The summary accumulates thinking time and calls.
  Reasoning without tools is a thought-only activity, and late reasoning
  fragments reattach to their earlier group instead of forming disclosures.
- Errors auto-expand.
- The active streaming assistant block is always expanded.
- Explicit history navigation does not fill ahead. It finds the current
  reasoning/tool streak's start, loads that streak with batched read pages, and
  prepends it in one update. Current block IDs and streamed revisions are
  retained; split Markdown and same-turn activity groups are joined. When such
  a merge affects the anchored block, its existing passage keeps its exact
  screen position while the prepended layout is measured.
- Collapsing affects only the view; the model always receives the full content.

### 14.4 Paper style

Style tokens:

| Token | Purpose |
|---|---|
| `paper` | Page background (cream/off-white; light/dark variants). |
| `ink` | Primary text. |
| `muted` | Metadata, timestamps, secondary labels. |
| `rule` | Hairline separators. |
| `code_paper` | Slightly darker plate behind code. |
| `accent` | Links, active state, one accent only. |
| `warn` / `error` | Diagnostics. |
| `shadow` | Layered translucent rounded rects. |

Typography:

- Terminal font, scaled with VGE `font_scale`.
- Headings at real sizes (h1–h6).
- Monospace body; no proportional typography attempt.
- Code on recessed plates; inline code chips.
- Tables with wrapped cells and right-aligned numeric columns via VGE `Align`.
- Inline images via VGE upload.

Shadows:

- VGE has no blur. Use 2–3 concentric rounded rects with low alpha.
- Text may use a 1px drop shadow.
- Avoid heavy shadows; “slight shadows” is the target.

### 14.5 Viewport and virtualization

- `scroll` is an absolute em offset.
- Sticky-bottom when the user is at the bottom and new content arrives.
- When a block above the viewport expands/collapses, preserve the reader’s anchor (top visible block id + offset).
- Thin VGE scrollbar.
- Keyboard: Up/Down and `j/k` scroll one row; `PgUp/PgDn`, `Ctrl-U/D`, `g/G`;
  mouse wheel. There is no selected block or selection-driven reveal.
- Approaching a loaded history boundary prefetches the adjacent window.
- Resize triggers re-layout at the new wrap width.

### 14.6 Streaming

- Re-parse only the active Markdown block.
- Re-layout only that block.
- Batch deltas at ~30–60 Hz.
- Keep block elements stable; use `UpdateCommands` for changes.
- Auto-scroll only if the user is at the bottom.
- Tool-call blocks update in place (spinner → result).

### 14.7 Composer and input

- Bottom composer, multi-line (Shift+Enter for newline).
- History, slash commands, `@agent` mentions, `@file` completion.
- VGE caret; no reliance on the terminal cursor.
- `Esc` cancels the active turn; `Ctrl-C` twice exits.
- Slash commands: `/help` (opens built-in Markdown help), `/login` (interactive provider sign-in), `/model`, `/effort`, `/usage`, `/new`, `/fork [NAME]`, `/resume`, `/agents`, `/cron`, `/goal`, `/auth`, `/quit`.

### 14.8 Modals

- Paper cards with a soft shadow.
- Question modal: 1–3 questions, multiple choice + free text.
- Model picker, session picker, agent picker.
- Confirm/cancel.

### 14.9 Selection and copy

- Sheet block selection, block/code copy, and block link actions are disabled.
- OSC 52 clipboard support remains for browser sign-in URLs.
- Arbitrary text-range selection is a later milestone.

### 14.10 VGE integration

- One clipped page element for the visible sheet.
- One element for chrome/composer/status.
- Probe once for cell metrics and caps.
- Handle `HostThemeChanged` only if a fixed paper theme is not used.
- Clean up elements on exit with prefix-based deletes.
- No PRT; no VSS.

### 14.11 Text measurement

- `unicode-width` cell counts, matching the terminal grid's approximation.
- VGE `Align` for right-aligned table cells.
- Do not assume real glyph advances.
- Long words are elided; wide glyphs never straddle a boundary.

---

## 15. Daemon IPC

### 15.1 Transport

- Unix domain socket:
  - `$XDG_RUNTIME_DIR/paper/paperd.sock` when available.
  - Fallback: `~/.local/state/paper/paperd.sock`.
- Mode `0600`; owner-only.
- Newline-delimited JSON-RPC 2.0.
- No TCP listener by default.

### 15.2 Handshake

```json
{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientInfo":{"name":"paper-cli","version":"0.1.0"}}}
{"jsonrpc":"2.0","method":"initialized","params":{}}
```

### 15.3 Methods

| Method | Purpose |
|---|---|
| `session.create` | Create a session. |
| `session.list` | List sessions. |
| `session.attach` | Snapshot + subscribe. |
| `session.detach` | Unsubscribe. |
| `session.prompt` | Add user input and start a turn. |
| `session.cancel` | Cancel the active turn. |
| `session.answer` | Answer a pending question. |
| `session.close` | Stop and archive a session. |
| `session.resume` | Resume a stored session. |
| `session.fork` | Fork from an event with an optional `name`. |
| `agent.list` | Discover sessions and claims. |
| `agent.send` | Send a message. |
| `agent.spawn` | Delegate a task using the configured child budget. |
| `agent.wait` | Wait for idle/completion. |
| `agent.claim` / `agent.release` | Advisory claims. |
| `schedule.create` / `list` / `delete` | Scheduling. |
| `account.usage` | Recorded token usage and provider quota state. |
| `config.get` / `config.set` | Runtime config. |

### 15.4 Events

| Event | Meaning |
|---|---|
| `session.created` | New session. |
| `session.status` | idle/busy/waiting/error. |
| `turn.started` | A turn began. |
| `text.delta` | Assistant text. |
| `reasoning.delta` | Reasoning text. |
| `tool.started` / `tool.delta` / `tool.completed` | Tool lifecycle. |
| `question.asked` | User input required. |
| `todo.updated` | Task list changed. |
| `message.received` | Cross-session message. |
| `turn.completed` / `turn.failed` | Turn finished. |
| `session.compacted` | Context compacted. |
| `schedule.fired` | A schedule ran. |

### 15.5 Backpressure

- Bounded per-client queues.
- If a client falls behind, the daemon sends a fresh snapshot instead of buffering indefinitely.
- Tool output deltas are coalesced.

---

## 16. CLI

### 16.1 Commands

```text
paper                     # interactive sheet for a new/continued session
paper -p "..."            # headless one-shot
paper ls                  # list sessions
paper attach <id|name>    # attach
paper logs <id|name>      # transcript tail
paper kill <id|name>      # stop a session
paper daemon start|stop|status
paper doctor              # config, provider, VGE, socket health
paper auth login openai   # API key or ChatGPT plan
paper auth login deepseek
```

### 16.2 Headless

- `-p` / `--print`.
- `--output-format text|json|stream-json`.
- `--resume <id>`.
- `--model`, `--provider`, `--cwd`.
- Falls back to plain text/JSON when no VGE terminal is detected.

### 16.3 Configuration

`~/.config/paper/config.toml`:

```toml
[defaults]
model = "deepseek/deepseek-flash"
provider = "deepseek"

[providers.deepseek]
base_url = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"

[providers.openai]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
auth = "api_key" # or "chatgpt_plan"

[providers.kimi]
base_url = "https://api.kimi.ai/coding/v1"
api_key_env = "KIMI_API_KEY"

[ui]
style = "paper"
theme = "light" # or "dark"
content_width = 100

[agents]
# Children of a ChatGPT-plan session go to an API-key route by default.
plan_auth_children = "api_key" # inherit | api_key | deny
child_route = "deepseek/deepseek-flash"
max_children_per_turn = 16
max_concurrent_children = 8
max_depth = 1
default_child_token_budget = 1000000
max_concurrent_plan_turns = 3

[limits]
# Optional cap on Paper's own weekly fresh-token share. Omit to disable.
# plan_weekly_fresh_tokens = 40000000
exhaustion_cooldown_secs = 3600
```

Credentials:

- `~/.config/paper/credentials.json` (0600) for SIWC OAuth tokens.
- Environment variables for API keys.
- Never log or commit secrets.

### 16.4 Usage guardrails

ChatGPT plan quota is shared across Codex, Work, Workspace Agents and other
agentic surfaces. Paper keeps its own ledger and refuses work it knows will
fail or overspend:

- Every response's prompt, cached-input and output tokens are recorded per
  account, auth mode, model and UTC day in the state database.
- When the provider returns `x-codex-primary-*` / `x-codex-secondary-*`
  rate-limit headers, the weekly used percentage, window and reset time are
  recorded and surfaced by `session.info` and `paper usage`.
- Plan-billed child sessions are rerouted to `[agents] child_route` by default
  (`plan_auth_children = "api_key"`). `inherit` restores route inheritance;
  `deny` rejects plan-billed children outright.
- Each parent turn can spawn up to `max_children_per_turn` children. The
  legacy `max_children` key is an alias for this setting. A new turn starts
  with a fresh allowance. Waiting and resuming preserve the original turn.
  `max_concurrent_children` limits running children across the parent session.
  Standalone RPCs outside a turn still obey the concurrency and depth caps.
- Model-initiated children use `default_child_token_budget`. Direct RPC
  callers can set `token_budget` explicitly. The budget counts uncached input
  and output across the child session. Missing cache counts are treated as zero.
  Once a round reaches 90% of the budget, the child gets one tool-free request
  for a final report. This can exceed the budget. A new turn in an exhausted
  child returns `budget_exhausted`.
- At most `max_concurrent_plan_turns` plan-billed requests run concurrently
  across all sessions.
- Before a plan-billed request, Paper checks the ledger: an exhausted account
  fails fast until the provider reset (or `exhaustion_cooldown_secs`), and an
  optional `[limits] plan_weekly_fresh_tokens` caps Paper's own share.
- `paper usage [--days N]` prints the ledger; the sheet's `/usage [DAYS]`
  shows the same report and marks the current account. ChatGPT plan limits are
  taken from Codex response headers after a plan request. Kimi subscription
  limits are fetched live from `GET /coding/v1/usages` and shown as 5-hour,
  7-day and monthly windows. Paper cannot see traffic from other clients on the
  same subscription, so the local ledger is a guardrail, not a mirror of the
  provider's meter.

---

## 17. Security and trust model

- **No interactive permission prompts.** The user trusts the workspace.
- The daemon listens only on a Unix socket with mode `0600`.
- No TCP listener by default.
- API keys and OAuth tokens are stored in files with mode `0600`, never in logs or the event log.
- Tool output is capped; commands have timeouts; cancellation is always available.
- The workspace `cwd` is the default path base, but there is no sandbox in v1.
- Claims are advisory, not locks; they warn about overlapping work but do not block it.
- A future `--read-only` mode can disable mutations.
- No MCP means no third-party server code runs in the harness.

---

## 18. Error handling, retries, and timeouts

- Provider retries: 429 and 5xx with exponential backoff and jitter; max 3 attempts.
- No retry on deterministic 4xx schema errors; run the sanitizer and surface the error.
- Tool errors: returned to the model as structured results.
- Tool timeouts: default 2 minutes for foreground shell; configurable; background jobs can run indefinitely.
- Provider stream idle timeout: configurable; abort and surface.
- SIWC usage-limit errors: `response.failed` with `subscription_sharing_usage_limit_exceeded` / `unavailable`; show a plan-limit notice, do not retry blindly. On a plan-limit failure, record the provider reset time (else `exhaustion_cooldown_secs`) and fail plan-billed turns fast until then.
- Daemon crash recovery: mark interrupted turns; reload schedules/messages/claims.

---

## 19. Testing

- **Unit:** layout, wrapping, collapse state, viewport anchors, schema sanitizer, routing, message queue.
- **Golden VGE:** snapshot the command stream for representative blocks (headings, code, table, image, tool call, question).
- **PTY integration:** run `paper` on a real PTY, answer the VGE probe, replay output through a host engine (adapt `vmd/tests/session.rs`).
- **Provider mocks:** local SSE server returning text, tool calls, reasoning, errors, usage limits.
- **Daemon IPC:** create/attach/detach, replay, concurrent clients, backpressure, crash/restart.
- **Messaging:** two sessions, busy/idle/queued delivery, reply routing, idle notification, loop prevention.
- **Scheduling:** fake clock, cron, one-shot, missed runs, catch-up.
- **OAuth:** mock authorization/token server; state/nonce/PKCE validation; refresh rotation.
- **Portability:** no machine-specific paths or fixtures; tempdirs and inline data only.

---

## 20. Milestones

| Milestone | Scope | Estimate |
|---|---|---|
| M0 — Walking skeleton | `paper -p`, DeepSeek, Bash/Read/Edit/Write, JSONL transcript | 1–1.5 weeks |
| M1 — Sheet | `paper-ui` canvas/style/Markdown, static transcript, streaming, scroll, composer | 3–4 weeks |
| M2 — Daemon | sessions, attach/detach, persistence, crash recovery | 2–3 weeks |
| M3 — Tools + scheduling | fs/shell/web/questions/todos/cron/monitors | 3 weeks |
| M4 — Agents + messaging | registry, inbox, wake, reply, claims, subagents | 3 weeks |
| M5 — Providers | OpenAI API key, SIWC OAuth, routing | 2–3 weeks |
| M6 — Hardening | tests, goldens, PTY, provider mocks, packaging | 3–4 weeks |

**MVP:** ~14–18 weeks full-time. **Full scoped product:** ~5–6 months. Part-time: roughly double.

---

## 21. Open questions

1. **Repo split:** keep `paper-ui` in this repo initially, or give it its own repo from day one?
2. **SIWC eligibility:** confirm the public repo qualifies; if not, fall back to API key or OpenAI's interest form.
3. **Claims:** advisory only, or optional hard locks?
4. **Default routing:** Flash for everything except explicit hard tasks, or a per-session model picker?
5. **TUI fallback:** how much of the sheet should degrade in a non-VGE terminal?
6. **Windows:** WSL only, or native later?
7. **Anthropic provider:** add later for Claude models?
8. **Packaging:** M6 publishes the existing project history and a tagged source release to [alexeyden/paper](https://github.com/alexeyden/paper). Install both Linux binaries from that tag with `make install`.
9. **Session naming:** auto-name from the first prompt, or user-defined?

---

## 22. References

### Veter

- `tools/vmd/src/doc.rs` — Markdown → block tree.
- `tools/vmd/src/layout.rs` — blocks → rows in em units.
- `tools/vmd/src/render.rs` — rows → VGE commands (geometry reference).
- `libs/vge-ui/src/measure.rs` — cell measurement.
- `libs/vge-ui/src/paint.rs` — paint primitives.
- `libs/vge-ui/src/input.rs` — key/mouse parser.
- `tools/vmd/tests/session.rs` — PTY integration pattern.
- `doc/vector-graphics-extension.md` — VGE specification.
- `doc/portal-extension.md` — PRT (not used by Paper).
- `doc/session-manager.md` — `vsd` / VSS (terminal persistence).

### OpenAI

- Codex CLI: <https://developers.openai.com/codex/cli>
- Codex auth: <https://developers.openai.com/codex/auth>
- Codex pricing: <https://developers.openai.com/codex/pricing>
- Codex SDK: <https://developers.openai.com/codex/codex-sdk>
- Codex app-server: <https://developers.openai.com/codex/app-server>
- Sign in with ChatGPT: <https://developers.openai.com/siwc>
- ChatGPT plan usage (open source): <https://developers.openai.com/siwc/token-sharing-open-source>
- Models and inference: <https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference>
- Preview limitations: <https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations>
- API pricing: <https://platform.openai.com/docs/pricing>

### DeepSeek

- Pricing: <https://api-docs.deepseek.com/quick_start/pricing>
- Claude Code integration: <https://api-docs.deepseek.com/quick_start/agent_integrations/claude_code>

### Kimi

- Kimi Pro/Coding subscriptions: <https://www.kimi.com/code/docs/>
- K3.1 Pro developer API quickstart: <https://platform.kimi.ai/docs/guide/kimi-k3-1-pro-quickstart>
- Codex integration: <https://platform.kimi.ai/docs/guide/codex-kimi>

### Claude Code (semantics reference)

- Cross-session messaging: <https://code.claude.com/docs/en/cross-session-messaging>
- Session-scoped scheduled tasks: <https://code.claude.com/docs/en/scheduled-tasks>

### Local environment

- `~/Dev/deepseek.sh` — DeepSeek env for Claude Code (`dsclaude`).
- `~/Dev/openai.sh` — OpenAI API key for Paper (to be created; 0600).
- `~/.codex/auth.json` — Codex ChatGPT tokens; **never** read by Paper.

---

## Appendix A — Pricing snapshot (2026-11-28)

See §8.7. Prices are per 1M tokens, standard speed, USD.

## Appendix B — Codex local setup (development only)

Paper does **not** use Codex's ChatGPT backend. This is only for using Codex interactively or through its official SDK/app-server.

1. Install the current Codex CLI:
   ```sh
   curl -fsSL https://chatgpt.com/codex/install.sh | sh
   ```
   It installs to `~/.local/bin/codex` (0.172.0 at the time of writing).
2. Sign in with ChatGPT:
   ```sh
   codex login --device-auth
   ```
   or `codex login` for the browser flow.
3. Verify:
   ```sh
   codex login status
   ```
4. Keep `OPENAI_API_KEY` **out** of the global shell environment so Codex keeps using the ChatGPT plan.
5. For Paper, use the SIWC OAuth flow (§8.4) or a Platform API key (§8.3).

**Do not** extract `~/.codex/auth.json` or call ChatGPT `backend-api` endpoints from Paper.

## Appendix C — Decision log

| Date | Decision |
|---|---|
| 2026-11-28 | Product name: **Paper**. |
| 2026-11-28 | Open source from day one under Apache-2.0. |
| 2026-11-28 | UI independent of `vge-ui`/`vmd`; copy/adapt code, depend only on `vge-protocol`. |
| 2026-11-28 | No permission prompts; trusted workspace. |
| 2026-11-28 | No MCP. |
| 2026-11-28 | No PRT/VSS; `vsd` handles terminal persistence. |
| 2026-11-28 | Daemon-first; background sessions. |
| 2026-11-28 | GPT + DeepSeek providers. |
| 2026-12-04 | Kimi Pro/Coding subscription defaults, with the developer API available as an override. |
| 2026-12-04 | Per-session `/effort` with provider-specific request mapping. |
| 2026-11-28 | Subagents + inter-session messaging are first-class. |
| 2026-11-28 | Paper style: minimal paper, collapsible blocks, slight shadows. |

---

*This is a living document. Update it with every architectural decision.*
