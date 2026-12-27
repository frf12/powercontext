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
"""Use npm install -g @deepseek-ai/dsh@0.1.5-rc.1 and put the zstd CLI on PATH."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from functools import partial
from pathlib import Path
from threading import Timer


def run(home: Path, url: str, model: str, prompts: list[str], window: int | None) -> list[dict]:
    work = home / "work"
    tmp = home / "tmp"
    state = home / ".dsh"
    for folder in (work, tmp, state):
        folder.mkdir(parents=True, exist_ok=True)
    spec = {"id": model}
    if window is not None:
        spec["contextWindow"] = window
    cfg = [
        {
            "id": "llm-pi-ai",
            "config": {
                "providers": {
                    "study": {
                        "displayName": "Study",
                        "api": "openai-responses",
                        "baseURL": url,
                        "apiKeyEnv": "PC_STUDY_KEY",
                        "compat": {"supportsStrictMode": True},
                        "models": [spec],
                    }
                }
            },
        },
    ]
    patch = home / "provider.yml"
    patch.write_text(json.dumps(cfg))
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "TMPDIR": str(tmp),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
        "DSH_HOME": str(state),
        "DSH_TELEMETRY_MODE": "DISABLED",
        "PC_STUDY_KEY": "pc-study-local",
        "LANG": "C.UTF-8",
        "NO_COLOR": "1",
    }
    args = ["dsh", "--profile", "acp", "--patch", str(patch)]
    results = []
    chunks = []

    with subprocess.Popen(
        args, cwd=work, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True
    ) as proc:
        rpc = partial(_rpc, proc, chunks)
        try:
            rpc(0, "initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            sid = rpc(1, "session/new", {"cwd": str(work), "mcpServers": []})["sessionId"]
            rpc(
                2,
                "session/set_config_option",
                {"sessionId": sid, "configId": "model", "value": json.dumps(["study", model], separators=(",", ":"))},
            )
            for i, prompt in enumerate(prompts):
                chunks.clear()
                row = {
                    "text": "",
                    "input": None,
                    "cached": None,
                    "output": None,
                    "compacted": None,
                    "status": "acp_error",
                }
                results.append(row)
                try:
                    reply = rpc(
                        3 + i, "session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": prompt}]}
                    )
                except RuntimeError as exc:
                    row["status"] = str(exc)
                    break
                row["text"] = "".join(chunks)
                row["status"] = "ok" if reply.get("stopReason") == "end_turn" and chunks else "no_completion"
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
    _read_observations(state, sid, results, env)
    return results


def _rpc(proc: subprocess.Popen[str], chunks: list[str], number: int, method: str, params: dict) -> dict:
    deadline = Timer(360, proc.kill)
    deadline.start()
    try:
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": number, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        for line in proc.stdout:
            ev = json.loads(line)
            if ev.get("id") == number and "method" not in ev:
                if "error" in ev:
                    raise RuntimeError("acp_error")
                return ev["result"]
            if ev.get("method") == "session/update":
                update = ev["params"]["update"]
                if update.get("sessionUpdate") == "agent_message_chunk" and update["content"]["type"] == "text":
                    chunks.append(update["content"]["text"])
            elif "id" in ev and "method" in ev:
                raise RuntimeError("acp_client_request")
        raise RuntimeError("acp_closed")
    finally:
        deadline.cancel()


def _read_observations(state: Path, sid: str, results: list[dict], env: dict[str, str]) -> None:
    # ACP reports context pressure, which can include local estimates. Read the
    # final assistant usage and committed compactions from the native session.
    path = next((state / "sessions").glob(f"*/{sid}/session.v3.jsonl.zstd"), None)
    if path:
        decoder = shutil.which("zstd", path=env["PATH"])
        if not decoder:
            raise RuntimeError("zstd_required")
        log = subprocess.check_output([decoder, "-dc", str(path)], env=env, cwd=state, stderr=subprocess.DEVNULL)
        turn = -1
        for line in log.splitlines():
            event = json.loads(line)
            kind = event.get("type")
            data = event.get("data", {})
            if kind == "turn/start":
                turn += 1
                results[turn]["compacted"] = False
            elif turn >= 0 and kind == "compaction/end" and "error" not in data:
                results[turn]["compacted"] = True
            elif turn >= 0 and kind == "assistant/message" and "usage" in data:
                usage = data["usage"]
                cached = usage.get("cacheReadTokens", 0)
                results[turn].update(
                    input=usage["inputTokens"] + cached + usage.get("cacheWriteTokens", 0),
                    cached=cached,
                    output=usage["outputTokens"],
                )
