# M0 implementation handoff for Sol

Deliver one Linux workflow. Start a local paperd, run `paper -p "…"` in a repository, and let DeepSeek read, write, edit and run a command there. The caller sees streamed assistant text. The daemon owns the turn and leaves an ordered JSONL transcript that M1 can render. A deterministic test must exercise this same path without credentials.

Implement the slices below in order. Each ends with a runnable check. File names and Rust interfaces are proposed starting points. The [specification](spec.md) governs product behavior, and the [roadmap](implementation-plan.md) defines the milestone boundary.

## 1. Create the buildable workspace

Create a virtual Cargo workspace with the eight packages in spec §7. Declare explicit binary targets named `paper` and `paperd` in paper-cli and paper-daemon. Keep paper-ui and paper-blocks as library targets with crate-level documentation until M1. Commit Cargo.lock. Use workspace dependencies for shared Tokio, Serde and error handling. Add Linux CI running `cargo fmt --all -- --check`, `cargo check --workspace --all-targets` and `cargo test --workspace`.

| Package | Initial source files | Responsibility |
|---|---|---|
| paper-core | ids.rs, event.rs, config.rs, rpc.rs, tool.rs | Serializable contracts, XDG paths and shared configuration |
| paper-session | journal.rs | Own a session directory, append and read sequenced records |
| paper-providers | lib.rs, deepseek.rs, schema.rs | Provider interface, HTTP/SSE adapter and outbound schemas |
| paper-tools | lib.rs, fs.rs, shell.rs | Four registered tools, argument validation and execution |
| paper-daemon | main.rs, server.rs, session.rs, turn.rs | Socket, session ownership, cancellation and turn execution |
| paper-cli | main.rs, client.rs | Parse -p, call the daemon and print output |

**Check.** Build both binaries and inspect `cargo tree --workspace`. The CLI and generic UI must build independently of provider, tool and store implementations. Use Apache-2.0 for the workspace packages.

## 2. Fix the transcript contract before connecting a model

Use newtypes for SessionId, TurnId and ToolCallId. Keep provider call IDs intact for subsequent tool results. Define a stored envelope with a format version, session ID, per-session u64 sequence starting at 1, UTC timestamp, optional turn ID, event type and typed payload. Use the same serialized record for live notifications and journal reads. For example, the first text chunk of a turn could be stored as one line:

```json
{"v":1,"session_id":"ses_a","seq":4,"at":"2026-11-28T10:00:01Z","turn_id":"turn_a","type":"text.delta","data":{"text":"Checking the file."}}
```

Cover session creation and status, user prompt, turn start, text and reasoning deltas, tool start/completion, usage and terminal outcome. Record the tool name, call ID, arguments and bounded result so the fixture can reconstruct a tool exchange. Record cancellation as a terminal outcome with an interrupted flag. Keep partial text in preceding deltas. Credentials and auth headers stay outside serializable config and error types. Redact known credential values before writing tool output, diagnostics or events.

Implement `Journal::create`, `append` and `read_after` in paper-session. Have append return the assigned record after writing the complete newline-terminated JSON and flushing it. Create new session directories under the XDG state root, using the §11.5 fallback and a fresh ID per session. Give the session task exclusive write ownership. A failed append stops that turn before the next side effect and surfaces a storage error over IPC. In particular, persist tool.started before invoking a mutating tool.

**Check.** Round-trip a small checked-in JSONL fixture with prompt, text, tool exchange, usage and completion. Assert monotonic sequence, turn and call correlation, and suffix reads. Use temporary directories and stable fixture IDs. This fixture is the first M1 renderer input.

## 3. Prove the CLI to daemon path with a scripted turn

Run paperd in the foreground for M0. Bind the Unix socket from §15.1 in an owner-only directory, set socket mode 0600 and report address-in-use cleanly on a second start. Resolve config/state/runtime paths in one place. Implement newline-delimited JSON-RPC 2.0 with bounded input frames, request IDs, structured errors, and independent response and notification handling.

| Operation in order | Minimum contract |
|---|---|
| initialize, then initialized | Exchange client/server identity and protocol version using §15.2 |
| session.create | Accept an absolute cwd and optional model. Validate the directory, create journal and task, return session ID |
| session.attach | Register subscriber and capture snapshot with a sequence watermark in the same session operation. Send subsequent records above that watermark |
| session.prompt | Accept a nonempty prompt on an idle session, allocate turn ID and acknowledge acceptance. Reject a concurrent prompt as busy |
| session.cancel | Signal the active turn by ID. A late cancel must never cancel a newer turn |
| Connection close | Drop only this subscriber. A bounded queue that fills may disconnect the reader with an error in M0. M2 adds snapshot recovery |

Keep a daemon registry of session handles. A session task owns its state, journal and provider history. While it awaits provider or tool work, it must still accept cancellation and attachment. One implementation is a session task selecting between commands and a turn worker’s event channel, acknowledging journal writes back to the worker before tool dispatch. Keep socket writes in the client connection task so a stalled pipe cannot stall the session.

In paper-cli implement `-p/--print`. Send the invoking cwd, subscribe before prompting and handle notifications interleaved with RPC responses. Stream text deltas to stdout and flush them. Send errors to stderr, return zero for completion and nonzero for failures. Ctrl-C sends session.cancel and exits interrupted. Closing the client without cancellation leaves the turn running. If the socket is absent, print the foreground daemon start command.

