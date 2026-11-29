# M1 validation

## Veter GUI

The M1 working tree based on Paper revision `f234044ea704bc08bb9b761d6debab08b530eda5` ran against Veter `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1` on Linux. The GUI ran in an isolated X11 display with a local DeepSeek-compatible fixture. The light sheet started at 80 × 27 cells and resized to 92 × 27 at 10 × 22 pixels per cell.

The first reply stayed live while the mouse wheel moved the reading position from the end to the first heading. Resizing preserved that position. The completed reply showed a tool disclosure, heading, table and code plate. Expanding the tool exposed its arguments and result. The system clipboard contained exactly `echo acceptance\n` after the code-copy action. The second prompt included a newline. Esc cancelled the turn and left its partial reply visible. After `/quit`, the terminal attributes matched their initial values and the shell accepted input.

Veter at this revision emits carriage return for both Enter and Shift+Enter. Ctrl+J inserts a newline there. Paper also accepts distinct Shift+Enter sequences from terminals that send them.

## Automated checks

`cargo test --locked --workspace` runs the credential-free Linux CI scenario. It exercises the real CLI and daemon over a PTY, a fake daemon for delayed acknowledgements and rejected drafts, and the headless regressions. The real-daemon fixture reads, edits and checks a temporary file, renders the dark transcript with an uploaded PNG and an invalid-image fallback, and journals the second turn to completion after the CLI detaches.

Run the isolated host replay with `sh tools/test-veter-replay.sh /path/to/veter`. It checks the live transcript and composer against the pinned Veter engine and verifies that Paper's prefix cleanup preserves a foreign element and image. The command requires a checkout of the pinned revision. Paper's wire codec and PTY harness were implemented from that revision's VGE specification. No Veter source was copied. The reference checkout contains no top-level license, and its host crates are linked only by the locally built replay harness.

The debug viewport workload used 10,000 one-line Markdown blocks and 200 scroll frames, moving four rows per frame. Layout measured and parsed 411 blocks including the initial viewport. The run took about 16.5 ms for layout and command generation. One batch of 100 deltas measured and parsed one active block and generated one frame in about 0.10 ms. These timings exclude terminal I/O and GPU drawing.
