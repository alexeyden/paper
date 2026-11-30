# M6 implementation handoff for Sol

Deliver a Linux release somebody can use from a fresh checkout. The first-run acceptance path is `make install`, `paper daemon start`, then `paper` in Veter. With an empty configuration, the user can read `/help`, sign in with `/login`, choose the model and billing mode, and finish a turn. An existing user can install the same release over an older build and resume their work.

The [roadmap](implementation-plan.md) budgets 3–4 weeks. Treat the installer and first-run sheet as the first vertical slice. Keep packaging to a source checkout and Make for this release.

| Checkpoint | Demonstration |
|---|---|
| Week 1 | Connect the existing history to GitHub, publish the reviewed main branch and verify a fresh clone. Install both release binaries under a temporary prefix, leave the checkout, start the daemon and open built-in Markdown help in a clean home. |
| Week 2 | Sign in from the sheet with no credentials initially configured. Exercise an API key and the ChatGPT browser flow. The user's first turn uses their chosen provider and billing mode. |
| Week 3 | Upgrade populated state, exercise doctor and configuration, and run headless and interactive release scenarios against installed binaries. |
| Week 3–4 | Run host replay, the long-session workload and a real Veter/vmux smoke test. Publish the tested tag and GitHub Release with installation, compatibility and recovery evidence. |

## Initialize the GitHub repository

