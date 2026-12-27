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
"""Run the CLI installed by npm install -g openclaw@2026.5.4 against a custom Responses URL."""

from __future__ import annotations

import json
import os
import subprocess
import uuid
from pathlib import Path


def run(home: Path, url: str, model: str, prompts: list[str], window: int | None) -> list[dict]:
    work = home / "work"
    tmp = home / "tmp"
    state = home / ".openclaw"
    for folder in (work, tmp, state):
        folder.mkdir(parents=True, exist_ok=True)
    spec = {"id": model, "name": model}
    if window is not None:
        spec["contextWindow"] = window
    cfg = {
        "models": {
            "providers": {
                "study": {
                    "api": "openai-responses",
                    "baseUrl": url,
                    "apiKey": "pc-study-local",
                    "models": [spec],
                }
            }
        },
        "agents": {"defaults": {"model": {"primary": "study/" + model}, "workspace": str(work)}},
    }
    config = state / "openclaw.json"
    config.write_text(json.dumps(cfg))
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "TMPDIR": str(tmp),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
        "OPENCLAW_STATE_DIR": str(state),
        "OPENCLAW_CONFIG_PATH": str(config),
        "LANG": "C.UTF-8",
        "NO_COLOR": "1",
    }
    session = str(uuid.uuid4())
    result = []
    for prompt in prompts:
        args = ["openclaw", "agent", "--local", "--json", "--session-id", session, "--message", prompt]
        failed = {"text": "", "input": None, "cached": None, "output": None, "compacted": None}
        try:
            cp = subprocess.run(
                args,
                env=env,
                cwd=work,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                timeout=360,
            )
            report = json.loads(cp.stdout)
        except subprocess.TimeoutExpired:
            result.append({**failed, "status": "timeout"})
            break
        except json.JSONDecodeError:
            result.append({**failed, "status": "cli_error"})
            break
        meta = report.get("meta", {}).get("agentMeta") or {}
        # Pi reports uncached input and cache hits separately in its JSON CLI report.
        usage = meta.get("usage") or {}
        text = "\n".join(p.get("text") or "" for p in report.get("payloads", []) if not p.get("isError"))
        if cp.returncode or not usage or not text:
            result.append({**failed, "status": "no_completion"})
            break
        cached = usage.get("cacheRead", 0)
        result.append({
            "text": text,
            "input": usage.get("input", 0) + cached + usage.get("cacheWrite", 0),
            "cached": cached,
            "output": usage.get("output"),
            "compacted": bool(meta.get("compactionCount")),
            "status": "ok",
        })
    return result
