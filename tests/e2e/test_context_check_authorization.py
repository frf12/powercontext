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

"""Public prepare/check never turn historical text into lasting authority."""

import asyncio
import json
from hashlib import sha256
from typing import Any

import pytest
from pydantic import SecretStr

from powercontext.builtin.inference.privacy import InferenceProtectionConfig, UpstreamProfile
from powercontext.builtin.runtime import InferenceConfig
from tests.e2e.test_access_control_regressions import _grant, _scope, _server
from tests.e2e.test_atomic_memory_prepare_lifecycle import _change, _remember, _revoke


def _inference(mode="enforcing"):
    return InferenceConfig(
        protection=InferenceProtectionConfig(
            mode=mode,
            forbidden_values=(SecretStr("synthetic-forbidden-value"),),
            targets={
                "model": UpstreamProfile(
                    endpoint="https://model.example/v1/chat/completions",
                    model="test",
                    protocol="openai-chat",
                    context_window_tokens=65536,
                    max_output_tokens=64,
                    validated_utf8_token_bound=True,
                )
            },
        )
    )


def _send(scope_id, content, **changes):
    request = {
        "scope_id": scope_id,
        "phase": "before_send",
        "target_profile": "model",
        "payload": {
            "schema": "powercontext.model-json-payload.v1",
            "headers": {"content-type": "application/json"},
            "body": json.dumps({"model": "test", "max_tokens": 64, "messages": [{"role": "user", "content": content}]}),
        },
    }
    request.update(changes)
    return request


def _release(scope_id, content, **changes):
    request = {
        "scope_id": scope_id,
        "phase": "before_release",
        "target_profile": "model",
        "completion": "complete",
        "payload": {
            "schema": "powercontext.model-json-payload.v1",
            "headers": {"content-type": "application/json"},
            "body": json.dumps({
                "model": "test",
                "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
            }),
        },
    }
    request.update(changes)
    return request


async def _prepare(client, scope_id, *, headers=None, receipt=False, assembled=True):
    return await client.post(
        "/v1/context/prepare",
        headers=headers,
        json={
            "scope_id": scope_id,
            "query": "alpha",
            **({"assembly": {"sections": [{"family": "memory", "limit": 8}]}} if assembled else {}),
            "include_receipt": receipt,
        },
    )


@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory", "enforcing"])
def test_a_malformed_body_is_reported_without_a_server_error(tmp_path, mode):
    async def scenario():
        async with _server(tmp_path, inference=_inference(mode)) as (_, client, _):
            scope_id = await _scope(client)
            request = _send(scope_id, "safe")
            for body in ('{"private-value":', '{"model":"one","model":"two"}', "[]"):
                request["payload"]["body"] = body
                response = await client.post("/v1/context/check", json=request)
                assert response.status_code == 200, response.text
                result = response.json()
                assert "private-value" not in response.text
                if mode == "enforcing":
                    assert result["decision"] == "withhold"
                else:
                    # A non-enforcing mode reports the incomplete scan and never authorizes the phase.
                    assert result["decision"] == "allow"
                assert result["coverage"]["complete"] is False

    asyncio.run(scenario())


def test_public_responses_check_requires_explicit_non_storing_input(tmp_path):
    async def scenario():
        inference = _inference()
        target = inference.protection.targets["model"].model_copy(update={"protocol": "openai-responses"})
        inference = inference.model_copy(
            update={"protection": inference.protection.model_copy(update={"targets": {"model": target}})}
        )
        async with _server(tmp_path, inference=inference) as (_, client, _):
            scope_id = await _scope(client)
            request = _send(scope_id, "safe")
            body = {"model": "test", "max_output_tokens": 64, "input": "safe"}
            for storage in ({}, {"store": True}, {"store": None}, {"store": 0}, {"store": "false"}, {"store": False}):
                request["payload"]["body"] = json.dumps(body | storage)
                response = await client.post("/v1/context/check", json=request)
                assert response.status_code == 200, response.text
                result = response.json()
                if storage.get("store") is False:
                    assert result["decision"] == "allow" and result["coverage"]["complete"]
                else:
                    assert result["decision"] == "withhold" and not result["coverage"]["complete"]
                    assert result["reason_codes"] == ["provider_state_unsupported"]
                assert "binding" not in result

            for discriminator in ({"type": "item_reference"}, {}, {"type": None}):
                request["payload"]["body"] = json.dumps(
                    body | {"store": False, "input": [{"id": "msg_prior_private", **discriminator}]}
                )
                response = await client.post("/v1/context/check", json=request)
                assert response.status_code == 200, response.text
                result = response.json()
                assert result["decision"] == "withhold" and not result["coverage"]["complete"]
                assert result["reason_codes"] == ["content_unsupported"]
                assert "binding" not in result

            for expanded in (
                [{"role": "user", "content": "safe"}],
                [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "safe"}]}],
                [
                    {
                        "type": "message",
                        "id": "msg_expanded",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "safe", "annotations": []}],
                        "status": "completed",
                    },
                    {"type": "function_call", "call_id": "call", "name": "test", "arguments": '{"id":"user-data"}'},
                    {"type": "function_call_output", "call_id": "call", "output": "safe"},
                ],
            ):
                request["payload"]["body"] = json.dumps(body | {"store": False, "input": expanded})
                response = await client.post("/v1/context/check", json=request)
                assert response.status_code == 200, response.text
                result = response.json()
                assert result["decision"] == "allow" and result["coverage"]["complete"]
                assert "binding" not in result

    asyncio.run(scenario())


