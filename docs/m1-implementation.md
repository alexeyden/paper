# M1 implementation handoff for Sol

Deliver an interactive Linux session in Veter. With paperd running, the user launches `paper`, types a prompt, watches Markdown and tool results stream onto the sheet, scrolls back while work continues, and cancels a turn without losing its partial reply. A second prompt works in the same session. Closing the sheet detaches the client. Existing scripts using `paper -p` keep their stdout, exit codes and cancellation behavior.

Budget 3–4 full-time weeks per the [roadmap](implementation-plan.md). Aim for fixture-to-PTY rendering in week one, layout and navigation in week two, and the live composer and integration in week three. Reserve the remaining time for host compatibility, visual review and performance fixes. Slice checks below are implementation gates. The [specification](spec.md) §§7, 14–16 defines product behavior.

## 1. Prove a frame reaches Veter

Start with a clipped sheet and composer containing fixture text. Run the actual CLI on a PTY and establish that the host accepts a frame before building the Markdown renderer. The reference checkout inspected for this plan is Veter revision `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1`. Its wire crate is in `protocol/vge`. Pin a reproducible source and commit the lockfile. A clean Paper checkout must build without an adjacent Veter tree. Verify licensing and attribution for any adapted source, including the test harness. The inspected checkout has no top-level LICENSE file. Record the applicable terms before copying helpers, or implement them from the protocol description.

| Package | Suggested modules | Responsibility |
|---|---|---|
| paper-ui | sheet, markdown, layout, viewport, paint, theme | Generic block content, cell measurement, hit regions and VGE draw commands. Keep terminal I/O and Paper event types in their owning crates |
| paper-blocks | transcript, tool | Project paper-core records into blocks, status and usage summaries |
| paper-cli | client, interactive, terminal, input, composer | Own IPC, terminal mode, input focus, image I/O, clipboard, and frame scheduling |
| paper-core | config | Add defaulted UI settings for light/dark theme and content width per §16.3. Load these without requiring provider credentials in the CLI |

Use one terminal reader for VGE responses and keyboard/mouse bytes. Probe once with a deadline, retain unrelated input received with a reply, and carry cell metrics and advertised limits into drawing. Use a terminal guard to restore terminal attributes, cursor and mouse reporting on normal exit, failed startup and handled termination. Give each view its own nonempty element/image prefix. Delete its elements and drop its images on cleanup. Keep a single terminal writer so input acknowledgements, graphics and clipboard output cannot interleave at the byte level.

**Check.** Adapt the PTY pattern in Veter’s tools/vmd/tests/session.rs. Set character and pixel dimensions, answer the probe, decode the emitted envelopes and replay through the host engine in a test-only harness. Assert visible page and composer, correct clip and draw order, and cleanup of only Paper’s resources. Test probe timeout and terminal restoration. Use a short diagnostic pointing to `paper -p` on an unsupported terminal. Headless invocation skips probing entirely.

## 2. Make snapshot and live events produce the same sheet

Define a reducer in paper-blocks, for example `Transcript::apply(&Record)`. It owns session/turn state and a mapping from tool calls to blocks. Give each block a reproducible ID derived from the session and its first record sequence. Keep that ID through updates. Use ordered blocks plus direct lookup for mutable blocks. The M0 fixture at `crates/paper-session/tests/fixtures/m0.jsonl` can be included as test data without a dependency on paper-session.

| M0 record | Projection |
|---|---|
| session.created, session.status | Update cwd, model and daemon status in view metadata |
| user.prompt, turn.started | Append the user leaf once and track the turn ID |
| text.delta, reasoning.delta | Append to the corresponding active content. Show reasoning in a labeled disclosure. Preserve ordering when a tool separates two assistant passages in one turn |
| tool.started, tool.completed | Create one tool card and update it by turn and call ID. Show arguments/result on expansion. Default successful results to collapsed and expand errors |
| usage, turn.completed, turn.failed | Update usage, finalize live cards and clear the matching active turn. Keep partial text and show the interruption or error from the terminal event |

Apply events through the snapshot watermark, then consume contiguous live sequences. Suppress duplicates already applied. Surface a sequence gap or disconnect in the view and stop presenting the sheet as current. M2 owns durable recovery. M0’s CLI prepare method currently returns only the watermark. Extract a shared typed attach result that also carries the snapshot records. Reuse the existing RPC frame reader, request IDs and notification queue. The M0 daemon emits idle before the terminal event; retain the pending turn until its matching terminal record arrives.

**Check.** Feed the checked-in fixture as a whole, one record at a time and split at every possible snapshot boundary. Compare IDs, content, order and terminal state. Add a fixture with two tool calls, post-tool assistant text and an error. Reapplying a snapshot must never double a prompt or create two cards for one tool.

## 3. Lay out and paint a static transcript

Implement a Markdown block tree with pulldown-cmark and a pure layout pass parameterized by wrap width, cell metrics and theme geometry. Have layout return positioned runs, heights and hit regions in a consistent unit. Convert to device coordinates at paint time. Start with paragraphs, h1–h6, emphasis, lists, quotes and links, then add fenced code plates, inline chips and wrapped tables with numeric cells aligned right. Use unicode-width cell counts. Test combining characters, double-width glyphs at the final column, long words, empty lines and narrow panes. Preserve original text for copy when display is elided.

