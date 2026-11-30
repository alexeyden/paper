"""Run an installed Paper smoke and soak in Veter/vmux on a dedicated X11 display."""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import shlex
import socket
import sqlite3
import statistics
import subprocess
import tempfile
import threading
import time

TURNS = 4000
ATTACHMENTS = 8
MONITOR_SECONDS = 40
MONITOR_RATE = 100
FIXTURE_KEY = "paper-m6-graphical-fixture-key"


def wait(check, timeout=15):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(0.06)
    raise AssertionError(f"Timed out: {check.__name__}")


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_body(self, mime, body):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        assert self.path == "/models"
        assert self.headers["Authorization"] == f"Bearer {FIXTURE_KEY}"
        self.send_body("application/json", b'{"data":[{"id":"deepseek-flash"}]}')

    def do_POST(self):
        assert self.path == "/chat/completions"
        assert self.headers["Authorization"] == f"Bearer {FIXTURE_KEY}"
        prompt = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert prompt["model"] == "deepseek-flash"
        messages = prompt["messages"]
        latest = messages[-1].get("content", "")
        if messages[-1]["role"] == "tool":
            delta, finish = {"content": "Tool round complete"}, "stop"
        elif "Graphical tool round" in latest:
            delta, finish = {"tool_calls": [{
                "index": 0, "id": "call_graphical", "type": "function",
                "function": {"name": "shell_run", "arguments": '{"command":"printf verified > proof.txt"}'},
            }]}, "tool_calls"
        elif latest == "Restricted child":
            assert {tool["function"]["name"] for tool in prompt["tools"]} == {"fs_read"}
            delta, finish = {"content": "Restricted child complete"}, "stop"
        else:
            delta, finish = {"content": "Peer update received"}, "stop"
        frames = [
            {"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
            {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]},
        ]
        body = "".join(f"data: {json.dumps(frame)}\r\n\r\n" for frame in frames)
        self.send_body("text/event-stream", (body + "data: [DONE]\r\n\r\n").encode())


def seed(state, root):
    journal = state / "sessions" / "ses_soak" / "events.jsonl"
    journal.parent.mkdir(parents=True)
    sequence = 0
    with journal.open("w") as out:
        def append(kind, data, turn=None):
            nonlocal sequence
            sequence += 1
            row = dict(v=1, session_id="ses_soak", seq=sequence,
                       at="2026-11-28T10:00:01Z", type=kind, data=data)
            if turn:
                row["turn_id"] = turn
            out.write(json.dumps(row) + "\n")

        append("session.created", {"cwd": str(root), "model": "deepseek-flash"})
        for index in range(TURNS):
            turn = f"turn_soak_{index}"
            append("user.prompt", {"text": f"Historical prompt {index}"}, turn)
            append("turn.started", {}, turn)
            append("text.delta", {"text": f"Historical response {index}"}, turn)
            append("turn.completed", {"outcome": "success", "interrupted": False}, turn)
    return journal