def test_public_anthropic_check_only_admits_inspectable_document_sources(tmp_path):
    async def scenario():
        inference = _inference()
        target = inference.protection.targets["model"].model_copy(update={"protocol": "anthropic-messages"})
        inference = inference.model_copy(
            update={"protection": inference.protection.model_copy(update={"targets": {"model": target}})}
        )
        sources = [
            ({"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQK"}, "withhold"),
            ({"type": "url", "url": "https://example.invalid/private.pdf"}, "withhold"),
            ({"type": "file", "file_id": "file_private"}, "withhold"),
            ({"type": "future-source"}, "withhold"),
            (None, "withhold"),
            ({"type": "text", "media_type": "text/plain"}, "withhold"),
            (
                {"type": "content", "content": [{"type": "image", "source": {"type": "url", "url": "image"}}]},
                "withhold",
            ),
            ({"type": "text", "media_type": "text/plain", "data": "safe"}, "allow"),
            ({"type": "content", "content": "safe"}, "allow"),
            ({"type": "content", "content": [{"type": "text", "text": "safe"}]}, "allow"),
            ({"type": "text", "media_type": "text/plain", "data": "synthetic-forbidden-value"}, "block"),
            (
                {
                    "type": "content",
                    "content": [{"type": "text", "text": "synthetic-"}, {"type": "text", "text": "forbidden-value"}],
                },
                "block",
            ),
        ]
        async with _server(tmp_path, inference=inference) as (_, client, _):
            scope_id = await _scope(client)
            for source, decision in sources:
                document = {"type": "document", "source": source}
                for content in ([document], [{"type": "tool_result", "tool_use_id": "tool", "content": [document]}]):
                    response = await client.post("/v1/context/check", json=_send(scope_id, content))
                    assert response.status_code == 200, response.text
                    result = response.json()
                    assert result["decision"] == decision
                    assert result["coverage"]["complete"] is (decision != "withhold")
                    assert "binding" not in result
                    if decision != "allow":
                        reason = "content_unsupported" if decision == "withhold" else "forbidden_content"
                        assert result["reason_codes"] == [reason]

    asyncio.run(scenario())


@pytest.mark.parametrize("receipt", [False, True])
@pytest.mark.parametrize("assembled", [False, True], ids=["context", "text"])
@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory", "enforcing"])
def test_public_prepare_and_send_release_stay_stateless_across_a_revision(tmp_path, receipt, assembled, mode):
    async def scenario():
        async with _server(tmp_path, inference=_inference(mode)) as (_, client, _):
            scope_id = await _scope(client)
            record = await _remember(client, scope_id, "Alpha deployment uses port 8123.")
            ordinary = await _prepare(client, scope_id, assembled=assembled)
            assert ordinary.status_code == 200, ordinary.text
            assert set(ordinary.json()) == {"schema", "status", "content", "content_bytes"}
            prepared = await _prepare(client, scope_id, receipt=receipt, assembled=assembled)
            assert prepared.status_code == 200, prepared.text
            envelope = prepared.json()
            assert {key: value for key, value in envelope.items() if key != "receipt"} == ordinary.json()
            if receipt:
                recorded = envelope["receipt"]
                assert recorded["content_digest"] == "sha256:" + sha256(envelope["content"].encode()).hexdigest()
                assert recorded["used_bytes"] == envelope["content_bytes"]
                assert recorded["selected"][0]["artifact_address"]["scope_id"] == scope_id
            else:
                assert "receipt" not in envelope

            request = _send(scope_id, envelope["content"])
            sent = await client.post("/v1/context/check", json=request)
            assert sent.status_code == 200, sent.text
            assert sent.json()["decision"] == "allow"
            assert sent.json()["coverage"]["complete"] is (mode == "enforcing")
            assert "binding" not in sent.json()

            release = _release(scope_id, "Use port 8123.")
            response = await client.post("/v1/context/check", json=release)
            assert response.status_code == 200, response.text
            assert response.json()["decision"] == "allow"
            assert response.json()["coverage"]["complete"] is (mode == "enforcing")
            assert "binding" not in response.json()

            # Revising the stored revision changes nothing: a check never cites stored state.
            await _change(client, scope_id, record, "revise")
            again = await client.post("/v1/context/check", json=request)
            assert again.status_code == 200, again.text
            assert again.json() == sent.json()
            released_again = await client.post("/v1/context/check", json=release)
            assert released_again.status_code == 200, released_again.text
            assert released_again.json() == response.json()

            # A legacy request binding is accepted on the release and ignored.
            legacy = await client.post("/v1/context/check", json=release | {"request_binding": "opaque"})
            assert legacy.status_code == 200, legacy.text
            assert legacy.json() == response.json()

    asyncio.run(scenario())


