# vplot

Standalone JavaScript illustration renderer. The separate Cargo workspace
keeps QuickJS and the rasterizer out of Paper. Run from this directory.

```sh
cargo install --locked --path . --root "$HOME/.local"
vplot examples/rotation.js --theme dark -o rotation.png
vplot --format svg < examples/functions.js > functions.svg
vplot --format vge examples/clock.js > clock.vge
vplot --validate --json examples/rotation.js
vplot --reference
cargo test --locked
```

Read a script from a file, stdin or `-`. Output goes to stdout unless
`-o FILE` is set. PNG is the default. `--width 1200` rescales PNG output
proportionally. PNG text uses a local monospace font. Themes are light
(default) and dark. See the [API reference](REFERENCE.md).

Validation executes the script, checks the resulting commands and estimates
label overlaps and out-of-bounds positions. Diagnostics use one-based
command numbers. Errors exit nonzero. Warnings are advisory and cannot
verify mathematical claims or detect all visual collisions.

## Execution boundaries

Each invocation creates a fresh QuickJS runtime with no host callbacks,
module loader or OS APIs. The renderer limits input to 64 KiB, QuickJS
heap to 24 MiB, stack to 512 KiB and uses a 500 ms interrupt deadline.
These limits apply to evaluation. They do not bound font loading or
rasterization. The standalone CLI runs without OS isolation by default.

Paper renders visible, completed `vplot` fences using `vplot --sandbox` with
stdin and stdout, a cleared environment, and an eight-second timeout. This
mode loads font data before evaluation and applies process limits and a
seccomp allowlist on Linux x86-64 and arm64. It blocks opening files, network
access, and process creation. If setup fails, Paper shows the source and
never retries without the filter. To reproduce a preview, run
`vplot --sandbox --theme dark < examples/rotation.js > rotation.png`.

## VGE output

VPL1 contains a local drawing for an embedding client. Four ASCII bytes
`VPL1` precede two little-endian u32 values (pixel width, height), then an
unsigned base-128 variable-length command count and that many VGE DrawCmd
records. Only FillPolygon, DrawLineStrip and DrawText are emitted.
Coordinates use a reference 8 × 16 pixel cell. Strokes use 12 pixels per
unit and font scale uses 16 pixels per unit. Remap to the display's cell
size before placement. The client supplies the background, offset, clip
and element lifetime. The file contains no terminal escape sequences.

The PNG backend rasterizes internally generated SVG with resvg. VGE and
SVG both consume the validated display list. Font metrics may differ.
