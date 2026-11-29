"""End-to-end MCP benchmark: spawn a server over stdio, call tools, time round trips.

Usage:
  python bench/bench.py new            # target/release/winmcp.exe
  python bench/bench.py old            # the legacy Python windows-mcp
  python bench/bench.py new --save DIR # also save returned images

Only safe calls are made: screenshots, UI tree reads, a hover at the current
cursor position, status, PowerShell Get-Date, process list.
"""

import argparse
import base64
import json
import os
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class Client:
    def __init__(self, argv, env=None):
        self.p = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
            creationflags=0x08000000,
        )
        self.id = 0
        self.pending = {}
        self.lock = threading.Lock()
        self.notifications = []
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        for line in self.p.stdout:
            try:
                m = json.loads(line)
            except Exception:
                continue
            with self.lock:
                pending = self.pending.pop(m.get("id"), None)
            if pending:
                ev, box = pending
                box.append(m)
                ev.set()
            elif "method" in m:
                self.notifications.append(m)

    def request(self, method, params=None, timeout=120):
        ev, box = threading.Event(), []
        with self.lock:
            self.id += 1
            rid = self.id
            self.pending[rid] = (ev, box)
        msg = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            msg["params"] = params
        self.p.stdin.write((json.dumps(msg) + "\n").encode())
        self.p.stdin.flush()
        if not ev.wait(timeout):
            with self.lock:
                self.pending.pop(rid, None)
            raise TimeoutError(method)
        return box[0]

    def notify(self, method, params=None):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.p.stdin.write((json.dumps(msg) + "\n").encode())
        self.p.stdin.flush()

    def call(self, name, args):
        t = time.perf_counter()
        r = self.request("tools/call", {"name": name, "arguments": args})
        return (time.perf_counter() - t) * 1000, r

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(5)
        except Exception:
            self.p.kill()
            self.p.wait()


def start(which, old_exe, old_pythonpath):
    env = dict(os.environ)
    if which == "new":
        exe = ROOT / "target" / "release" / "winmcp.exe"
        argv = [str(exe)]
    else:
        argv = [str(old_exe), "serve"]
        if old_pythonpath.is_dir():
            env["PYTHONPATH"] = str(old_pythonpath)
        env["ANONYMIZED_TELEMETRY"] = "false"
    t = time.perf_counter()
    c = Client(argv, env)
    try:
        r = c.request(
            "initialize",
            {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}},
            timeout=60,
        )
        init_ms = (time.perf_counter() - t) * 1000
        if r.get("result", {}).get("protocolVersion") != "2025-06-18":
            raise RuntimeError(f"Unexpected initialize response: {r}")
        c.notify("notifications/initialized")
        tools = c.request("tools/list")["result"]["tools"]
    except Exception:
        c.close()
        raise
    return c, init_ms, [t["name"] for t in tools]


def text_of(r):
    res = r.get("result") or {}
    return "\n".join(x.get("text", "") for x in res.get("content", []) if x.get("type") == "text")


def images_of(r):
    res = r.get("result") or {}
    return [x for x in res.get("content", []) if x.get("type") == "image"]


def main():
    local = Path.home() / ".local"
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("server", choices=("new", "old"), nargs="?", default="new")
    parser.add_argument("--save", type=Path, help="save the last response from each case")
    parser.add_argument("--old-exe", type=Path, default=local / "bin" / "windows-mcp.exe")
    parser.add_argument("--old-pythonpath", type=Path, default=local / "windows-mcp-patched")
    opts = parser.parse_args()
    if opts.save:
        opts.save.mkdir(parents=True, exist_ok=True)
    c, init_ms, names = start(opts.server, opts.old_exe, opts.old_pythonpath)
    print(f"[{opts.server}] initialize: {init_ms:.0f} ms, {len(names)} tools", flush=True)
    try:
        return run_cases(c, opts.server, opts.save)
    finally:
        c.close()


def run_cases(c, which, save):
    reps = 5
    failed = False
    if which == "new":
        cases = [
            ("Control status", "Control", {"action": "status"}),
            ("Screenshot (hide claude)", "Screenshot", {}),
            ("Screenshot (no hide)", "Screenshot", {"hide": []}),
            ("Screenshot jpeg", "Screenshot", {"format": "jpeg"}),
            ("Snapshot", "Snapshot", {}),
            ("Snapshot+vision", "Snapshot", {"use_vision": True}),
            ("Hover", "Move", None),
            ("PowerShell Get-Date", "PowerShell", {"command": "Get-Date -Format o"}),
            ("Terminal run", "Terminal", {"action": "run", "command": "$x = 1 + 1; $x"}),
            ("Process list", "Process", {"mode": "list", "limit": 10}),
        ]
    else:
        cases = [
            ("ControlStatus", "ControlStatus", {}),
            ("Screenshot", "Screenshot", {}),
            ("Snapshot", "Snapshot", {}),
            ("Snapshot+vision", "Snapshot", {"use_vision": True}),
            ("Hover", "Move", None),
            ("PowerShell Get-Date", "PowerShell", {"command": "Get-Date -Format o"}),
            ("Process list", "Process", {"mode": "list", "limit": 10}),
        ]
    for label, tool, args in cases:
        times = []
        errors = []
        last = None
        for i in range(reps):
            if args is None:  # hover at the current cursor position (harmless)
                import ctypes

                class P(ctypes.Structure):
                    _fields_ = [("x", ctypes.c_long), ("y", ctypes.c_long)]

                pt = P()
                ctypes.windll.user32.GetCursorPos(ctypes.byref(pt))
                a = {"loc": [pt.x, pt.y]}
            else:
                a = args
            ms, r = c.call(tool, a)
            times.append(ms)
            last = r
            if (r.get("result") or {}).get("isError") or "error" in r or "result" not in r:
                errors.append((i + 1, r))
        failed |= bool(errors)
        print(
            f"  {label:28s} first {times[0]:8.1f} ms   median(rest) {statistics.median(times[1:]):8.1f} ms"
            + (f"   ERROR {len(errors)}/{reps}" if errors else ""),
            flush=True,
        )
        if errors:
            rep, error = errors[0]
            print(f"    attempt {rep}: " + (text_of(error) or json.dumps(error))[:360].replace("\n", "\n    "))
        if save:
            for j, im in enumerate(images_of(last)):
                ext = "png" if im["mimeType"].endswith("png") else "jpg"
                (save / f"{which}-{label.replace(' ', '_').replace('(', '').replace(')', '')}-{j}.{ext}").write_bytes(
                    base64.b64decode(im["data"])
                )
            (save / f"{which}-{label.replace(' ', '_').replace('(', '').replace(')', '')}.txt").write_text(
                text_of(last), encoding="utf-8"
            )
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
