#!/bin/sh
set -eu

pinned=bb496b56f9f2b0d3c8c1129d873eaf518b6422e1
revision=${2:-"$pinned"}
if [ "$revision" != "$pinned" ]; then
    echo "The Paper replay harness expects Veter $pinned" >&2
    exit 1
fi
paper=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
veter=$(CDPATH='' cd -- "${1:?Pass a checkout of Veter at $revision}" && pwd)
if [ "$(git -C "$veter" rev-parse HEAD)" != "$revision" ] ||
    ! git -C "$veter" diff --quiet HEAD -- libs/veter-host protocol vendored/vt100
then
    echo "Veter replay requires revision $revision and unmodified host sources" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT HUP INT TERM
mkdir "$work/src"
cp "$paper/tools/veter-replay/main.rs" "$work/src/main.rs"
cp "$paper/tools/veter-replay/Cargo.lock" "$work/Cargo.lock"
python3 - "$work/Cargo.toml" "$veter" <<'PY'
import json
from pathlib import Path
import sys

manifest, veter = map(Path, sys.argv[1:])
manifest.write_text('''[package]
name = "paper-veter-replay"
version = "0.0.0"
edition = "2024"

[dependencies]
veter-host = { path = %s }
vt100 = { path = %s }
''' % (
    json.dumps(str(veter / "libs/veter-host"), ensure_ascii=False),
    json.dumps(str(veter / "vendored/vt100"), ensure_ascii=False),
))
PY

target=${PAPER_TEST_TARGET_DIR:-"$paper/target"}
mkdir -p "$target"
target=$(CDPATH='' cd -- "$target" && pwd)
profile=${PAPER_TEST_PROFILE:-debug}
case "$profile" in
    debug) set -- ;;
    release) set -- --release ;;
    *) echo "Unsupported test profile $profile" >&2; exit 1 ;;
esac
cargo build --locked "$@" --manifest-path "$work/Cargo.toml" --target-dir "$target"
cd "$paper"
cargo build --locked "$@" --target-dir "$target" -p paper-cli
PAPER_VETER_REPLAY="$target/$profile/paper-veter-replay" \
    cargo test --locked "$@" --target-dir "$target" -p paper-daemon --test m0 interactive_ -- --nocapture
