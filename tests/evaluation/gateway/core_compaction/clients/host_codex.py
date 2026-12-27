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
"""Codex 0.147.0 app-server. Read public notifications, do not control compaction."""

import json
import os
import queue
import subprocess
import threading
from pathlib import Path


def run(home, url, model, prompts, window):  # noqa: C901 - keep the per-session protocol transitions together
    exe = Path(os.environ["PC_STUDY_AGENTS"]) / "codex/node_modules/.bin/codex"
    cwd = home / "project"
    cwd.mkdir()
    config = home / ".codex"
    config.mkdir()
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "CODEX_HOME": str(config),
        "TMPDIR": str(home),
        "PC_STUDY_KEY": "pc-study-local",
    }
    options = {
        "model": model,
        "model_provider": "bench",
        "model_providers.bench.name": "Study",
        "model_providers.bench.base_url": url,
        "model_providers.bench.env_key": "PC_STUDY_KEY",
    }
    if window:
        options["model_context_window"] = window
    args = [str(exe), "app-server"]
    for k, v in options.items():
        args.extend(["-c", k + "=" + json.dumps(v)])
    proc = subprocess.Popen(
        args, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True
    )
    messages = queue.Queue()

    def read():
        for line in proc.stdout:
            messages.put(json.loads(line))
        messages.put(None)

    threading.Thread(target=read, daemon=True).start()

    def next_event():
        ev = messages.get(timeout=175)
        if ev is None:
            raise EOFError
        return ev

    def send(method, params, i=None):
        obj = {"method": method, "params": params}
        if i is not None:
            obj["id"] = i
        proc.stdin.write(json.dumps(obj) + "\n")
        proc.stdin.flush()

    def rpc(method, params):
        send(method, params, 1)
        while True:
            ev = next_event()
            if ev.get("id") == 1 and "method" not in ev:
                if "error" in ev:
                    raise RuntimeError(method)
                return ev["result"]

    result = []
    try:
        rpc("initialize", {"clientInfo": {"name": "pc_test", "version": "1.0"}, "capabilities": {}})
        send("initialized", {})
        thread = rpc("thread/start", {"approvalPolicy": "never", "sandbox": "read-only"})["thread"]["id"]
        for idx, prompt in enumerate(prompts):
            send("turn/start", {"threadId": thread, "input": [{"type": "text", "text": prompt}]}, idx + 2)
            row = {"input": None, "output": None, "cached": None, "compacted": False, "text": "", "status": "failed"}
            while True:
                ev = next_event()
                method = ev.get("method")
                data = ev.get("params", {})
                if "error" in ev and ev.get("id") == idx + 2:
                    break
                if method == "thread/tokenUsage/updated":
                    usage = data["tokenUsage"]
                    last = usage["last"]
                    row.update(
                        input=last["inputTokens"],
                        output=last["outputTokens"],
                        cached=last["cachedInputTokens"],
                        window=usage.get("modelContextWindow"),
                    )
                if method == "item/completed":
                    item = data["item"]
                    if item["type"] == "contextCompaction":
                        row["compacted"] = True
                    if item["type"] == "agentMessage":
                        row["text"] = item.get("text", "")
                if method == "turn/completed":
                    row["status"] = data["turn"]["status"]
                    break
            result.append(row)
            if row["status"] != "completed":
                break
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    return result
