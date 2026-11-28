# Paper

**Veter is the wind. Paper is the sheet.**

Paper is an open-source, local-first AI agent harness for [Veter](../veter). It is a Claude-like CLI that renders its conversation as a paper-like sheet through VGE, backed by a long-lived session daemon. It supports GPT and DeepSeek models, background sessions, durable scheduling, and first-class inter-session messaging with subagents.

**Status:** M0 headless Linux workflow implemented. See the [specification](docs/spec.md) and [long-term implementation plan](docs/implementation-plan.md).

## Run a headless turn on Linux

Build with `cargo build --locked --workspace`. Set `DEEPSEEK_API_KEY` in the daemon's environment and start `target/debug/paperd` in the foreground. From the repository or disposable directory you want Paper to work in, invoke the built CLI by absolute path.

```sh
/path/to/paper/target/debug/paper -p 'Read note.txt, replace draft with ready, verify it with a shell command, then report the result.'
```

Assistant text streams to stdout. Ctrl-C cancels the active turn. Closing the client without cancellation lets the daemon finish the turn. Transcripts are written to `${XDG_STATE_HOME:-$HOME/.local/state}/paper/sessions/<id>/events.jsonl`.

Run `cargo test --locked --workspace` for the credential-free suite. The end-to-end fixture uses a loopback DeepSeek-compatible HTTP server with the `deepseek-flash` model alias. A live DeepSeek smoke test requires an API key and is pending.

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
