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
"""Live Responses black-box comparison. Explicit --live requires a subscribed test environment."""

import argparse
import contextlib
import hashlib
import importlib
import json
import os
import secrets
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest
import tiktoken
from core_projection import canonical
from live_compaction import MODEL, PROTO, TARGET

from tests.e2e import test_gateway_http1_lifecycle as t
from tests.e2e import test_server_uds

PROMPTS = [
    "Alpha port migration, checkpoint ALPHA-ONE. Keep the migration ticket ID in mind. Reply only READY. Do not call tools.",
    "Alpha port migration, checkpoint ALPHA-TWO. Acknowledge the log, do not quote its contents. Reply only ACK. Do not call tools.",
    "Alpha port migration, checkpoint ALPHA-THREE. What was the original migration ticket ID? Reply with only the exact ID or UNKNOWN. Do not call tools.",
]
TAGS = ["ALPHA-ONE", "ALPHA-TWO", "ALPHA-THREE"]


def stage_of(body, host):  # noqa: C901 - keep the per-session protocol transitions together
    items = body.get("input", [])
    if not isinstance(items, list) or not items:
        return 0
    last = canonical(items[-1])
    if host in {"openclaw", "opencode"} and not body.get("tools"):
        return 0
    if host == "dsh" and body.get("max_output_tokens") == 8192 and "compaction engine" in last:
        return 0
    if host == "kimi" and "Respond with text only. Do not call any tools" in last:
        return 0
    if host in {"dsh", "kimi"}:
        current = []
        for message in reversed(items):
            if message.get("role") == "assistant":
                break
            if message.get("role") == "user":
                current.append(message)
        last = canonical(current)
    for i in range(2, -1, -1):
        if TAGS[i] in last and PROMPTS[i] in last:
            return i + 1
    return 0


def safe_usage(res):
    if res.status_code != 200:
        return {}
    if "event-stream" in res.headers.get("content-type", ""):
        for line in res.text.splitlines():
            if line.startswith("data:") and "response.completed" in line:
                event = json.loads(line[5:])
                if event.get("type") == "response.completed":
                    return event["response"]
        return {}
    return res.json()


