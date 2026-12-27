# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
# http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
"""OpenCode in non-interactive mode. Supply a fresh, private home per trial.

npm install --prefix "$PC_STUDY_AGENTS/opencode" opencode-ai@1.19.6
"""

import json
import os
import sqlite3
import subprocess
from contextlib import closing
from pathlib import Path


def _read_turn(db: sqlite3.Connection, session: str, previous: set[str], row: dict) -> None:
    # A single command may also generate a summary and a synthetic follow-up.
    # Score the answer to the actual user prompt and keep its own model counters.
    sql = "SELECT id, data FROM message WHERE session_id=? ORDER BY time_created, id"
    row["compacted"] = False
    for key, raw in db.execute(sql, (session,)):
        if key in previous:
            continue
        previous.add(key)
        msg = json.loads(raw)
        if msg.get("role") != "assistant":
            continue
        if msg.get("summary"):
            row["compacted"] |= msg.get("finish") == "stop" and not msg.get("error")
            continue
        parts = "SELECT data FROM part WHERE message_id=? ORDER BY time_created, id"
        parent = (json.loads(p[0]) for p in db.execute(parts, (msg["parentID"],)))
        if not any(p["type"] == "text" and not p.get("synthetic") for p in parent):
            continue
        answer = (json.loads(p[0]) for p in db.execute(parts, (key,)))
        row["text"] = "".join(p["text"] for p in answer if p["type"] == "text" and not p.get("synthetic"))
        usage = msg.get("tokens")
        if usage and msg.get("finish") and not msg.get("error"):
            cache = usage["cache"]
            total = usage["input"] + cache["read"] + cache["write"]
            row.update(input=total, cached=cache["read"], output=usage["output"] + usage.get("reasoning", 0))


def run(home: Path, url: str, model: str, prompts: list[str], window: int | None) -> list[dict]:
    home = home.resolve()
    agents = Path(os.environ.get("PC_STUDY_AGENTS", Path(__file__).resolve().parents[1] / "agents"))
    binary = agents.resolve() / "opencode/node_modules/.bin/opencode"
    config = home / "config/opencode"
    cwd = home / "workspace"
    for folder in (config, cwd, home / "tmp", home / "cache", home / "data", home / "state"):
        folder.mkdir(parents=True, exist_ok=True)
    env = {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": str(home),
        "LANG": "C.UTF-8",
        "TMPDIR": str(home / "tmp"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
        "OPENCODE_DISABLE_MODELS_FETCH": "true",
        "OPENCODE_DISABLE_AUTOUPDATE": "true",
        "DO_NOT_TRACK": "1",
    }
    settings = {"name": model}
    if window:
        settings["limit"] = {"context": window, "output": 8192}
    provider = {
        "npm": "@ai-sdk/openai",
        "name": "Study",
        "options": {"baseURL": url, "apiKey": "pc-study-local"},
        "models": {model: settings},
    }
    settings = {"enabled_providers": ["pc"], "model": f"pc/{model}", "provider": {"pc": provider}}
    (config / "opencode.json").write_text(json.dumps(settings))
    database = home / "data/opencode/opencode.db"
    rows = []
    session = None
    previous = set()
    for prompt in prompts:
        args = [str(binary), "run", "--format", "json", "--pure", "-m", f"pc/{model}"]
        args += ["--session", session] if session else ["--title", "Study"]
        row = {
            "text": "",
            "input": None,
            "cached": None,
            "output": None,
            "compacted": None,
            "status": "failed",
            "window": window,
        }
        rows.append(row)
        try:
            proc = subprocess.run(args, env=env, cwd=cwd, capture_output=True, text=True, input=prompt, timeout=220)
        except subprocess.TimeoutExpired:
            row["status"] = "timeout"
            break
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.startswith("{")]
        ids = {e["sessionID"] for e in events if e.get("sessionID")}
        if len(ids) != 1 or (session and session not in ids) or not database.exists():
            row["status"] = "session_error"
            break
        session = ids.pop()
        with closing(sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True)) as db:
            _read_turn(db, session, previous, row)
        if proc.returncode or any(e.get("type") == "error" for e in events) or not row["text"]:
            break
        row["status"] = "ok" if row["input"] is not None else "missing_usage"
    return rows
