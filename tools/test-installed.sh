#!/bin/sh
set -eu

if [ "${PAPER_INSTALLED_FIXTURES:-0}" = 1 ]; then
    case "${PAPER_TEST_PRIOR_DAEMON:-}" in
        /*) [ -f "$PAPER_TEST_PRIOR_DAEMON" ] && [ -x "$PAPER_TEST_PRIOR_DAEMON" ] ;;
        *) false ;;
    esac || {
        echo "Set PAPER_TEST_PRIOR_DAEMON to the absolute path of the executable M5 paperd." >&2
        exit 1
    }
fi

source=$(pwd)
work=$(mktemp -d)
paper="$work/local prefix/bin/paper"
paperd="$work/local prefix/bin/paperd"
export XDG_CONFIG_HOME="$work/config" XDG_STATE_HOME="$work/state" XDG_RUNTIME_DIR="$work/run"
target=${CARGO_TARGET_DIR:-"$work/build target"}
case "$target" in
    /*) ;;
    *) target="$source/$target" ;;
esac
export CARGO_TARGET_DIR="$target"
cleanup() {
    "$paper" daemon stop >/dev/null 2>&1 || true
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

unset DEEPSEEK_API_KEY OPENAI_API_KEY BRAVE_SEARCH_API_KEY
make install PREFIX="$work/local prefix"
(
    cd "$work"
    export HOME="$work/home" PATH=/usr/bin:/bin
    mkdir "$HOME"
    "$paper" --help >cli-help
    "$paperd" </dev/null >/dev/null 2>foreground.log &
    foreground=$!
    for attempt in 1 2 3 4 5 6 7 8 9 10; do
        if "$paper" daemon status >/dev/null 2>&1; then break; fi
        sleep 0.1
    done
    "$paper" daemon stop
    wait "$foreground"
    [ "$(stat -c %a "$paper")" = 755 ]
    [ "$(stat -c %a "$paperd")" = 755 ]
    "$paper" daemon start
    "$paper" doctor >healthy.json
    "$paper" config set ui.theme dark
    "$paper" config get ui.theme
    "$paper" ls >sessions
    [ ! -s sessions ]
)

daemon_pid() {
    "$paper" daemon status | sed -n 's/^paperd running (PID \([0-9][0-9]*\))$/\1/p'
}
before=$(daemon_pid)
[ -n "$before" ]
[ "$paperd" -ef "/proc/$before/exe" ]
make install PREFIX="$work/local prefix"
[ "$before" = "$(daemon_pid)" ]
[ ! "$paperd" -ef "/proc/$before/exe" ]
"$paper" daemon stop
"$paper" daemon start
after=$(daemon_pid)
[ -n "$after" ] && [ "$after" != "$before" ]
[ "$paperd" -ef "/proc/$after/exe" ]
"$paper" daemon stop

make install PREFIX='/usr/local' DESTDIR="$work/staged files"
[ -x "$work/staged files/usr/local/bin/paper" ]
[ -x "$work/staged files/usr/local/bin/paperd" ]
"$work/staged files/usr/local/bin/paper" daemon start
"$work/staged files/usr/local/bin/paper" daemon stop

if [ "${PAPER_INSTALLED_FIXTURES:-0}" = 1 ]; then
    PAPER_TEST_BIN_DIR="$(dirname -- "$paper")" cargo test --locked --release -p paper-daemon --test m0
fi
