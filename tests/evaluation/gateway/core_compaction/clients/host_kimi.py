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
"""Kimi Code in print mode. Supply a fresh, private home per trial.

npm install --prefix "$PC_STUDY_AGENTS/kimi" @moonshot-ai/kimi-code@2.1.1 node@22.22.0
"""

import json
import os
import subprocess
from pathlib import Path


def run(home: Path, url: str, model: str, prompts: list[str], window: int | None) -> list[dict]:  # noqa: C901 - keep the per-session protocol transitions together
    home = home.resolve()
    agents = Path(os.environ.get("PC_STUDY_AGENTS", Path(__file__).resolve().parents[1] / "agents"))
    binaries = agents.resolve() / "kimi/node_modules/.bin"
    state = home / ".kimi-code"
    cwd = home / "workspace"
    for folder in (state, cwd, home / "tmp", home / "cache", home / "config", home / "data", home / "state"):
        folder.mkdir(exist_ok=True)
    env = {
        "PATH": f"{binaries}:/usr/local/bin:/usr/bin:/bin",
        "HOME": str(home),
        "LANG": "C.UTF-8",
        "TMPDIR": str(home / "tmp"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
        "KIMI_CODE_HOME": str(state),
        "KIMI_CODE_NO_AUTO_UPDATE": "1",
        "KIMI_DISABLE_TELEMETRY": "1",
        "DO_NOT_TRACK": "1",
    }
    size = window or 64000  # The custom provider needs an explicit context length.
    (state / "config.toml").write_text(
        f"""default_model = "gateway"
[providers.pc]
type = "openai_responses"
base_url = {json.dumps(url)}
api_key = "pc-study-local"
[models.gateway]
provider = "pc"
model = {json.dumps(model)}
max_context_size = {size}
max_output_size = 32000
capabilities = ["tool_use"]
"""
    )
    rows = []
    offset = 0
    session = None
    for prompt in prompts:
        args = [str(binaries / "kimi"), "--output-format", "stream-json", "-p", prompt]
        if session:
            args.extend(["--resume", session])
        row = {
            "text": "",
            "input": None,
            "cached": None,
            "output": None,
            "compacted": None,
            "status": "failed",
            "window": size,
        }
        rows.append(row)
        try:
            proc = subprocess.run(
                args, env=env, cwd=cwd, capture_output=True, text=True, timeout=220, stdin=subprocess.DEVNULL
            )
        except subprocess.TimeoutExpired:
            row["status"] = "timeout"
            break
        for line in proc.stdout.splitlines():
            event = json.loads(line)
            if event.get("role") == "assistant" and isinstance(event.get("content"), str):
                row["text"] = event["content"]
            if event.get("type") == "session.resume_hint":
                session = event["session_id"]
        files = list(state.glob("sessions/*/session_*/agents/main/wire.jsonl"))
        if len(files) != 1 or not session or files[0].parents[2].name != session:
            row["status"] = "session_error"
            break
        row["compacted"] = False
        with files[0].open("rb") as wire:
            wire.seek(offset)
            for line in wire:
                event = json.loads(line)
                if event["type"] == "context.apply_compaction":
                    row["compacted"] = True
                if event["type"] == "usage.record" and event.get("usageScope") == "turn":
                    usage = event["usage"]
                    cached = usage.get("inputCacheRead", 0)
                    total = usage["inputOther"] + cached + usage.get("inputCacheCreation", 0)
                    row.update(input=total, cached=cached, output=usage["output"])
            offset = wire.tell()
        if proc.returncode or not row["text"]:
            break
        row["status"] = "ok" if row["input"] is not None else "missing_usage"
    return rows