Use [alexeyden/paper](https://github.com/alexeyden/paper) as the canonical source repository. At planning time the local checkout already has commits on `main` and no configured remote. The target answered a read-only Git query with no advertised branches or tags. Recheck both ends at implementation time.

1. Review the files and history reachable from the branch being published, including license and notices, fixture data, ignored local build/state files and accidental credentials. Check that the README's Veter link resolves on GitHub and that its install example starts with the canonical clone URL.
2. Configure `origin` as `https://github.com/alexeyden/paper.git` when available, preserving the existing commits. If the target has acquired commits, fetch and inspect its history before integrating. Use a normal fast-forward push or a pull request and preserve existing remote work.
3. Publish the reviewed `main` with upstream tracking and set it as the GitHub default branch. Verify that a fresh clone checks out the expected commit and that the Linux workflow runs on GitHub. Use the clone as the starting point for the clean-install check below.

## 1. Install two sibling executables with Make

Add a small top-level Makefile. Proposed default is `PREFIX=$(HOME)/.local`, with `BINDIR=$(PREFIX)/bin` and optional `DESTDIR` for staging. The install target builds `paper-cli` and `paper-daemon` in release mode with Cargo.lock and copies their `paper` and `paperd` executables to the same bin directory, mode 0755. This matches the current sibling lookup in paper-cli/src/commands.rs. Make the output directory explicit for both build and copy, honoring a custom CARGO_TARGET_DIR such as /mnt/data/cargo-target. Quote paths. Build both binaries successfully before replacing either installed binary. Stage each update in the destination directory and rename it so a running Linux executable can be upgraded. A repeated install should work.

In README.md, give the exact user-local install/start/run commands, PATH setup when needed, Linux build prerequisites and how to choose another prefix. Explain the difference between replacing a file and restarting a running paperd. Let the user choose when to stop/start their daemon. Include the Apache license and relevant dependency notices in the source distribution.

**Check.** Use an isolated home, a checkout with no sibling Veter tree, a target directory outside the checkout, and a prefix containing a space. Install, change cwd, and invoke both programs by their installed paths. Start the daemon via the installed CLI with build directories absent from PATH. Reinstall while the daemon runs, confirm its PID stays stable, then stop/start explicitly and confirm the new binary is serving. Repeat with DESTDIR staging. Record the tested Rust toolchain and system build dependencies.

## 2. Make /help open the built-in Markdown manual

Keep one authored file, proposed `docs/help.md`. Embed its contents in paper-cli at compile time with `include_str!` so help travels with the binary. Interpret “open an .md” as a scrollable, read-only Markdown document **inside the sheet**. Build the viewer on paper-ui/src/markdown.rs and the existing sheet layout, paint and viewport code. The existing info dialog accepts preformatted lines. Use document layout for headings, lists, fenced commands and wrapping so the manual remains readable in a narrow pane.

Handle `/help` locally in paper-cli/src/interactive.rs before ordinary prompt submission. Open at the top, support wheel, arrows and Page Up/Down, reflow on resize, and return to the same session and viewport on Esc. The slash command should leave no user turn, provider request or journal event. Keep live updates flowing behind the viewer. Make help reachable in the first-run state described below. Keep Clap's `paper --help` available for command-line syntax.

Write the manual for a new user. Start with installing, starting the daemon, signing in and submitting a first prompt. Then cover sheet keys and supported slash commands, model and billing selection, agents, questions, schedules, monitors, goals, resume/fork, headless examples and common recovery steps. Use examples accepted by the current parsers. Link the same source from README.md and include `/help` in the sheet's command hint.

**Check.** From an installed binary outside the source tree, open help before sign-in and during an attached session. Verify formatted headings and code, scroll to a later section, maximize/restore a vmux pane and close help. Compare the prior viewport and journal watermark in a quiet session. In a separate test deliver a peer message behind help and check that it appears once when the viewer closes.

## 3. Make /login usable before the first session

Today interactive::run awaits live::open before constructing App, and selecting a new session validates provider credentials. Adding a slash alias inside App alone would leave a fresh user unable to reach it. Split terminal setup and daemon handshake from session admission. When creating a new session requires credentials, show a lightweight first-run sheet with `/login`, `/help` and quit. Carry the requested cwd, session name and explicit selection through successful setup. Offer a clear start-daemon action or instruction if the socket is unavailable. Keep help accessible locally. Preserve explicit attach/resume errors for unknown or damaged sessions.

Use `/login` to open a picker with **Continue with ChatGPT**, **OpenAI API key** and **DeepSeek API key**. Reuse the daemon's existing auth.login/status/cancel RPCs and credential storage, sharing request construction with commands.rs. Keep `/auth` for status and existing subcommands, and keep `paper auth login` working headlessly. For browser login show an actionable URL and completion state. Follow status asynchronously until success, denial, timeout, disconnect or cancellation. Track the flow started by this sheet so closing a second sheet cannot cancel the first user's login. Reopening after a disconnect should recover current status.

For keys, use a dedicated masked input buffer in the existing terminal event loop. Route paste, submit and cancel directly to that field. The normal composer, history, clipboard actions, logs, VGE draw packets and session transcript must never receive the key. Clear the input on completion and cancellation. Do not call the blocking /dev/tty reader from inside the live sheet.

On fresh install, select an available model for the chosen sign-in method, show its billing mode, and create the intended session once. An explicit initial provider/model conflict needs a visible choice. In an existing session, completing login updates credential availability. Changing that session's model, account or billing still goes through the explicit M5 selection path. Keep any in-flight turn or waiting question bound to its original route.

**Check.** Drive an empty-home PTY from launch through each login choice against local fixtures. Cancel and retry key entry, reject a key on inference, and exercise browser denial, success and timeout. Inspect packets and persistent state for injected key markers, excluding the intended protected credential store. Open two sheets during one login and exercise reconnect after callback but before status acknowledgement. Assert one created session and one first prompt, with the chosen account and mode.

## 4. Finish diagnostics, configuration and headless entry points

- **Doctor.** commands::run currently handshakes before reaching doctor. Run local checks first so doctor can distinguish a missing sibling executable, invalid config and unreachable socket. When connected, add daemon version/protocol, state path and safe provider status. Report VGE capability when it can be probed and a useful result when invoked through a pipe. Cover these paths with a broken config, stopped daemon and healthy install. Keep diagnosis free of inference charges.
- **Config.** Implement the spec's config.get/config.set RPCs and corresponding CLI commands. Start from paper-core's typed Config and existing XDG resolution. Define supported mutable keys, validation, persistence and when changes take effect. Preserve unrelated TOML settings and serialize competing updates. Test rejected values, failed writes and restart. Keep credentials on the auth path. Persisted session selections continue to govern existing sessions.
- **Session and terminal behavior.** Exercise ls, attach/resume, logs, fork, kill, answer and daemon start/stop/status through the installed CLI. Check help and diagnostics under redirected I/O. Keep `-p` usable without a VGE terminal in text, JSON and stream-JSON modes. Pin the plain-terminal behavior for bare `paper` in tests and docs, including piped input, missing input and exit status. No graphics escapes in machine output.

## 5. Upgrade and release evidence

Use isolated XDG config/state/runtime directories. Build an upgrade fixture with a prior supported binary or the existing versioned fixtures and record its origin. Include a legacy DeepSeek session, an M5 session with a pinned billing route, a waiting question, a queued child result, a scheduled input, a fork and a view preference. Include a prior catalog format as well as the current v6 format. Give the new daemon exclusive access after the old daemon shuts down. Restart it twice. Compare journal identities and accepted submissions, pending work, model selection, tool side effects and schema version. Exercise interrupted turns and damaged rebuildable projections. Document backup/restore for an upgrade before describing any downgrade support.

Extend .github/workflows/linux.yml from formatting/check/test to cover the locked release build and installed-binary smoke test. Keep checkout-independent installation and the pinned Veter host replay as separate jobs. Supply the host revision expected by tools/test-veter-replay.sh explicitly to the replay job. Run mocked provider/OAuth, fake-clock scheduling, crash recovery and peer contention in the existing workspace suite. Scan fixture outputs for synthetic secrets and check socket and credential permissions.

For the soak run, fix a reproducible transcript size, monitor output rate, attachment count and resize sequence. Record daemon RSS, open FDs, queue high-water marks, visible redraw latency and reconnect time. Compare repeated measurements on the same runner with M1/M2 evidence where available. Establish a measured baseline where older notes have no comparable number. Verify bounded growth and responsiveness with a second interactive session during monitor output. Record the environment and regression thresholds in the validation notes.

**Release gate.** On clean Linux, use the documented Make install path for both binaries. In a real Veter/vmux sheet open help, sign in, run a tool round, maximize/restore, delegate to a restricted child, detach and reconnect. Verify headless structured output and an explicit provider switch. Use the installed pair for the populated-state upgrade. Record commands, versions, manual versus fixture results, known limitations and recovery instructions in `docs/m6-validation.md`. Carry forward the user's M5 ChatGPT sign-in result as manual evidence and identify the exact additional flows exercised on the M6 build.

## Publish the tested source release

Choose the release version against the workspace version and existing tags. Commit the release notes and validation evidence, run the release checks on that commit, then create and push an annotated `vX.Y.Z` tag at its exact SHA. Create a GitHub Release from that tag with the clone, install and upgrade commands, tested Linux/Veter versions, known limitations and recovery notes. The tagged source is the M6 distribution.

**Publication check.** From a clean temporary directory, clone the canonical URL at the published tag, compare `git rev-parse HEAD` with the tested SHA, run `make install` into an isolated prefix and start the installed sibling daemon. Record the SHA, tag, GitHub Release URL and passing CI run in the release entry. A maintainer needs push and release access to complete this checkpoint.
