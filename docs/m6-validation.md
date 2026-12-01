# M6 Linux source release validation

The release version is planned as `v0.1.0`, matching the workspace version.
Install and upgrade from the [README](../README.md). The [built-in manual](help.md)
is embedded in the installed executable.

## Environment

The local runner used Arch Linux x86_64, Linux 7.1.5-arch1-1, Rust 1.95.0,
GNU Make 4.4.1 and GCC 16.1.1. Cargo built SQLite and ring from locked
sources. The graphical run used Veter and vmux 0.1.0 at `6fa1d4327` with
software rendering on a dedicated 1400 × 900 Xvfb display. Host replay uses
a clean Veter checkout at `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1`.

## Installation and first run

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo test --locked --workspace
PAPER_TEST_PRIOR_DAEMON=/path/to/m5/target/release/paperd \
    PAPER_INSTALLED_FIXTURES=1 CARGO_TARGET_DIR=/tmp/paper-release sh tools/test-installed.sh
sh tools/test-veter-replay.sh /path/to/pinned-veter bb496b56f9f2b0d3c8c1129d873eaf518b6422e1
```

- The installed pair ran outside the checkout, under a prefix containing a
  space and with an external build directory. Reinstall kept the running
  daemon's PID. The explicit restart loaded the installed executable. A
  separate `DESTDIR` staged both executable files and started its sibling.
- PTY fixtures opened formatted help before sign-in and while attached.
  They scrolled and resized the page, verified that opening help sent no
  RPC, and displayed one peer message after closing it.
- Both API-key picker choices used loopback catalogs and inference. Tests
  covered paste, masking, cancelled entry, one accepted first prompt, a
  completed DeepSeek turn and an OpenAI inference rejection. Injected key
  markers stayed out of the captured terminal packets and journal. The
  credential file and socket had mode 0600.
- The daemon's loopback OAuth fixture covers callback success, denial,
  expiration, refresh and revocation. PTY fixtures cover ownership of
  cancellation, a disconnected status poll after a simulated callback, and
  the resulting first prompt on a pinned ChatGPT plan account. The handoff
  carries forward the maintainer's earlier M5 ChatGPT sign-in result.
  Production ChatGPT sign-in and the first billed turn on the M6 build
  still require a live account.
- Installed-binary fixtures cover daemon lifecycle, session list, attach,
  resume, logs, fork, archive, answers, and headless text, JSON and
  stream-JSON. Doctor distinguishes a stopped daemon and invalid TOML in a
  pipe. Config coverage checks concurrent writes, semantic validation,
  replacement failure, preservation of unrelated TOML and restart behavior.

## Upgrade and recovery

The populated upgrade starts with the release build of M5 commit
`c50170fbd44014f092e0913d286ec84672d499b3`, using isolated config, state and
runtime paths. It imports the checked-in M0 DeepSeek journal and creates a
pinned M5 billing route, a fork, a view preference, a future schedule, and a
parent whose waiting question holds a queued restricted child completion.
M5 stops before the new installed daemon takes ownership.

After two M6 starts, the fixture resolves the same session and fork IDs,
checks schema v6 and the original journal prefix, restores the preference
and schedule, and completes the waiting turn. It observes one child
completion and one turn start. The M0 file stays byte-for-byte unchanged.
Independent workspace tests cover schemas v1 through v5, damaged projections,
tool side effects across interruption, and fake-clock scheduling.

Set `PAPER_TEST_PRIOR_DAEMON` to an absolute path to the M5 `paperd` before
running `tools/test-installed.sh` with `PAPER_INSTALLED_FIXTURES=1` to repeat
the binary-to-binary check. The installed CI job builds the pinned M5
daemon in a separate target directory. The installed gate requires that
executable. For backup and restore, use the
[upgrade instructions](../README.md#configuration-and-upgrades). Restore
the paired state and configuration snapshot before rolling back to M5.

## Graphical smoke and soak

```sh
make install PREFIX=/tmp/paper-m6-prefix
PAPER_OCR_LANGUAGE=eng xvfb-run -a -s '-screen 0 1400x900x24' \
    python3 tools/test-m6-veter.py /tmp/paper-m6-prefix/bin
```

The graphical smoke drove the installed pair through fresh help, DeepSeek
fixture login, a shell-tool round, restricted delegation, pane zoom and
restore, and detach and reattach. The host also ran two sheets during
monitor output. The workload seeded 16,001 journal records, ran a shell
monitor targeting 100 lines/s, repeated eight attachments, and cycled
window widths of 1140, 1250 and 1190 pixels.

| Measurement | First run | Corrected fixture run |
| --- | ---: | ---: |
| Daemon RSS, start / sampled peak / end | 25,896 / 31,800 / 31,864 KiB | 26,180 / 28,632 / 28,632 KiB |
| Daemon FDs, start / sampled peak / end | 25 / 25 / 17 | 24 / 24 / 17 |
| Recognized reattach, median / max | 1.475 / 1.630 s | 1.476 / 1.638 s |
| Recognized help redraw, median / max | 1.512 / 1.638 s | 1.526 / 1.607 s |
| Emitted monitor batch / sampled durable queue high-water | 11 / 0 | 11 / 0 |

The first run's loopback provider rejected one parent follow-up after
delegation because its fixture classified it as a child request. The
corrected run handled both. Both runs observed 512 journaled monitor lines.
Timing includes keystroke delivery, screenshot capture, OCR and polling.
Queue samples cover the emitted monitor batches and durable pending inputs.
In-memory channel occupancy and physical-display latency remain unmeasured.

M1/M2 used other workloads and document behavior without comparable end-to-end
timings. Use the corrected run as the baseline for this workload. The
script checks for less than 32 MiB RSS growth, at most 16 additional FDs,
reattach and visible redraw under three seconds, emitted batches of at
most 128 lines, and at most one sampled queued durable input.

## Publication

The canonical repository is `alexeyden/paper`. Push the annotated tag at
the commit verified by the Linux workflow. The tag workflow verifies the
commit from a clean canonical clone and publishes the GitHub Release once
all checks pass. The release entry records the tested commit, tag, URL and
CI run.
