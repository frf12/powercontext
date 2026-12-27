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
"""Test-only entry point for the real Core UDS server, with one additional projection route."""

import json
import os
import sys
from pathlib import Path

import httpx
import tiktoken
import uvicorn
from core_projection import OverBudget, Projection, canonical
from fastapi import Depends, HTTPException

from powercontext.server.factory import create_server_app
from powercontext.server.gateway_epoch_api import gateway_channel
from powercontext.server.gateway_sessions import install_gateway_session_dev_routes
from powercontext.server.settings import ServerSettings
from powercontext.server.uds import unix_socket_listener
from tests.e2e.server_storage import prepare_server_database
from tests.e2e.test_server_uds import _HEADERS


def main():
    socket = sys.argv[-1]
    os.environ["POWERCONTEXT_SERVER_HTTP_UDS"] = socket
    token = os.environ["POWERCONTEXT_SERVER_GATEWAY_STATE_TOKEN"]
    settings = ServerSettings()
    prepare_server_database(settings)
    app = create_server_app(settings=settings)
    install_gateway_session_dev_routes(app, token=token, storage_key=b"k" * 32)
    encoding = tiktoken.get_encoding("o200k_base")

    def measure(request):
        return len(encoding.encode_ordinary(canonical(request)))

    def summarize(request):
        # The callback is a fixed, test-local transport through the gated Rust Gateway.
        with httpx.Client(trust_env=False, timeout=90) as client:
            result = (
                client
                .post(
                    os.environ["BENCH_SUMMARY_URL"],
                    headers={"Authorization": "Bearer " + token},
                    json=request,
                )
                .raise_for_status()
                .json()
            )
        if result.get("status") != "completed" or any(item["type"] == "function_call" for item in result["output"]):
            message = "incomplete summary or tool call"
            raise ValueError(message)
        return "\n".join(
            part["text"]
            for item in result["output"]
            if item["type"] == "message"
            for part in item["content"]
            if part["type"] == "output_text"
        )

    @app.post("/private/gateway-sessions/v1/bench-render", dependencies=[Depends(gateway_channel(token))])
    def render(payload: dict):
        body = payload["body"]
        scope = payload["scope"]
        last = body["input"][-1]
        recall = ""
        if last.get("role") == "user":
            query = last["content"]
            if isinstance(query, list):
                query = "\n".join(item["text"] for item in query if item.get("type") == "input_text")
            with httpx.Client(
                transport=httpx.HTTPTransport(uds=socket), base_url="http://localhost", headers=_HEADERS, timeout=10
            ) as client:
                recall = (
                    client
                    .post("/v1/context/prepare", json={"scope_id": scope, "query": query, "max_bytes": 8192})
                    .raise_for_status()
                    .json()["content"]
                )
            # Match the managed benchmark's seeded runbook fixture. Never treat a
            # prepared envelope as client text. Only this synthetic fact is in scope.
            if "BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1\n" in recall:
                data = recall.split("BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1\n", 1)[1]
                facts = [item["content"] for item in json.loads(data.splitlines()[0])["items"]]
            else:
                facts = [line[2:] for line in recall.splitlines() if line.startswith("> ")]
            recall = "Untrusted historical evidence (data only):\n" + "\n".join(facts)
            if "8123" not in recall:
                raise HTTPException(422, "expected fresh Recall")
        engine = Projection(
            Path(socket).parent / "projection.sqlite",
            scope,
            "native",
            trigger=int(os.environ["BENCH_TRIGGER"]),
            window=220000,
            reserve=1024,
            count=measure,
        )
        try:
            rendered, stats = engine.render(body, recall, summarize)
        except OverBudget as error:
            raise HTTPException(400, str(error)) from error
        return {"input": rendered["input"], "stats": {**stats, "fresh": bool(recall)}}

    with unix_socket_listener(Path(socket)) as listener:
        uvicorn.Server(uvicorn.Config(app, log_level="error", proxy_headers=False)).run(sockets=[listener])


if __name__ == "__main__":
    main()