def run(binaries):
    if not os.environ.get("DISPLAY"):
        raise SystemExit("Run under xvfb-run on a dedicated X11 display.")
    with contextlib.ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="paper-m6-veter-")))
        env = os.environ.copy()
        env.update(HOME=str(root), SHELL="/bin/bash", HISTFILE="/dev/null",
                   GDK_BACKEND="x11", WINIT_UNIX_BACKEND="x11", LIBGL_ALWAYS_SOFTWARE="1")
        for variable in ("WAYLAND_DISPLAY", "DEEPSEEK_API_KEY", "OPENAI_API_KEY", "BRAVE_SEARCH_API_KEY"):
            env.pop(variable, None)
        for name in ("RUNTIME", "CONFIG", "STATE", "CACHE", "DATA"):
            directory = root / name.lower()
            directory.mkdir(mode=0o700)
            env[f"XDG_{name}_HOME" if name != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(directory)
        api = stack.enter_context(http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider))
        threading.Thread(target=api.serve_forever, daemon=True).start()
        state = root / "state/paper"
        soak_journal = seed(state, root)
        config = root / "config/paper"
        config.mkdir()
        (config / "config.toml").write_text(f"[providers.deepseek]\nbase_url = 'http://127.0.0.1:{api.server_port}'\n")
        stderr = stack.enter_context((root / "process.log").open("w+"))

        def launch(*args):
            process = subprocess.Popen(args, cwd=root, env=env, stdout=subprocess.DEVNULL, stderr=stderr)
            def stop():
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
            stack.callback(stop)
            return process

        def command(*args, check=True):
            result = subprocess.run(args, cwd=root, env=env, capture_output=True, check=check, timeout=10)
            return result.stdout.decode(errors="replace").strip()

        daemon = launch(binaries / "paperd")
        socket_path = root / "runtime/paper/paperd.sock"
        wait(socket_path.exists)
        peer = stack.enter_context(socket.socket(socket.AF_UNIX))
        peer.settimeout(8)
        peer.connect(str(socket_path))
        wire = stack.enter_context(peer.makefile("rwb"))
        counter = 0

        def rpc(method, **params):
            nonlocal counter
            counter += 1
            wire.write((json.dumps(dict(jsonrpc="2.0", id=counter, method=method, params=params)) + "\n").encode())
            wire.flush()
            frame = json.loads(wire.readline())
            assert frame.get("id") == counter and "error" not in frame, frame
            return frame["result"]

        rpc("initialize", clientInfo={"name": "graphical-fixture", "version": "1"}, protocolVersion=1)
        wire.write(b'{"jsonrpc":"2.0","method":"initialized","params":{}}\n')
        wire.flush()
        terminal = launch("veter", "-e", "vmux")

        def windows():
            return command("xdotool", "search", "--onlyvisible", "--pid", str(terminal.pid), check=False).splitlines()

        window = max(wait(windows), key=lambda wid: int(
            command("xdotool", "getwindowgeometry", "--shell", wid).split("WIDTH=")[1].splitlines()[0]))
        command("xdotool", "windowfocus", window)
        command("xdotool", "windowsize", window, "1250", "800")

        def key(*keys):
            command("xdotool", "key", "--clearmodifiers", *keys)

        def enter(text):
            command("xdotool", "type", "--clearmodifiers", "--delay", "2", text)
            key("Return")

        def ocr(side=None):
            image = root / "screen.png"
            command("import", "-window", window, str(image))
            if side:
                command("convert", str(image), "-gravity", side, "-crop", "50%x100%+0+0", "+repage", str(image))
            return command("tesseract", str(image), "stdout", "-l", os.environ.get("PAPER_OCR_LANGUAGE", "eng"), "--psm", "6").lower()

        def visible(text, side=None):
            try:
                return wait(lambda: text.lower() in ocr(side))
            except AssertionError as error:
                raise AssertionError(f"Expected {text!r}, screen read {ocr(side)!r}") from error

        time.sleep(0.5)
        paper = shlex.quote(str(binaries / "paper"))
        enter(f"{paper} --name graphical")
        visible("Welcome to Paper")
        enter("/help")
        visible("Paper manual")
        key("Page_Down")
        key("Escape")
        enter("/login")
        visible("Provider sign-in")
        key("Down", "Down", "Return")
        visible("Paste or type")
        enter(FIXTURE_KEY)
        visible("Choose the first session model")
        key("Return")
        visible("Session ready")
        enter("Graphical tool round")
        visible("round complete")
        assert (root / "proof.txt").read_text() == "verified"
        main = rpc("session.resolve", session_id="graphical")["id"]
        child = rpc("agent.spawn", session_id=main, prompt="Restricted child", tools=["fs.read"],
                    operation_id="graphical-child")["session_id"]
        child_journal = state / "sessions" / child / "events.jsonl"
        wait(lambda: child_journal.exists() and "Restricted child complete" in child_journal.read_text())
        key("ctrl+space", "v")
        time.sleep(0.5)
        enter(f"{paper} attach ses_soak")
        visible("Historical response")
        enter("/help")
        visible("Paper manual")
        key("ctrl+space", "z")
        command("xdotool", "windowsize", window, "1120", "700")
        visible("Paper manual")
        key("ctrl+space", "z")
        key("Escape")
        visible("Historical response")

        monitor_program = ("import time\n"
                           f"for i in range({MONITOR_SECONDS * MONITOR_RATE}):\n"
                           " print(f'fixture sample {i:04d}', flush=True)\n"
                           f" time.sleep({1 / MONITOR_RATE})\n")
        monitor = rpc("shell.monitor", session_id="ses_soak", action="start", name="load",
                      command=f"python3 -u -c {shlex.quote(monitor_program)}")["id"]
        base_rss = rss(daemon.pid)
        base_fds = fds(daemon.pid)
        peak_rss, peak_fds, queue_high = base_rss, base_fds, 0
        reconnects, redraws = [], []
        with sqlite3.connect(state / "paper.db") as db:
            for index in range(ATTACHMENTS):
                enter("/quit")
                started = time.monotonic()
                enter(f"{paper} attach ses_soak")
                visible("Ready", "east")
                reconnects.append(time.monotonic() - started)
                peak_rss = max(peak_rss, rss(daemon.pid))
                peak_fds = max(peak_fds, fds(daemon.pid))
                queue_high = max(queue_high, db.execute("SELECT COUNT(*) FROM pending_inputs WHERE state='queued'").fetchone()[0])
                key("ctrl+space", "Left")
                started = time.monotonic()
                enter("/help")
                visible("Paper manual", "west")
                redraws.append(time.monotonic() - started)
                key("Escape", "ctrl+space", "Right")
                command("xdotool", "windowsize", window, str([1140, 1250, 1190][index % 3]), "740")
        rpc("shell.monitor", session_id="ses_soak", action="cancel", id=monitor)
        def stopped_monitor():
            rows = soak_journal.read_text().splitlines()
            return any('"type":"monitor.changed"' in row and '"status":"cancelled"' in row
                       for row in rows[-30:])
        wait(stopped_monitor)
        lines = [len(row["data"]["lines"]) for row in map(json.loads, soak_journal.read_text().splitlines())
                 if row["type"] == "monitor.output"]
        assert sum(lines) > 100, lines
        assert peak_rss - base_rss < 32 * 1024
        assert peak_fds - base_fds <= 16
        assert max(reconnects) < 3 and max(redraws) < 3
        assert max(lines) <= 128 and queue_high <= 1
        print(json.dumps({
            "historical_records": 1 + TURNS * 4, "attachments": ATTACHMENTS,
            "monitor_target_hz": MONITOR_RATE, "monitor_observed_lines": sum(lines),
            "rss_kib": [base_rss, peak_rss, rss(daemon.pid)],
            "open_fds": [base_fds, peak_fds, fds(daemon.pid)],
            "monitor_batch_high": max(lines), "durable_queue_high": queue_high,
            "reconnect_seconds": [round(statistics.median(reconnects), 3), round(max(reconnects), 3)],
            "redraw_seconds": [round(statistics.median(redraws), 3), round(max(redraws), 3)],
        }, indent=2))


def rss(pid):
    status = Path(f"/proc/{pid}/status").read_text().splitlines()
    return int(next(line.split()[1] for line in status if line.startswith("VmRSS:")))


def fds(pid):
    return len(list(Path(f"/proc/{pid}/fd").iterdir()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin_dir", type=Path, help="directory containing installed paper and paperd")
    args = parser.parse_args()
    run(args.bin_dir.resolve())