@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory", "enforcing"])
def test_current_authorization_is_required_for_each_check(tmp_path, mode):
    async def scenario():
        async with _server(tmp_path, inference=_inference(mode)) as (_, client, _):
            scope_id = await _scope(client)
            await _remember(client, scope_id, "Alpha uses isolated deployment.")
            grant = await _grant(client, scope_id, "alice", "scope.viewer")
            await _grant(client, scope_id, "bob", "scope.viewer")
            alice, bob = {"Authorization": "Bearer alice"}, {"Authorization": "Bearer bob"}
            request = _send(scope_id, "safe")
            good = await client.post("/v1/context/check", headers=alice, json=request)
            assert good.status_code == 200 and good.json()["decision"] == "allow", good.text
            # Every authorized principal gets the same stateless answer.
            other = await client.post("/v1/context/check", headers=bob, json=request)
            assert other.status_code == 200, other.text
            assert other.json() == good.json()
            await _revoke(client, grant)
            revoked = await client.post("/v1/context/check", headers=alice, json=request)
            assert revoked.status_code == 403, revoked.text

    asyncio.run(scenario())


def test_public_check_needs_no_binding_and_blocks_without_reflecting_secrets(tmp_path):
    async def scenario():
        async with _server(tmp_path, inference=_inference()) as (_, client, _):
            scope_id = await _scope(client)
            await _remember(client, scope_id, "Alpha deployment.")
            allowed = await client.post("/v1/context/check", json=_send(scope_id, "safe"))
            assert allowed.status_code == 200, allowed.text
            assert allowed.json()["decision"] == "allow"
            assert "binding" not in allowed.json()
            blocked = await client.post("/v1/context/check", json=_send(scope_id, "synthetic-forbidden-value"))
            assert blocked.status_code == 200, blocked.text
            assert blocked.json()["decision"] == "block" and "binding" not in blocked.json()
            assert "synthetic-forbidden-value" not in blocked.text
            invalid = _send(scope_id, "safe")
            invalid["request_binding"] = "wrong-phase"
            rejected = await client.post("/v1/context/check", json=invalid)
            assert rejected.status_code == 422, rejected.text
            for invalid in (
                _send(scope_id, "safe") | {"phase": "synthetic-sensitive-phase"},
                _send(scope_id, "safe") | {"synthetic-sensitive-field-name": "safe"},
            ):
                rejected = await client.post("/v1/context/check", json=invalid)
                assert rejected.status_code == 422
                assert "synthetic-sensitive" not in rejected.text

    asyncio.run(scenario())


@pytest.mark.parametrize("protocol", ["openai-chat", "openai-responses", "anthropic-messages"])
def test_public_check_scans_a_tool_schema_key_that_carries_injected_context(tmp_path, protocol):
    async def scenario():
        inference = _inference()
        target = inference.protection.targets["model"].model_copy(update={"protocol": protocol})
        inference = inference.model_copy(
            update={"protection": inference.protection.model_copy(update={"targets": {"model": target}})}
        )
        async with _server(tmp_path, inference=inference) as (_, client, _):
            scope_id = await _scope(client)
            await _remember(client, scope_id, "Alpha deployment uses port 8123.")
            prepared = await _prepare(client, scope_id, assembled=True)
            assert prepared.status_code == 200, prepared.text
            text = prepared.json()["content"]
            collection = "input" if protocol == "openai-responses" else "messages"
            text_type = "input_text" if protocol == "openai-responses" else "text"

            async def check(property_name):
                schema = {"type": "object", "properties": {property_name: {"type": "string"}}}
                if protocol == "anthropic-messages":
                    tool = {"name": "inspect", "input_schema": schema}
                elif protocol == "openai-responses":
                    tool = {"type": "function", "name": "inspect", "parameters": schema}
                else:
                    tool = {"type": "function", "function": {"name": "inspect", "parameters": schema}}
                body: dict[str, Any] = {
                    "model": "test",
                    collection: [{"role": "user", "content": [{"type": text_type, "text": "Continue the task."}]}],
                    "tools": [tool],
                }
                if protocol == "openai-responses":
                    body.update(max_output_tokens=64, store=False)
                else:
                    body["max_tokens"] = 64
                request = _send(scope_id, "Continue the task.")
                request["payload"]["body"] = json.dumps(body)
                return await client.post("/v1/context/check", json=request)

            allowed = await check("input")
            assert allowed.status_code == 200 and allowed.json()["decision"] == "allow", allowed.text
            # Injected-context text is ordinary content now, and it is scanned as such.
            marked = await check("history~/" + text)
            assert marked.status_code == 200, marked.text
            assert marked.json()["decision"] == "allow"
            blocked = await check("history~/" + "synthetic-forbidden-value")
            assert blocked.status_code == 200, blocked.text
            assert blocked.json()["decision"] == "block"
            assert "synthetic-forbidden-value" not in blocked.text

    asyncio.run(scenario())
