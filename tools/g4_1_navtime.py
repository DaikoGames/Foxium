#!/usr/bin/env python3
"""Measures Foxium navigation stages from the application log.

The app writes one debug line per stage when a navigation starts and while it
runs:

    navigation stage stage=Started ms=12 tab_id=1
    navigation stage stage=HeadParsed ms=95 tab_id=1
    navigation stage stage=Complete ms=1400 tab_id=1
    navigation stage stage="first_frame" ms=820 tab_id=1

`ms` counts from the moment the app sent the navigation, so the numbers do not
depend on how long the test typed the address.

Usage:
    tools/g4_1_navtime.py --label debug-opt0 --url https://example.com
    tools/g4_1_navtime.py --label debug-opt0 --local basic.html heavy.html

The script starts its own throwaway profile, so the user's data is untouched.
"""

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
APP = os.path.join(ROOT, "target", "debug", "foxium")
FIXTURES = os.path.join(ROOT, "crates", "foxium-engine", "tests", "fixtures", "g4-1")

ANSI = re.compile("\x1b\\[[0-9;]*m")
STAGE = re.compile(r'navigation stage stage="?([A-Za-z_]+)"? ms=(\d+)')
DONE = re.compile(r"navigation stage stage=\"?Complete\"? ms=")


def write_profile(base, url):
    settings = {
        "version": 1,
        "data": {
            "homepage": url,
            "startup": "Homepage",
            "download_dir": "",
            "search_engine": "DuckDuckGo",
            "search_template": "",
            "theme": "Dark",
            "density": "Comfortable",
            "history_days": 0,
            "history_max": 0,
            "show_bookmarks_bar": False,
            "show_status_bar": False,
        },
    }
    profile = os.path.join(base, "foxium")
    os.makedirs(profile, exist_ok=True)
    with open(os.path.join(profile, "settings.json"), "w") as handle:
        json.dump(settings, handle)


def measure(url, timeout):
    base = tempfile.mkdtemp(prefix="foxium-nav-")
    log_path = os.path.join(base, "app.log")
    try:
        write_profile(base, url)
        env = dict(os.environ)
        env["XDG_DATA_HOME"] = base
        env["RUST_LOG"] = "foxium=debug"
        env.pop("FOXIUM_THEME", None)
        with open(log_path, "w") as log:
            process = subprocess.Popen(
                [APP], env=env, stdout=log, stderr=subprocess.STDOUT,
                stdin=subprocess.DEVNULL, start_new_session=True,
            )
        stages = {}
        deadline = time.time() + timeout
        try:
            while time.time() < deadline:
                time.sleep(0.2)
                if not os.path.exists(log_path):
                    continue
                with open(log_path, "rb") as handle:
                    handle.seek(0, os.SEEK_END)
                    size = handle.tell()
                    handle.seek(max(0, size - 65536))
                    text = handle.read().decode("utf-8", "replace")
                for name, ms in STAGE.findall(ANSI.sub("", text)):
                    stages.setdefault(name, int(ms))
                if "Complete" in stages and "first_frame" in stages:
                    break
            else:
                stages.setdefault("timeout", 1)
        finally:
            # SIGKILL: this is a measurement child, not the user's session.
            try:
                os.killpg(os.getpgid(process.pid), signal.SIGKILL)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        # Give the compositor a moment before the next run.
        time.sleep(0.5)
        return stages
    finally:
        if os.environ.get("G4_1_KEEP_LOG"):
            print("kept", base, file=sys.stderr)
        else:
            shutil.rmtree(base, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--label", required=True)
    parser.add_argument("--url", action="append", default=[])
    parser.add_argument("--local", action="append", default=[])
    parser.add_argument("--runs", type=int, default=2)
    parser.add_argument("--timeout", type=int, default=120)
    args = parser.parse_args()

    server = None
    if args.local:
        server = subprocess.Popen(
            [sys.executable, "-m", "http.server", "8767", "--bind", "127.0.0.1"],
            cwd=FIXTURES, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        time.sleep(0.8)

    targets = [("local " + name, "http://127.0.0.1:8767/" + name) for name in args.local]
    targets += [("web " + url, url) for url in args.url]

    results = []
    try:
        for name, url in targets:
            for run in range(1, args.runs + 1):
                print(f"measuring {name} run {run} ...", flush=True)
                stages = measure(url, args.timeout)
                row = {"label": args.label, "target": name, "run": run, **stages}
                results.append(row)
                print(
                    f"{args.label:14} {name:42} run {run}: "
                    f"started {stages.get('Started', '-')} ms, "
                    f"head {stages.get('HeadParsed', '-')} ms, "
                    f"complete {stages.get('Complete', '-')} ms, "
                    f"first frame {stages.get('first_frame', '-')} ms"
                    + (" TIMEOUT" if stages.get("timeout") else ""),
                    flush=True,
                )
    finally:
        if server:
            server.terminate()
    out = os.path.join(ROOT, "docs", "evidence", f"g4-1-nav-{args.label}.json")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w") as handle:
        json.dump(results, handle, indent=2)
    print("wrote", out)


if __name__ == "__main__":
    main()
