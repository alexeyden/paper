# Paper

**Veter is the wind. Paper is the sheet.**

Paper is an open-source, local-first AI agent harness for [Veter](../veter). It is a Claude-like CLI that renders its conversation as a paper-like sheet through VGE, backed by a long-lived session daemon. It supports GPT and DeepSeek models, background sessions, durable scheduling, and first-class inter-session messaging with subagents.

**Status:** Linux sessions in Veter and headless turns support detach, restart, resume, and fork. See the [specification](docs/spec.md) and [long-term implementation plan](docs/implementation-plan.md).

## Run Paper on Linux

Build with `cargo build --locked --workspace`. Set `DEEPSEEK_API_KEY` in the daemon's environment and start the installed sibling daemon with `target/debug/paper daemon start`. You can also run `target/debug/paperd` in the foreground. In Veter, open the directory you want Paper to work in and launch the built CLI.

```sh
/path/to/paper/target/debug/paper
```

Enter submits a prompt and Ctrl+J inserts a newline. Tab switches between the composer and transcript, or completes an `@file` path in the composer. In the transcript, use the wheel, Page Up and Page Down to scroll, arrow keys to select a block, Enter to expand a disclosure, and `c` or `C` to copy a block or its first code block. Esc cancels the active turn and keeps its partial reply. `/new` opens a new session. `/resume` lists stored sessions, and `/resume ID-or-name` opens a specific one. `/quit` or two presses of Ctrl+C close the sheet.

Set `theme = "dark"` or `content_width = 80` under `[ui]` in `${XDG_CONFIG_HOME:-$HOME/.config}/paper/config.toml`. The [M1 validation notes](docs/m1-validation.md) cover the tested Veter revision and keyboard behavior.

For a headless turn, pass `-p`.

```sh
/path/to/paper/target/debug/paper -p 'Read note.txt, replace draft with ready, verify it with a shell command, then report the result.'
```

Assistant text streams to stdout. Ctrl-C cancels the active turn. Closing the client without cancellation lets the daemon finish the turn. Transcripts are written to `${XDG_STATE_HOME:-$HOME/.local/state}/paper/sessions/<id>/events.jsonl`.

### Stored sessions

```sh
paper ls
paper attach ID-or-name
paper logs ID-or-name --tail 40 --follow
paper -p 'Continue the previous work.' --resume ID-or-name --output-format json
paper fork ID-or-name --at 12
paper kill ID-or-name
paper daemon status
paper daemon stop
```

Set a name with `--name` at creation. `paper logs` emits sequenced JSONL records. Headless turns accept `text`, `json`, and `stream-json` output formats. Set `--cwd`, `--model`, or `--provider` when creating a session. Resume inherits those settings. `paper kill` cancels the turn and archives the session. An explicit resume reopens it. A daemon restart marks unfinished turns interrupted and displays any unfinished tool as outcome unknown.

Set `context_window` and `compaction_threshold` under `[defaults]` to adjust when Paper summarizes older exchanges. Use `[defaults.model_context_windows]` for per-model window overrides. Summaries live in `memory.md` alongside the original journal.

Run `cargo test --locked --workspace` for the credential-free suite. The credential-free suite drives both CLI modes against a loopback DeepSeek-compatible fixture. See the [M2 validation notes](docs/m2-validation.md) for crash, replay, and Veter coverage.

## Planned shape

- `paper` — the CLI and VGE sheet
- `paperd` — the session daemon
- `paper-ui` — independent sheet/block UI framework
- `paper-providers` — OpenAI, OpenAI ChatGPT plan (SIWC OAuth), DeepSeek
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

Licensed under the [Apache License, Version 2.0](LICENSE).
