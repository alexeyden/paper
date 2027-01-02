# Paper

**Veter is the wind. Paper is the sheet.**

Paper is an open-source, local-first AI agent harness for [Veter](https://github.com/alexeyden/veter). It is a Claude-like CLI that renders its conversation as a paper-like sheet through VGE, backed by a long-lived session daemon. It supports GPT, DeepSeek, and Kimi K3.1 Pro models, background sessions, durable scheduling, and first-class inter-session messaging with subagents.

**Status:** Linux sessions in Veter and headless turns support detach, restart, resume, fork, and [transfer between machines](docs/help.md#moving-a-session-between-machines). See the [specification](docs/spec.md) and [long-term implementation plan](docs/implementation-plan.md).

## Run Paper on Linux

Install a stable Rust toolchain with Cargo, GNU Make, and a C compiler and
linker (on Debian or Ubuntu, install `build-essential` and `ca-certificates`).
Paper builds SQLite and QuickJS from source and uses rustls for TLS.

```sh
git clone https://github.com/alexeyden/paper.git
cd paper
make install
export PATH="$HOME/.local/bin:$PATH"
paper
```

Run the last command in Veter, from the directory you want Paper to work in.
Paper starts `paperd` automatically if needed.
The startup picker and `/resume` list all top-level sessions. Type to search by name, ID, directory, or model. Scroll with the wheel, arrows, Page Up/Down, or Home/End. Enter opens the selection. Esc clears the search, then closes the picker.

Type `/help` to read the [built-in manual](docs/help.md) and `/login` to choose
ChatGPT plan sign-in or enter an OpenAI, DeepSeek, Kimi, or local server API key. Pick a model
and review the billing mode before submitting your first prompt.

`make install PREFIX="$HOME/my tools"` installs `paper`, `paperd`, and `vplot` in
`$HOME/my tools/bin`. You can override `BINDIR`, stage under `DESTDIR`, or
choose a build directory with `CARGO_TARGET_DIR`. Reinstalling replaces the
executable files. A running daemon keeps serving from its existing executable
until you explicitly run `paper daemon stop` and `paper daemon start`.

Enter submits a prompt and Ctrl+J inserts a newline. Tab switches between the composer and transcript, or completes an `@file` path in the composer. In the transcript, use the wheel, arrow keys, Page Up and Page Down to scroll. Press `w` to toggle between the full pane width and a narrow reading column, and Ctrl+F to search. Press Ctrl+T to toggle Overview, which lists the conversation, running monitors, and scheduled commands. Type to filter requests, responses, and headings. Use the arrows or Page Up and Page Down to move, and press Enter to jump. Tab switches between the sheet and the table of contents. The mouse wheel scrolls the pane under the pointer. Esc closes the panel. Click a Markdown link or picture to open it in your default application. In Veter, press Ctrl+Shift+F (the default hints shortcut) and type the label on a link or picture. Linked pictures follow their link. Esc cancels the active turn and keeps its partial reply. `/new` opens a new session. `/fork [NAME]` opens an independent copy of the current session. `/resume` lists stored sessions, and `/resume ID-or-name` opens a specific one. `/quit` or two presses of Ctrl+C close the sheet.

With a vision-capable ChatGPT or OpenAI model, try `Explain @./screenshot.png`
or `Compare @before.jpg with @"after edit.webp"`. Paper can also inspect local
files using `view_image`. See [local images](docs/help.md#local-images) for limits.

Right-click a link or picture to see its actions. From the keyboard press Ctrl+Shift+F, then hold Alt while typing its label. Choose with arrows and Enter, click a row, or type the shortcut shown beside it. Esc dismisses the menu. Copy URL and Copy path use the terminal clipboard.

Use matching Paper and Veter builds. Veter opens HTTP(S) links in your desktop browser. For local files and full-resolution pictures, Veter asks before opening a path on your computer. When Paper sees SSH environment variables, clicking a file or image brings up its menu. Choose **View in vplay** (`v`) for pictures, diagrams, and video files. View Markdown with `vmd`, edit text with `nvim`, or choose **Open on desktop** to send a copy using `vsend`. Install these tools on the machine running Paper. Exit the viewer or editor to return to the same draft. Edits to a transferred copy stay on the desktop.

Ask for a fenced `ascii` block to trace aligned boxes, arrows, and timing diagrams. Paper paints these directly in Veter. See the [drawing syntax and example](docs/help.md#drawing-in-the-sheet).

Use `/notes` for a session notebook alongside the chat. The model can keep
working details and tasks current across context compaction. You can switch
between Notes and Draft, use `/notes edit` to make your own changes, or
`/notes export handoff.md` to save a copy. See [session notes](docs/help.md#session-notes)
for what the model receives.

For graphs, geometry, and transformations, ask the model to use the `vplot`
tool. It validates JavaScript and returns diagnostics for the model to correct.
On success it returns a Markdown image link and any layout warnings. Paper
keeps the validated source in session artifacts, including in forks, and
renders the preview in the current theme. Click a preview to open the PNG.

When the model uses `fs.write` or `fs.edit` on the active draft, Paper expands
standalone plot links into fenced `vplot` blocks. These blocks work outside the
original session. Direct fenced blocks still render in chat and saved sessions.
If a fenced block fails to render, its source stays visible.

The [vplot](tools/vplot) helper must be installed beside both `paper` and
`paperd`. It runs in a separate process with a Linux seccomp filter on x86-64
and arm64. Scripts are limited to 64 KiB. See the [drawing API](tools/vplot/REFERENCE.md).

Paper renders fenced `mermaid` blocks in assistant replies locally with [mermaid-rs-renderer](https://github.com/1jehuang/mermaid-rs-renderer). Click a diagram or use a Veter jump label to open its PNG. Ctrl+F searches the original source. Incomplete fences, diagrams over 16 KiB, and render failures stay visible as code. Some Mermaid syntax and styling can differ from the official renderer. Headless output and saved transcripts retain the original Markdown.

Use `/theme` to switch between light and dark. `/theme dark` and `/theme light`
select a palette directly. The change applies to this sheet and is saved for new sheets.

Set the narrow reading width with `content_width = 80` under `[ui]` in `${XDG_CONFIG_HOME:-$HOME/.config}/paper/config.toml`. The [M1 validation notes](docs/m1-validation.md) cover the tested Veter revision and keyboard behavior.

For a headless turn, pass `-p`. Bare `paper` exits with status 1 when stdin or stdout is redirected, including with piped input.

```sh
paper -p 'Read note.txt, replace draft with ready, verify it with a shell command, then report the result.'
```

Assistant text streams to stdout. Ctrl-C cancels the active turn. Closing the client without cancellation lets the daemon finish the turn. Transcripts are written to `${XDG_STATE_HOME:-$HOME/.local/state}/paper/sessions/<id>/events.jsonl`.

### Stored sessions

```sh
paper ls
paper attach ID-or-name
paper logs ID-or-name --tail 40 --follow
paper -p 'Continue the previous work.' --resume ID-or-name --output-format json
paper fork ID-or-name --at 12
paper export ID-or-name ~/work.paper
paper import ~/work.paper --cwd ~/src/project
paper kill ID-or-name
paper daemon status
paper daemon stop
```

Set a name with `--name` at creation. `paper logs` emits sequenced JSONL records. Headless turns accept `text`, `json`, and `stream-json` output formats. Set `--cwd`, `--model`, or `--provider` when creating a session. Resume inherits those settings. `paper kill` cancels the turn and archives the session. An explicit resume reopens it. A daemon restart restores waiting questions and marks unfinished dispatched tools as outcome unknown.

Paper summarizes older exchanges in two situations. Both keep the original journal and save summaries in `memory.md`.

- **During a turn**, Paper compacts when estimated context exceeds `compaction_threshold` (70% of the model window by default). This can summarize older tool rounds during a long turn while preserving the current round.
- **While idle**, Paper schedules a background summary if a turn ends with at least 200,000 estimated context tokens and there are older exchanges to summarize. It waits one hour from the end of the turn and keeps the newest committed round intact. A new turn cancels the wait or an in-progress summary. Reading the sheet leaves the timer alone. Stopping the daemon cancels pending timers. The delay is independent of provider cache expiry.

The following example shows the defaults in `config.toml`.

```toml
[defaults]
context_window = 128000
compaction_threshold = 0.7
idle_compaction = true
idle_compaction_min_tokens = 200000
idle_compaction_delay_secs = 3600
```

The standard 128K window is below the default idle minimum. To enable idle summaries for that window, try `idle_compaction_min_tokens = 60000`. The `kimi/k3.1-pro` model defaults to a 1M window. Use `[defaults.model_context_windows]` for per-model window overrides. Set `idle_compaction_delay_secs = 0` to start as soon as an eligible turn finishes, or `idle_compaction = false` to disable background summaries.

A turn has no round limit by default. Set `defaults.max_steps` to a positive number to cap the number of model rounds. Spawned agents keep a 50-round cap so they always reserve a round for their final report.

Run `cargo test --locked --workspace` for the credential-free suite. The credential-free suite drives both CLI modes against a loopback DeepSeek-compatible fixture. See the [M2 validation notes](docs/m2-validation.md) for crash, replay, and Veter coverage.

## Configuration and upgrades

`paper doctor` reports the sibling binary, resolved paths, configuration,
daemon protocol and provider availability. It checks VGE when its input and
output are terminals. Use `paper config get KEY` and
`paper config set KEY VALUE` with a running daemon.

| Setting | Accepted value | Takes effect |
| --- | --- | --- |
| `ui.theme` | `light` or `dark` | Next sheet |
| `ui.content_width` | Positive integer up to 65535 | Next sheet |
| `defaults.model` | Canonical `provider/model` ID, also sets the provider | Daemon restart |
| `defaults.max_steps` | Non-negative integer; `0` removes the round limit | Daemon restart |
| `defaults.context_window` | Positive integer | Daemon restart |
| `defaults.compaction_threshold` | Number between 0 and 1, exclusive | Daemon restart |
| `defaults.idle_compaction` | `true` or `false` | Daemon restart |
| `defaults.idle_compaction_min_tokens` | Positive integer | Daemon restart |
| `defaults.idle_compaction_delay_secs` | Non-negative integer | Daemon restart |
| `providers.openai.auth` | `api_key` or `chatgpt_plan` | Daemon restart |

New defaults apply when creating sessions. Existing sessions keep their saved
billing and model selection. Use `/model` to change those settings and
`/login` or `paper auth login` for credentials.

Use `/effort` to inspect the session's reasoning effort. Set `/effort low`,
`/effort medium`, `/effort high`, or `/effort max`; `/effort default` restores
the model default. The setting persists across daemon restarts. Kimi maps
`medium` to `high`.

### Model presets

Define presets in `~/.config/paper/config.toml` and restart paperd. For example,
this preset uses a single ChatGPT subscription for the main session and every
subagent. Choose model IDs available on your account.

```toml
[presets.subscription]
model = "openai/gpt-6.3-astra"
auth = "chatgpt_plan"
effort = "medium"
subagents = "openai/gpt-6.2-sol"
subagent_effort = "medium"

[presets.subscription.routes]
bulk = { effort = "medium" }
low_cost = { model = "openai/gpt-6-luna", effort = "low" }
reasoning = { model = "inherit", effort = "high" }
planning_review = { model = "inherit", effort = "high" }
long_context = { model = "inherit", effort = "medium" }
```

Use `paper --preset subscription` or switch an idle session with `/preset`.
The session saves the resolved models, efforts and account. Reapply the preset
to pick up config edits. Use `/preset off` to return to global child routing
while keeping the current main model and effort.

Each route accepts a model string or a table with a model, effort or both.
Missing fields use the subagent defaults. Use `"inherit"` for the main model
at the time the preset is applied. Same-provider routes share the main
authentication mode (default `api_key`). Other providers use their own API
billing. With all routes on the ChatGPT plan, Paper requires the pinned
account and never falls back to API billing.

### Kimi

For Kimi K3.1 Pro through a Kimi Pro/Coding subscription, expose
`KIMI_API_KEY` to `paperd` and select the `kimi` provider. Paper uses
`kimi/k3.1-pro` when no model is specified:

```sh
export KIMI_API_KEY=...
paper --provider kimi -p 'Summarize the README'
```

The default endpoint is `https://api.kimi.ai/coding/v1`. Use
`https://api.kimi.com/coding/v1` for the domestic Kimi console. For the
pay-as-you-go developer API, set `base_url = "https://api.moonshot.ai/v1"`
under `[providers.kimi]` and select `kimi/kimi-k3.1-pro` explicitly.
`api_key_env` is configurable in the same section. Restart a running daemon
after changing its environment or provider configuration.

### Local models with Unsloth Studio

Start Studio and load a tool-capable model. Add the following settings to
`~/.config/paper/config.toml`, merging any existing tables. Match the context
window to the size you loaded and use the exact model ID from `/v1/models`.

```toml
[defaults.model_context_windows]
"local/qwen4-35b" = 32768

[providers.local]
base_url = "http://127.0.0.1:8888/v1"
api_key_env = "UNSLOTH_API_KEY"

[providers.local.models]
qwen4-35b = "unsloth/Qwen4-35B-A3B-GGUF"
```

Restart the daemon after editing the config. Enter the Studio key at the
masked prompt or provide it through `UNSLOTH_API_KEY` in the daemon environment.

```sh
paper daemon stop
paper daemon start
paper auth login local
paper --model local/qwen4-35b
```

You can also select the local model with `/model`. Local sessions keep
subagents on the local provider even when global task routes point to
cloud models. The alias table limits model selection to those entries.
Omit it to use the server's model IDs directly with a `local/` prefix.
Other loopback servers supporting OpenAI-compatible streaming Chat
Completions and tools can use the same provider.

### Upgrading

Before upgrading, stop the old daemon and back up the entire Paper state
and configuration directories together. The state directory contains
journals, session views, and the database for pending work. The config
directory can contain credentials. Keep the backup private.

```sh
paper daemon stop
umask 077
backup=$(mktemp -d)
cp -a "${XDG_STATE_HOME:-$HOME/.local/state}/paper" "$backup/state"
cp -a "${XDG_CONFIG_HOME:-$HOME/.config}/paper" "$backup/config"
printf '%s\n' "$backup"
make install
paper daemon start
paper doctor
paper ls
```

Copy each directory if it exists. To recover the pre-upgrade state, stop the
daemon, move the current directories aside, restore both backups to their
original locations, and use the prior installed pair. Keep the moved
directories for any work accepted after the backup. If an interrupted turn
reports a tool outcome as unknown, verify its side effects before retrying.

## Background work

In a sheet, use `/cron once 2027-01-15T15:00:00Z Check the repository` for a one-shot or `/cron add 0 9 * * 1-5 --tz=Europe/Berlin | Check the repository` for a recurring prompt. Use `/cron list` and `/cron delete ID` to manage schedules. Add `--catch-up` to a recurring schedule to run one missed occurrence after a daemon restart.

Use `/goal set --budget=10000 Audit the repository` to set a token budget for the goal’s autonomous turns. The model can use `schedule.wake` to arrange the next wake. Use `/goal get`, `/goal complete`, or `/goal clear` to manage the current goal.

Start a shell monitor with `/monitor start NAME | command` or a WebSocket monitor with `/monitor ws NAME | ws://host/path`. Use `/monitor list` and `/monitor cancel ID` to manage them. The daemon keeps running schedules and monitors after you detach. Questions appear when you next attach and support answers from another sheet or `paper answer SESSION QUESTION_ID '["answer"]'`. Headless `stream-json` emits the `question.waiting` record with the question ID.

To enable Brave search, set `search = "brave"` under `[web]` in `config.toml` and supply `BRAVE_SEARCH_API_KEY` to paperd. Override the credential variable with `api_key_env` under `[web.brave]`.

See the [M3 validation notes](docs/m3-validation.md) for clock behavior, recovery boundaries, and resource limits.

## Planned shape

- `paper` — the CLI and VGE sheet
- `paperd` — the session daemon
- `paper-ui` — independent sheet/block UI framework
- `paper-providers` — OpenAI, OpenAI ChatGPT plan (SIWC OAuth), DeepSeek, Kimi
- `paper-tools` — files, shell, web, questions, todos, scheduling, agents
- `paper-session` — event log and persistence

## Principles

- Daemon-first: sessions keep running when the CLI detaches.
- No permission prompts: trusted workspace.
- No MCP.
- No PRT/VSS in the harness; `vsd` handles terminal persistence.
- UI independent of `vge-ui`/`vmd`; copy and adapt, do not depend.
- Open source from day one.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE) for dependency notices.

## Standalone illustration tool

[tools/vplot](tools/vplot) renders JavaScript illustrations as PNG, SVG, or VGE drawing commands. It builds independently of Paper.
