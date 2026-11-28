# Paper

**Veter is the wind. Paper is the sheet.**

Paper is an open-source, local-first AI agent harness for [Veter](../veter). It is a Claude-like CLI that renders its conversation as a paper-like sheet through VGE, backed by a long-lived session daemon. It supports GPT and DeepSeek models, background sessions, durable scheduling, and first-class inter-session messaging with subagents.

**Status:** design phase. The full specification lives in [`docs/spec.md`](docs/spec.md).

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

MIT OR Apache-2.0 (proposed). See the specification for open questions.
