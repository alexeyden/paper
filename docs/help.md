# Paper manual

On Linux, install Rust, Make, a C compiler and the system build tools.
Install Paper.

```sh
git clone https://github.com/alexeyden/paper.git
cd paper
make install
export PATH="$HOME/.local/bin:$PATH"
```

In Veter, change to the directory you want to work in and run `paper`.
Paper starts `paperd` automatically if needed.
Choose **New session** or any saved top-level session, newest first.
Type to filter by name, session ID, directory, or model. The same search works
in `/resume`. Use the wheel, arrows, Page Up/Down, or Home/End to navigate.
Press Enter to open the selection. Esc clears the search, then closes the picker.

To start a new session directly, run `paper --name NAME` or pass another session setting.
Enter `/login` to continue with ChatGPT or enter an OpenAI, DeepSeek, Kimi, or local server
API key. Choose a model and check its billing mode. Type a prompt and press Enter.
For example, ask Paper to summarize the files in the current directory.

## Slash commands

Type `/` at the start of the prompt to browse commands. Type a few letters
to filter them, then use Up and Down to select. Tab fills in the selection.
Enter executes an exact command or fills in a suggestion for you to check.
Type a space after a command to see argument choices or a usage hint.
Esc closes the menu and keeps your draft.

Paper keeps unknown commands in the editor even with the menu closed.
Use `//example` to send `/example` as text. Paths like `/tmp/example.rs` go
through as ordinary prompts. The `/skill NAME [TASK]` command intentionally
sends your request to the model with the selected skill.

## Sheet keys

- Enter submits. During a turn, Enter queues your message for the next turn.
  Queued messages run in submission order and survive a daemon restart.
  Ctrl+J inserts a newline.
- In the prompt, Ctrl+A/E move to the start or end of the line, Ctrl+B/F
  move one character, and Alt+B/F or Ctrl+Left/Right move by word.
  Alt+D or Ctrl+Delete deletes forward by word. Ctrl+W or Alt+Backspace
  deletes backward by word. Ctrl+D deletes the next character. Ctrl+U/K
  delete to the start or end of the line.
- `/theme` toggles dark and light mode. Use `/theme dark` or `/theme light`
  to choose directly. Paper updates this sheet and saves your choice for new sheets.
- Tab completes an `@file` path or switches to the transcript.
- The wheel and Page Up or Page Down scroll. With the transcript focused,
  Up/Down or `j`/`k` scroll one line, Ctrl+U/D scroll half a page, and `g`/`G`
  jump to the first or latest entries.
- Click a link, picture, or diagram to open it. In Veter, press
  Ctrl+Shift+F and type its jump label to open it from the keyboard.
  Right-click or hold Alt while typing the label for more actions, including
  copying the URL or path. Use arrows and Enter to choose, or Esc to close.
  Over SSH, files and pictures open the menu automatically. View Markdown
  in `vmd`, edit text in `nvim`, or send a copy to the desktop with `vsend`.
  For pictures, diagrams, and video files, choose **View in vplay** (`v`).
  Press `q` in the viewer to return to your draft.