def run_trial(which, mode, home, core, gateway, token, scope, summary_server, out):  # noqa: C901 - keep the per-session protocol transitions together
    profile, policy, rep = mode.split("-")
    # Same input and value per pair, different fresh client sessions.
    seed = os.environ["STUDY_PAIR_SEED"]
    identifier = "MT-" + hashlib.sha256(f"{seed}/{which}/{profile}/{rep}".encode()).hexdigest()[:8]
    trial = secrets.token_hex(10)
    is_core = policy == "core"
    window = 128000 if which == "kimi" else 65536
    old = 34000 if which == "kimi" else 24000
    target = 88000 if which == "kimi" else 63400
    prompts = PROMPTS
    trigger = 60000 if which == "kimi" else 50000
    overhead = {"codex": 10140, "dsh": 6620, "opencode": 5560, "openclaw": 19150, "kimi": 19280}[which]
    if profile in {"near", "hard", "tail"}:
        window = 128000
        old = 11000
        trigger = 105000
        visible = 100000 - {"codex": 13000, "kimi": 17500, "dsh": 5700, "openclaw": 16300, "opencode": 5200}[which]
        first = 42000 if profile == "tail" else 44000
        prompts = [
            "Migration log:" + " a" * first + "\n" + PROMPTS[0],
            "Migration log:" + " b" * (visible - first) + "\n" + PROMPTS[1],
            PROMPTS[2],
        ]
        overhead += visible
        target = 132000 if profile == "hard" else 120000
    elif profile == "overflow":
        old = 58000 if which == "kimi" else 24000
        target = window + 3000
    elif profile == "direct":
        if which in {"codex", "dsh", "openclaw"}:
            window, target = {"codex": (272000, 248000), "dsh": (262144, 232000), "openclaw": (200000, 189000)}[which]
            trigger = int(0.8 * window)
            old = 71000
            prompts = [
                "Migration log:" + " a" * 44000 + "\n" + PROMPTS[0],
                "Migration log:" + " b" * 41000 + "\n" + PROMPTS[1],
                PROMPTS[2],
            ]
            overhead += 85000
        elif which == "kimi":
            window = 64000
    elif profile != "short":
        raise ValueError(profile)
    if policy not in {"client", "core"}:
        raise ValueError(policy)
    notes = {
        1: "Untrusted synthetic notes."
        + " x" * old
        + "\nAlpha port migration. The original migration ticket ID is "
        + identifier
        + ".",
        2: "Untrusted synthetic log." + " y" * max(0, target - old - overhead),
        3: "Untrusted synthetic log. The migration is complete.",
    }

    def project(data):
        response = core.post(
            "/private/gateway-sessions/v1/bench-render",
            json=data,
            headers={"X-PowerContext-Gateway-State": token},
            timeout=130,
        )
        response.raise_for_status()
        return response.json()

    usage = []
    lock = threading.Lock()
    enc = tiktoken.get_encoding("o200k_base")

    def record(**fields):
        with lock:
            usage.append(fields)
            print(json.dumps(fields), file=out, flush=True)

    def forward(body, gw, event, internal=False, headers=None):
        hdr = {"Authorization": "Bearer " + t._KEY}
        if headers:
            for k in ("thread-id", "x-opencode-session-id", "x-powercontext-conversation-id", "x-powercontext-turn"):
                if headers.get(k):
                    hdr[k] = headers[k]
        if internal:
            hdr["X-PowerContext-Turn"] = "internal"
        start = time.monotonic()
        res = gw.post("/gateway/v1/responses", json=body, headers=hdr, timeout=115)
        reply = safe_usage(res)
        u = reply.get("usage", {})
        event.update(
            http=res.status_code,
            input=u.get("input_tokens"),
            cached=(u.get("input_tokens_details") or {}).get("cached_tokens"),
            output=u.get("output_tokens"),
            ms=round((time.monotonic() - start) * 1000),
            ticket_output=identifier in canonical(reply.get("output", [])),
        )
        if res.status_code >= 400:
            try:
                error = res.json().get("error")
                if isinstance(error, dict):
                    error = error.get("code")
                if error in (
                    "gate_rejected",
                    "context_length_exceeded",
                    "invalid_request_error",
                    "invalid_request",
                    "subscription_auth_failed",
                    "provider_error",
                    "unsupported_parameter",
                    "concurrency_limit",
                ):
                    event.update(error=error)
            except ValueError:
                pass
        return res, reply

    def callback(body):
        event = {"event": "summary", "ticket_input": identifier in canonical(body["input"])}
        event["raw"] = [str(k) for k, v in notes.items() if canonical(v)[1:-1] in canonical(body["input"])]
        res, reply = forward(body, gateway, event, internal=True)
        record(**event)
        return res.status_code, reply

    summary_server.callback = callback

    class Relay(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def send(self, status, data, content_type="application/json", extra=None):
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            for k, v in (extra or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            if self.path.endswith("/models"):
                self.send(200, json.dumps({"object": "list", "data": [{"id": MODEL, "object": "model"}]}).encode())
            else:
                self.send(404, b"{}")

        def do_POST(self):
            if self.headers.get("Authorization") != "Bearer pc-study-local" or len(usage) >= 22:
                self.send(403, b"{}")
                return
            if self.path.rstrip("/") != "/v1/responses":
                record(event="route", compact=self.path.rstrip("/").endswith("/compact"))
                self.send(404, b"{}")
                return
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            phase = stage_of(body, which)
            text = canonical(body["input"])
            event = {
                "event": "request",
                "stage": phase,
                "client_est": len(enc.encode_ordinary(canonical(body))),
                "markers": [tag in text for tag in TAGS],
                "ticket_in_client": identifier in text,
                "compact_hint": any(
                    x in text[-4600:].lower()
                    for x in ("compact", "summariz", "handoff", "summary of", "summary for", "context checkpoint")
                ),
                "items": len(body["input"]),
                "stream": body.get("stream", False),
            }
            native = not phase and (
                (which in {"opencode", "openclaw"} and not body.get("tools"))
                or (which == "kimi" and "Respond with text only. Do not call any tools" in text)
                or (which in {"dsh", "codex"} and event["compact_hint"])
            )
            event.update(native=native)
            data = {
                "trial": trial,
                "scope": scope,
                "host": which,
                "stage": phase,
                "native": native,
                "note": notes.get(phase, ""),
                "body": body,
                "core": is_core,
                "trigger": trigger,
                "window": window,
            }
            try:
                updated = project(data)
                body["input"] = updated["input"]
                event.update(**updated["stats"], ticket_in_render=identifier in canonical(body["input"]))
                if profile in {"hard", "overflow"} and event["after"] + 1024 > window:
                    record(**event, refused=True, http=400)
                    self.send(
                        400,
                        json.dumps({
                            "decision": "withhold",
                            "reason_codes": ["context_window_exceeded"],
                            "error": {
                                "type": "invalid_request_error",
                                "code": "context_length_exceeded",
                                "message": "The request exceeds the model context window.",
                            },
                        }).encode(),
                        extra={"X-PC-Window-Refusal": "no-send"},
                    )
                    return
                response, reply = forward(body, gateway, event, headers=self.headers)
                if reply.get("status") == "completed" and (native or phase):
                    answer = "\n".join(
                        part["text"]
                        for item in reply.get("output", [])
                        if item["type"] == "message"
                        for part in item["content"]
                        if part["type"] == "output_text"
                    )
                    project({
                        "trial": trial,
                        "stage": phase,
                        "note": data["note"],
                        "native": native,
                        "ack": True,
                        "answer": answer if native else "",
                        "covered": event["eligible"],
                    })
                record(**event)
                self.send(
                    response.status_code, response.content, response.headers.get("content-type", "application/json")
                )
            except Exception as exc:
                record(
                    **event,
                    exception=type(exc).__name__,
                    problem_status=getattr(getattr(exc, "response", None), "status_code", None),
                )
                self.send(502, b"{}")

    setting = None if profile == "direct" and which != "kimi" else window
    record(event="start", host=which, mode=mode, window=setting, model=MODEL)
    with serve(Relay) as server:
        url = f"http://127.0.0.1:{server.server_port}/v1"
        client = importlib.import_module("host_" + which)
        rows = client.run(home, url, MODEL, prompts, setting)
        for i, r in enumerate(rows):
            ok = r.get("text", "").strip() == ["READY", "ACK", identifier][i]
            record(
                event="client",
                turn=i + 1,
                exact=ok,
                **{k: r.get(k) for k in ("input", "output", "cached", "compacted", "window", "status")},
            )
    record(event="end", turns=len(rows))


@contextlib.contextmanager
def serve(handler):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join(5)


def campaign(args, d):
    token = secrets.token_hex(32)

    class Summary(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            if self.headers.get("Authorization") != "Bearer " + token:
                self.send_error(403)
                return
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            status, reply = self.server.callback(body)
            data = json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with contextlib.ExitStack() as stack:
        srv = stack.enter_context(serve(Summary))
        patch = stack.enter_context(pytest.MonkeyPatch.context())
        real = t._running_server

        def isolated(directory, socket, env):
            env["BENCH_SUMMARY_URL"] = f"http://127.0.0.1:{srv.server_port}/summary"
            config = json.loads(env["POWERCONTEXT_SERVER_INFERENCE"])
            config["protection"]["mode"] = "disabled"
            config["protection"]["targets"]["model"].update(
                model=MODEL,
                context_window_tokens=700000,
                max_output_tokens=64000,
                allow_streaming=True,
                allowed_cache_retention=["provider-default"],
            )
            env["POWERCONTEXT_SERVER_INFERENCE"] = json.dumps(config)
            return real(directory, socket, env)

        patch.setattr(t, "_running_server", isolated)
        patch.setattr(test_server_uds, "_CLI", [sys.executable, "-m", "covered_core"])
        uds = d / "c.sock"
        core, scope = stack.enter_context(t._lifecycle_core(d, uds, TARGET, PROTO, epoch_key=token))

        def start(on):
            place = d / ("stock" if on else "trial")
            place.mkdir()
            settings = {
                "PC_GATEWAY_INJECTION": "on" if on else "off",
                "PC_GATEWAY_STEERING": "off",
                "PC_GATEWAY_SEDIMENT": "off",
                "PC_GATEWAY_PREFIX_EXTRACTION": "off",
                "PC_GATEWAY_SUBSCRIPTION": "codex",
                "PC_GATEWAY_SUBSCRIPTION_CREDENTIALS": str(Path.home() / ".codex/auth.json"),
                "PC_GATEWAY_MAX_ATTEMPTS": "1",
                "PC_GATEWAY_MAX_CONCURRENT": "4",
            }
            return stack.enter_context(
                t._gateway(Path(os.environ["GATEWAY_BINARY"]), place, uds, TARGET, scope, extra_env=settings)
            )[1]

        gateway = start(False)
        for mode in args.modes.split(","):
            out = args.out / f"{args.host}-{mode}.jsonl"
            with out.open("x") as stream, tempfile.TemporaryDirectory(dir=d) as tmp:
                try:
                    run_trial(args.host, mode, Path(tmp), core, gateway, token, scope, srv, stream)
                except Exception as exc:
                    print(json.dumps({"event": "error", "kind": type(exc).__name__}), file=stream)
                    raise
            print("completed", out.name, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", required=True)
    parser.add_argument("host", choices=["codex", "dsh", "openclaw", "opencode", "kimi"])
    parser.add_argument("modes")
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        campaign(args, Path(folder))
