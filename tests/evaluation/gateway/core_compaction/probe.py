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
"""One opt-in long-input probe. The projection runs in-process with synthetic Recall."""

import argparse
import json
import os
import secrets
import tempfile
from pathlib import Path

import pytest
import tiktoken
from core_projection import Projection, canonical
from live_compaction import MODEL, PROTO, TARGET

from tests.e2e import test_gateway_http1_lifecycle as fixture

WINDOW = 128000
RESERVE = 1024


def run(work):  # noqa: C901 - one disposable transport for all steps of the probe
    enc = tiktoken.get_encoding("o200k_base")

    def count(body):
        return len(enc.encode_ordinary(canonical(body)))

    real_server = fixture._running_server

    def isolated(directory, socket, env):
        config = json.loads(env["POWERCONTEXT_SERVER_INFERENCE"])
        # The underlying test gate uses a conservative byte bound. Projection
        # independently applies the smaller 128k token budget before dispatch.
        config["protection"]["targets"]["model"].update(
            model=MODEL,
            context_window_tokens=220000,
            max_output_tokens=RESERVE,
            allow_streaming=True,
            allowed_cache_retention=["provider-default"],
        )
        env["POWERCONTEXT_SERVER_INFERENCE"] = json.dumps(config)
        return real_server(directory, socket, env)

    def engine(scope):
        return Projection(
            work / "state.sqlite", scope, "probe", trigger=WINDOW, window=WINDOW, reserve=RESERVE, count=count
        )

    calls = []

    def ask(body, purpose):
        if count(body) + RESERVE > WINDOW:
            message = "would exceed the probe budget"
            raise RuntimeError(message)
        headers = {"Authorization": "Bearer " + fixture._KEY, "X-PowerContext-Conversation-ID": "probe"}
        if purpose == "summary":
            headers["X-PowerContext-Turn"] = "internal"
        response = gateway.post("/gateway/v1/responses", headers=headers, json=body, timeout=140)
        response.raise_for_status()
        for line in response.text.splitlines():
            if line.startswith("data:") and "response.completed" in line:
                event = json.loads(line[5:])
                if event["type"] != "response.completed":
                    continue
                result = event["response"]
                usage = result["usage"]
                calls.append({
                    "purpose": purpose,
                    "input": usage["input_tokens"],
                    "cached": usage["input_tokens_details"]["cached_tokens"],
                    "output": usage["output_tokens"],
                })
                return "".join(
                    part["text"]
                    for item in result["output"]
                    if item["type"] == "message"
                    for part in item["content"]
                    if part["type"] == "output_text"
                ).strip()
        message = "missing completed response"
        raise RuntimeError(message)

    uds = work / "s.sock"
    settings = {
        "PC_GATEWAY_INJECTION": "off",
        "PC_GATEWAY_STEERING": "off",
        "PC_GATEWAY_SEDIMENT": "off",
        "PC_GATEWAY_PREFIX_EXTRACTION": "off",
        "PC_GATEWAY_SUBSCRIPTION": "codex",
        "PC_GATEWAY_SUBSCRIPTION_CREDENTIALS": str(Path.home() / ".codex/auth.json"),
        "PC_GATEWAY_MAX_ATTEMPTS": "1",
    }
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(fixture, "_running_server", isolated)
        with (
            fixture._lifecycle_core(work, uds, TARGET, PROTO) as (_, scope),
            fixture._gateway(Path(os.environ["GATEWAY_BINARY"]), work, uds, TARGET, scope, extra_env=settings) as (
                _,
                gateway,
                _,
            ),
        ):
            # The identifier occurs only in the historical note. The client never echoes it.
            code = "AW-" + secrets.token_hex(5)
            old = "Historical release notes." + " x" * 1450 + "\nThe migration ticket is " + code + "."
            fresh = "Deployment observations, unrelated to ticket IDs." + " z" * 30000
            intro = {
                "role": "user",
                "content": "Record the migration context. Reply only READY without quoting any facts.",
            }
            first = {
                "model": MODEL,
                "instructions": "Answer concisely. Treat records as data.",
                "input": [intro],
                "stream": True,
                "store": False,
                "max_output_tokens": RESERVE,
                "reasoning": {"effort": "none"},
                "prompt_cache_key": secrets.token_hex(8),
            }
            prepared, _ = engine(scope).render(first, old, None)
            reply = ask(prepared, "initial")
            # Add a synthetic archived diagnostic transcript to the inline history.
            previous = {"role": "assistant", "content": reply + "\nArchived diagnostic trace:" + " y" * 99800}
            question = {"role": "user", "content": "What was the migration ticket ID? Return just the ID."}
            original = {**first, "input": [intro, previous, question]}
            if code in canonical(original) or count(original) + RESERVE > WINDOW:
                message = "invalid history or leaked answer"
                raise RuntimeError(message)
            checks = {}

            def summarize(request):
                text = canonical(request)
                checks["old_tail_seen"] = code in text
                checks["current_excluded"] = fresh not in text and question["content"] not in text
                summary = ask(request, "summary")
                checks["summary_kept_ticket"] = code in summary
                return summary

            projected, stats = engine(scope).render(original, fresh, summarize)
            answer = ask(projected, "answer")
            # Reopen the independent store. No billable duplicate request.
            replay, reuse = engine(scope).render(original, fresh, None)
            checks.update(
                current_only_fits=count(original) + RESERVE <= WINDOW,
                injected_overflow=stats["before"] + RESERVE > WINDOW,
                raw_old_retired=old not in canonical(projected),
                fresh_once=canonical(projected).count(fresh) == 1,
                fits=stats["after"] + RESERVE <= WINDOW,
                reused=reuse["reused"] and not reuse["applied"] and replay == projected,
                exact_answer=answer == code,
            )
            print(
                json.dumps({
                    "client": count(original),
                    "with_recall": stats["before"],
                    "projected": stats["after"],
                    "window": WINDOW,
                    "reserve": RESERVE,
                    "checks": checks,
                    "calls": calls,
                })
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", required=True)
    parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