- Ask for an [`ascii` block](#drawing-in-the-sheet) for a memory layout, simple
  boxes, or a digital timing trace with discrete steps.
- Ask for a Mermaid diagram to visualize a workflow or interaction. Paper
  renders completed `mermaid` code blocks locally. Ctrl+F reveals matching
  source. If a diagram cannot render, its code stays visible.
- Inline equations render inside prose with `\(x_i\)` or `$x_i$`.
- Display equations render in `\[ ... \]` or `$$ ... $$` on their own lines,
  or in fenced `math` and `latex` blocks. Ctrl+F searches the TeX source.
- Ask for a `vplot` block for a graph, continuous trend, or technical sketch.
  It can draw geometry, optics, and transformations without axes.
  Paper renders the JavaScript as a local PNG. Ctrl+F searches the source.
  Run `vplot --reference` for the plot and canvas APIs.
- Long sessions open at the latest entries. Scroll up to load earlier history.
  Paper prepares two screens beyond each viewport edge and fetches the next
  history window before the boundary. With the transcript focused, Home jumps
  to the first entries and End returns to the latest. Search can find matches
  across pages.
- The sheet fills the pane by default. With the transcript focused, press
  `w` to toggle a narrow reading column.
- Agent updates, agent results, schedule events, and monitor events start collapsed.
- Running tool calls show their names and argument previews in the sheet.
  Consecutive reasoning and tool rounds between visible replies share one
  collapsed activity summary such as “Thought for 12s, read 3 files, ran 1
  shell command.” Thinking time and calls accumulate across the group.
  Reasoning without tools is a thought-only activity rather than a separate
  disclosure.
- With the transcript focused, Ctrl+F opens search. Use Down or Enter for the next
  match, Up for the previous match, and Esc to close search and keep your draft.
- Esc closes dialogs or cancels an active turn. Press Ctrl+C twice or use
  `/quit` to close the sheet. The daemon continues running.

## Local images

With a vision-capable ChatGPT or OpenAI model, put `@` before a local image
path to attach it. Tab completes relative paths. Use double quotes after
`@` for paths with spaces.

```text
What caused the error in @./screenshot.png?
Compare @before.jpg with @"screenshots/after edit.webp"
```

Paper reads files on the machine running paperd. Relative paths start in the
session working directory. Absolute paths and `~/` also work. A plain path
stays text. The model can use `view_image` to inspect a local file by path,
including a file created by a tool.

Paper sends decoded pixels to the selected provider. Attach up to four PNG,
JPEG or WebP files per prompt, each up to 10 MiB and 8192 pixels per side,
subject to decoder memory limits. Paper scales the longest side to at most
2048 pixels and strips file metadata. The encoded PNG must fit in 10 MiB.
Session history stores the prompt and tool activity. To inspect pixels again
after a turn or a resumed question, reattach the file or ask Paper to reopen it.

## Sign-in, models and billing

`/help` opens this manual. `/login` adds credentials. `/auth status` shows
credential availability. For browser sign-in, copy the URL from the sheet
with Enter and open it in your browser. API keys are entered in a masked
field. Use `/auth login ACCOUNT` to renew a particular ChatGPT account,
`/auth logout ACCOUNT` to sign it out, and `/auth cancel` to cancel a login
started with `/auth login`. Esc cancels browser sign-in started in this
sheet with `/login`.

Open `/model` to choose a model, provider, account and billing mode. On the
welcome screen, `/model` lists available models for a saved ChatGPT account. An
API key uses the provider's API billing. Continue with ChatGPT uses the
selected ChatGPT plan account. Signing in during an existing session
leaves its selection in place until you change it with `/model`.

Use `/effort` to show the session's reasoning effort. Set it with `/effort low`,
`/effort medium`, `/effort high`, or `/effort max`; `/effort default` restores
the model's default. The setting is saved with the session and changes require
an idle session. Kimi maps `medium` to its supported `high` level. Other models
may reject levels they do not support.

Use `/preset` or press P in the session's `/model` picker to choose main and
subagent models together. Apply a preset by name with `/preset NAME` while
idle. The status panel adds a star when you override the main model or
effort. Child routes retain their own models and effort levels. Resuming the
session or using `/new` keeps those choices. Use `/preset off` to return to
global child routing and keep the current main model and effort.

## Sessions and agents

Use `/new` to start another session with the current model and account.
Use `/fork` to continue with the current history in a separate session.
Use `/fork NAME` to give the copy a name. The original stays available via `/resume`.
Use `/new NAME` to name it or `/rename NAME` to rename the current session.
The right side of the status bar counts active subagents, running monitors
and scheduled actions (including one-time jobs). Narrow panes use A, M and C.
Open Overview with Ctrl-T to see the individual tasks under Background.

Session pickers hide spawned subagents. Use `/agents` to find them.
Use `/resume` to browse, or
`/resume SESSION` to reopen one. In either session picker, select a saved
session and press Delete. Check its name and ID, then press Enter to delete
it permanently or Esc to cancel. Close any open sheets for that session and
let active work finish before deleting it.

Use `/agents` to find a peer, or enter
`@agent:SESSION Review the changes` to send a message. Paper can delegate
work to child sessions with restricted tool access when you ask it to.
Delegated agents may run for up to 50 rounds and are prompted to reserve
the last one for their report.

Questions appear directly in the sheet. Click a choice or use ↑/↓ to
highlight it. For multiple selections, click or press Space to toggle each
choice. For text questions, type in the highlighted field. Enter confirms
each answer and sends the set after the final question. Esc cancels the turn.
Use the wheel or Page Up and Page Down to review the conversation.
Your prompt draft returns when the question closes.
You can also answer from another terminal.

```sh
paper ls
paper attach SESSION
paper logs SESSION --tail 20
paper fork SESSION --at 12
paper answer SESSION QUESTION_ID '["answer"]'
paper kill SESSION
```

Fork from an event sequence listed by `paper logs`. `paper kill` archives
the session and cancels its turn. Explicit resume reopens it.

## Moving a session between machines

Let the current turn finish, then save a snapshot on the source machine.

```sh
paper export design ~/design.paper
```

The archive includes conversation and tool history, session notes, saved
images and vplot sources. Add `--include-draft` to include the active Markdown
draft. Paper restores it as a private copy inside the new session. Export
refuses to overwrite an existing file.

**The archive is compressed but unencrypted.** Prompts, notes and tool
output can contain secrets. Transfer it securely and only import archives
you trust.

On the other machine, install the same version of Paper, configure your
provider and copy or check out your workspace separately. Remember to bring
uncommitted changes. Then import and attach using the new session ID.

```sh
id=$(paper import ~/design.paper --cwd ~/src/project)
paper attach "$id"
```

The working directory defaults to the current directory. Use `--name NAME`
to choose a new title. Paper adds a suffix if the title is taken. Each
import creates an independent session. To bring work back, export again
and import the newer snapshot. Paper does not merge histories.

Provider credentials, project memory, child sessions and schedules stay on
the original machine. Unfinished turns and monitors are interrupted in
the copy. Active goals do not restart.

From the sheet, use `/export design.paper` or
`/export --include-draft design.paper`. Use `/import design.paper` to
create a copy in the current session's working directory, then follow the
`/resume` hint. Relative paths start in that working directory.

## Project instructions and skills

Paper can save durable project decisions for future sessions in the same Git
repository, including sessions in subdirectories and linked worktrees. The
model sees a short index and reads relevant notes on demand. Use
`/remember TEXT` to save a note yourself, `/memory` to review saved notes, and
`/forget ID` to remove one. A repository can hold up to 32 notes of 512 bytes
each. To disable automatic saves, set `auto_save = false` under
`[project_memory]` in Paper's config and restart the daemon.

Paper reads `CLAUDE.md`, `.claude/CLAUDE.md`, and `CLAUDE.local.md` from
the working directory and its ancestors. When it finds none, it looks for
`AGENTS.md` and `.claude/AGENTS.md`. Relative imports such as `@AGENTS.md`
are included once. Reading a file in a project subtree loads the applicable
instructions for that subtree into the next model request.

Use `/skills` to see the available skills and `/skill NAME [ARGUMENTS]` to
invoke one. Paper looks for `<name>/SKILL.md` under `~/.claude/skills/`,
`${XDG_CONFIG_HOME:-$HOME/.config}/paper/skills/`, and `.claude/skills/`
in the working directory and its ancestors. Project skills take precedence
over personal skills with the same name. The model can load supporting
files by paths relative to the skill directory.

## Background work

```text
/cron once 2027-01-15T15:00:00Z Check the repository
/cron add 0 9 * * 1-5 --tz=Europe/Berlin | Check the repository
/cron list
/cron delete ID
/monitor start build | make build
/monitor watch download | tail -f download.log
/monitor ws feed | ws://localhost:9000
/monitor list
/monitor cancel ID
/tasks
/goal set --budget=10000 Audit the repository
/goal get
/goal complete
/goal clear
```

Use `/tasks` to see running and recent background tasks. Select one and press
Enter to inspect its command and recent output. Each task has its own vstatus
item in supported panes when `vstatus` is installed on Paper's host.

To report transfer progress, a monitored command can print
`PAPER_PROGRESS {"bytes":30,"total":100}` on its own line. Omit `total` for an
indeterminate transfer. The assistant can also report observed counts using
the monitor's task ID. The task list and vstatus use the same progress.

When starting a monitor, the assistant can set `max_runtime_secs`,
`inactivity_timeout_secs`, or both. The runtime limit includes retries.
Subprocess output, WebSocket data messages, and advancing progress restart
the inactivity timer. The first limit reached stops the monitor, and
`/tasks` shows which limit expired.

Paper wakes the owning session once when a monitored command completes or
fails. For a long-lived watcher, use `/monitor watch` or set
`completion = "signal"` in the monitor tool call. A watcher can report the
watched task's outcome by emitting `PAPER_COMPLETE {"ok":true}` with an
optional `detail` field. WebSocket watchers use this mode by default.

Schedules and monitors keep running when a sheet detaches. For recurring
schedules, add `--catch-up` before the pipe to run one missed occurrence
after a daemon restart.

## Usage and limits

Paper records every response's token usage per account, model and day.
`paper usage` (optionally `--days N`) prints fresh, cached and output tokens
plus the latest provider quota snapshot. Use `/usage` or `/usage DAYS` in the
sheet to read the same report and provider limits without leaving the session.
`session.info` carries the same data for one session.

A turn has no round limit by default. To cap the model's tool rounds per
turn, set a positive `defaults.max_steps` in the config and restart the
daemon; set it to `0` to remove the cap. A configured cap applies to new
daemon turns after the restart.

Long turns are compacted as they run: older completed tool rounds are replaced
by a summary while the latest round and its tool results are kept. A turn that
fails after becoming too large is split into its committed rounds, so the next
prompt can summarize it rather than failing again.

ChatGPT plan limits come from provider response headers and appear after a
plan-billed request. Kimi subscription limits are fetched live from the Kimi
Code endpoint and list its 5-hour, 7-day and monthly windows.

ChatGPT plan quota is shared with Codex, Work and other agentic surfaces. By
default, children spawned from a plan-billed session go to an API-key route
(DeepSeek in the stock configuration) instead of the plan. Configure
`[agents]` in `config.toml` to change child routing, spawn caps, the default
child token budget, and the number of concurrent plan requests. When a
plan-limit failure is seen, Paper fails plan-billed turns fast until the
provider reset time (or `exhaustion_cooldown_secs`) instead of retrying into
the wall. `[limits] plan_weekly_fresh_tokens` can cap Paper's own weekly
share; it cannot see traffic from other clients.

Each parent can run eight children concurrently and spawn 16 per turn by
default. Set `max_concurrent_children` and `max_children_per_turn` in
`[agents]` to change those limits. Each child has a `default_child_token_budget`
of 1,000,000 uncached input and output tokens. After reaching 90%, a child
can make one more request without tools to report its findings, even when
the last round took it over budget.

## Headless use and recovery

```sh
paper -p 'Summarize the README'
paper -p 'Continue the review' --resume SESSION --output-format json
paper -p 'Check the build' --output-format stream-json
paper auth login deepseek --mode api-key
paper auth login kimi --mode api-key
paper auth login local --mode api-key
paper doctor
paper config get ui.theme
paper config set ui.theme dark
paper daemon status
```

Use `paper --help` for command-line syntax. Bare `paper` requires a VGE
terminal and exits with status 1 when its input or output is redirected.
Pass the prompt as a `-p` argument for pipes and scripts.

If startup fails, enter `/retry` to try the original session settings again.
After an upgrade, restart with `paper daemon stop` and `paper daemon start`.
Paper restores waiting questions on restart. Review any tool reported
as having an unknown outcome before retrying it.

## Session notes

Use `/notes` to open a Markdown notebook beside the conversation. Try asking
“Keep the test machine address and our remaining checks in the notes.”
Paper saves the notebook with this session, separately from your workspace
draft and project memory. Hiding it with `/notes` keeps it available to the
model. When a draft is open, click **Draft** or **Notes** to switch tabs.
The document remains the active drafting target.

- `/notes edit` opens the file in `$EDITOR` (defaults to `nvim`). Save and
  quit to return. The model cannot change notes through its notes tool while
  this editor is open.
- `/notes export docs/handoff.md` creates a Markdown copy relative to the
  session working directory. Choose a new filename. Existing files are safe.
- Focus the pane with Shift+Tab or Ctrl+G, use Ctrl+F to search and `t` for
  the outline. Each tab keeps its own reading position while you switch.

The model can read and edit notes with `notes.read` and `notes.edit`. Once
enabled, Paper asks it to keep confirmed facts, decisions and open tasks
current. It includes the first 4 KiB of notes with each new turn, even after
context compaction. The model can read the rest on demand. Keep notes under
32 KiB and leave out secrets. The contents can be sent to your model provider.

## Drafting a document

Use `/draft docs/design.md` to open a Markdown file beside the conversation.
Paths are relative to the session directory and may contain spaces. Paper creates
missing directories and an empty file. The preview accepts UTF-8 files up to 2 MiB.
You can edit the file in another editor while Paper is open.

Ask for revisions to have the model edit the file and summarize changes in chat.
You can also discuss an idea before deciding whether to include it.
Paper selects the active document at the start of each turn.

- Scroll either pane with the mouse wheel. Click the document or press Shift+Tab or Ctrl+G
  to focus it. Use arrows, Page Up/Down, Home/End or j/k and g/G.
- Press `t` or Ctrl+T in the document, or click its header, to open the outline.
  Type to filter headings. Use arrows and Enter or click a heading to jump.
  Esc returns without jumping. Ctrl+T in chat still opens Overview.
- Press Ctrl+F in the document to search. Enter advances and Up goes back.
  Esc exits search. Tab or Esc returns to the prompt.
- Use `/draft width 60` to give the document 60% of the screen (25–75).
  Both panes need at least 24 columns. Overview temporarily replaces the draft.
- Use `/draft` to hide or show the preview. Editing stays active while hidden.
  Paper remembers the file, visibility and split for this session.
- Use `/draft close` to stop drafting. The file stays on disk.

## Drawing in the sheet

Ask the model to use the `vplot` tool for graphs and illustrations. Paper
checks the script before returning an image link. The model can correct
errors and retry. Plot links belong to the session. In an active draft, have
the model put each link on its own line using the file tools. Paper saves the
editable JavaScript in the document so you can move it to another session.

### ASCII diagrams

Ask for a fenced `ascii` block. Paper traces connected strokes directly in
Veter and fills closed boxes. For example, try this request.

> Show a producer, a queue and a consumer as an ASCII diagram with arrows.

````markdown
```ascii
+----------+      +-------+      +----------+
| Producer |----->| Queue |----->| Consumer |
+----------+      +-------+      +----------+
```
````

Use spaces for alignment. Both ASCII and Unicode box borders work. Keep
arrowheads attached to their shafts. Paper can align an isolated border
with nearby walls up to two columns away. Single-line traces like
`__/‾‾\__` and `====XX====` also work. Other marks can remain as text.

Ctrl+F searches the original source. Unfinished fences and blocks without
recognized strokes stay as code. The preview limits are 16 KiB, 240 columns,
96 lines and 256 commands. Untagged code blocks stay unchanged.