Implement the §14.4 light/dark tokens, scaled headings, rules and layered low-alpha deckle shadows. Use reported metrics and a clipped page area above fixed chrome. Keep the sheet and chrome element IDs stable. Honor host text, command and image limits while assembling each frame. A large visible block must still show its visible rows.

Resolve local Markdown images against the session cwd. Decode with size limits, preserve aspect ratio and upload visible assets using a supported encoding. Cache by asset identity and release evicted resources. Render alt text for missing, invalid or unsupported images. For M1, local files and fixture assets are the proposed image scope. Defer remote retrieval policy.

**Check.** Add decoded command goldens with fixed metrics and deterministic IDs for headings, code, a narrow table, image placement, and the same tool card in collapsed, expanded and failed states. Include a tiny local image and a decode failure. Compare light and dark output and verify the host accepts the resulting command stream.

## 4. Keep the reader anchored while the transcript changes

Represent scroll as an absolute em offset and the reading anchor as a block ID plus offset inside it. Track per-block height estimates and cumulative offsets so finding visible blocks does not require laying out the full transcript. Measure visible blocks plus small overscan, correct the estimates, then restore the anchor before painting. Cache layout by block revision, wrap width and metrics. On resize invalidate affected measurements lazily. Clamp the offset when the anchored block shrinks, and follow the end only if the reader was following it before the change.

Handle wheel, j/k, PgUp/PgDn, Ctrl-U/D, g/G and a thin scrollbar in sheet focus. Click or Enter on a focused disclosure toggles it. Keep collapse choices in the active view keyed by block ID. M2 adds durable UI state. Keep the streaming assistant passage expanded. Combine incoming deltas before parsing its Markdown on a 30–60 Hz dirty-frame timer. Flush the last update on turn completion. Apply every sequenced event even when several events share a frame. Reuse unchanged layouts and issue UpdateCommands on existing elements.

**Check.** Drive a synthetic long transcript with a deterministic clock. Count Markdown parses, measured blocks and frame submissions. A burst of 100 deltas in one tick should yield one active-block parse and at most one paint for that tick. A steady scroll through 10,000 blocks should measure the visible range and overscan. Verify the anchor across streamed text, an image acquiring height, collapse above the viewport and resize. Record the workload, counters and measured times for M6.

## 5. Connect the composer to a live session

Make the Clap prompt optional and dispatch bare `paper` to interactive mode. Use the M0 daemon handshake, create and attach path for a new session. A successful probe and attach lead to an empty sheet with a focused composer. Keep daemon startup explicit as in M0. Separate socket reading from rendering so waiting for a prompt acknowledgement or a frame deadline cannot freeze keyboard input. Drive pending, busy, cancelling and idle states from correlated request IDs and daemon events. Prevent a double submit while acknowledgement is pending. Keep the draft if the daemon rejects the prompt.

Implement cursor movement on UTF-8 boundaries, multiline paste, history with draft restoration, Shift+Enter for newline and Enter for submit. Distinguish composer and sheet focus explicitly, for example with Tab. Sheet navigation keys must remain ordinary text in composer focus. Use a drawn VGE caret and keep focused input visible on resize. Implement block and code copy through an explicit user action using OSC 52 with encoded text. Render transcript text as data through VGE, including strings containing terminal control characters.

Esc cancels the matching active turn. Handle the interval between sending a prompt and learning its turn ID using the M0 cancellation logic. A double Ctrl-C exits the interactive sheet and detaches. Keep the headless single-interrupt behavior and its bounded waits. Implement /quit and /new using existing operations. Wire cwd-relative @file completion to the composer. Session pickers/resume, schedules, goals, agent mentions, question modals and provider/auth controls follow their daemon milestones. Show only commands that work.

**Check.** Use a fake daemon for delayed acknowledgements, notices interleaved with RPC responses, busy errors and connection loss. On a PTY submit two prompts, cancel one before acknowledgement, paste multiline Unicode text and copy a code block. Verify request counts, turn IDs, draft behavior, clipboard payload and terminal cleanup. Run all existing headless tests, including startup interruption.

## 6. Verify the release path

Extend the M0 binary integration setup with an interactive PTY client. Start the real paperd against a local DeepSeek-compatible fixture, launch the real paper binary with no arguments and answer its VGE probe. Have the model read and edit a temporary file, run a shell check and stream a final Markdown reply. Inspect the host’s rendered state while the client is alive. Check the edited file and compare the visible transcript with journal sequence and tool-call IDs. Close the sheet during a separate delayed turn and verify that the daemon journals completion.

Run formatting, the locked all-targets build and the locked workspace tests from a clean checkout. Inspect normal dependency edges with cargo tree for paper-ui and paper-cli. Keep vge-ui, vmd and veter-host outside both runtime graphs. Put host replay in the CLI integration test’s development dependencies or an isolated test harness. Keep the credential-free PTY scenario in Linux CI.

**Manual acceptance in Veter.** Start paperd, open bare paper and submit a prompt that produces a heading, table, code block and tool call. Scroll up during streaming, resize, expand a tool result, copy code, return to the bottom and submit another prompt. Cancel it, confirm partial text remains, then exit. Check the terminal accepts ordinary input afterward. Record the Paper and Veter revisions, terminal size, theme and any visual or input defect. Report the real-host check separately from fixture results.

M1 is complete when that interactive workflow works in Veter, host replay and the headless regression suite pass, and the long-transcript measurements show bounded visible layout and frame batching. Its outputs for M2 are the stable block IDs, snapshot reducer, view preferences keyed by block ID and a tested attach boundary.