**Check.** Inject a scripted Provider through the daemon constructor in a test. Run the compiled CLI against that daemon over a temporary Unix socket. Assert text, exit code, transcript and socket permissions. Drop the client halfway through a delayed reply and verify the journal still reaches completion.

## 4. Implement tools and the turn loop

Define `Provider::stream(CompletionRequest)` and the normalized events from §8.1–2. Build requests from instructions, session history, registered tool definitions and configured model. Keep provider wire structs private to the adapter. In paper-tools expose tool definitions and one dispatcher taking a call, session cwd and cancellation token. Use flat schemas with required fields and additionalProperties false. Validate arguments locally and return the §10.2 ok/data/error envelope, with a stable error code and readable message.

| Tool | Arguments | Success and failure behavior |
|---|---|---|
| fs.read | path, optional start_line and limit | Return numbered lines and explicit truncation. Reject invalid ranges |
| fs.write | path, content | Write a temp file in the destination directory, preserve existing mode on replacement, rename atomically |
| fs.edit | path, old_string, new_string | Reject empty, absent or ambiguous matches. Replace exactly once through the atomic writer |
| shell.run | command, optional timeout | Run in session cwd. Capture exit status and bounded output. Default to 120 seconds and 30,000 characters. Drain stdout and stderr concurrently even after the readback cap |

Resolve relative paths against the session cwd and support absolute paths per §10.2. Treat shell calls as mutating. Run them in their own process group, cancel the group on timeout or user cancellation and reap the child. Keep provider secrets out of the child environment. Tool timeouts/errors become structured results available to the model. User cancellation terminates the turn.

For each accepted prompt, append the prompt and turn start, then run at most 50 provider rounds by default. Stream deltas as they arrive. Gather complete tool calls until the response ends successfully, retaining the assistant message and its call IDs. Validate and execute calls in emission order for M0. Append each result and feed it back with the matching call ID on the next round. A malformed argument object yields a tool error. An incomplete provider stream ends the turn without dispatching its buffered calls. A final response ends the turn once. Record distinct outcomes for success, cancellation, step limit and provider failure, then clear the active turn.

**Check.** Script a read → edit → shell check → final response. Assert the next request contains each correlated result. Exercise atomic write, duplicate edit matches, nonzero shell exit, capped output, cancellation of a shell with a child process, and the step limit using a smaller injected limit.

## 5. Connect the DeepSeek adapter

Load provider URL and model from §16.3 config, using the DeepSeek defaults in §8.5 and §8.7. Resolve the configured API-key environment variable inside paperd. Use a local HTTP server in tests. Verify the documented endpoint, model alias and wire fields against the service before the live check.

Implement the OpenAI-compatible streaming chat adapter. Parse SSE across arbitrary HTTP chunk boundaries. Track tool-call fragments by choice and call index and assemble the ID, function name and argument text before emitting a normalized call. Map reasoning, text, usage, stop reasons, protocol errors and stream termination. Preserve assistant/tool message ordering and reasoning fields required for subsequent DeepSeek tool rounds. Apply schema sanitization on request construction per §8.8. For unsupported constructs that cannot be rewritten faithfully, report a deterministic schema error identifying the tool.

Enforce configurable stream idle timeout and cancellation during connection, streaming and backoff. Retry eligible 429/5xx responses with exponential backoff and jitter up to three total attempts. Once a response has exposed deltas, surface stream failure with partial output preserved. Keep authorization and raw HTTP dumps out of errors.

**Check.** Feed fragmented SSE with interleaved tool arguments, Unicode text, reasoning, usage, and a final marker through the actual HTTP adapter. Inspect outgoing tool history and sanitized schemas at the mock server. Cover abrupt EOF, stalled streams, deterministic 4xx, and a 429 followed by success.

## 6. Demonstrate and hand over M0

Add an integration scenario that starts the real paperd binary with temporary XDG directories and a local scripted DeepSeek HTTP endpoint. Wait for the socket handshake with a deadline. Run the real paper binary in a temporary repository, assert the edited file and shell result, compare live output with the transcript, then stop the daemon and reap test processes. This exercises config loading, the socket, journal, HTTP adapter and tools together. Include a malformed call followed by model recovery and a separate cancellation case. Run it in CI without external network or real keys.

For a manual smoke test, build with `cargo build --workspace`. Start `target/debug/paperd` with the daemon’s DeepSeek credentials configured. From a disposable directory containing a note.txt file with one line reading “draft”, run the built paper binary by absolute path with `-p 'Read note.txt, replace draft with ready, verify it with a shell command, then report the result.'` Verify its contents and the tool result events under the session state directory. Report the tested model, success or failure and any service prerequisite alongside the CI results. A passing mock run and a passing live run are separate pieces of acceptance evidence.

M0 is ready for M1 when both binaries work through this entry point, the credential-free suite passes, and the transcript fixtures contain enough information to identify a prompt, assistant reply, tool call, result and interrupted turn. Track the live check explicitly if credentials are unavailable. SQLite indexing, crash resume/fork, full CLI lifecycle commands, the VGE sheet, scheduling, claims and additional providers retain their later milestones in the roadmap.
