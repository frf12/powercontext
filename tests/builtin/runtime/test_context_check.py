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

"""Each phase is a stateless, point-in-time privacy scan of the bytes it guards."""

import inspect
import json
import time
from typing import Any

import pytest
from pydantic import SecretStr, ValidationError

from powercontext.builtin.inference.carrier_checks import inspect_upstream_response
from powercontext.builtin.inference.privacy import InferenceProtectionConfig, PrivacyPolicy, UpstreamProfile
from powercontext.builtin.runtime.context_check import (
    CHECK_CONTEXT_REQUEST,
    CheckContextBeforeRelease,
    CheckContextBeforeSend,
    ContextCheckResult,
    ContextCheckTooLargeError,
    ModelJsonPayload,
    UpstreamResponsePayload,
    check_context,
)


def _config(**changes):
    value = {
        "mode": "enforcing",
        "forbidden_values": (SecretStr("synthetic-forbidden-value"),),
        "targets": {
            "test": UpstreamProfile(
                endpoint="https://model.example/v1/chat/completions",
                model="test",
                protocol="openai-chat",
                context_window_tokens=65536,
                max_output_tokens=64,
                validated_utf8_token_bound=True,
            )
        },
    }
    value.update(changes)
    return InferenceProtectionConfig.model_validate(value)


def _payload(value):
    return ModelJsonPayload(headers={"content-type": "application/json"}, body=json.dumps(value))


def _send(text="safe", **changes):
    value = {
        "phase": "before_send",
        "target_profile": "test",
        "payload": _payload({"model": "test", "max_tokens": 64, "messages": [{"role": "user", "content": text}]}),
    }
    value.update(changes)
    return CheckContextBeforeSend.model_validate(value)


def _release(text="safe", **changes):
    value = {
        "phase": "before_release",
        "target_profile": "test",
        "completion": "complete",
        "payload": _payload({
            "model": "test",
            "choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        }),
    }
    value.update(changes)
    return CheckContextBeforeRelease.model_validate(value)


def test_check_context_is_synchronous():
    result = check_context(_send(), config=_config())
    assert isinstance(result, ContextCheckResult)
    assert not inspect.isawaitable(result)


@pytest.mark.parametrize("protocol", ["openai-chat", "openai-responses", "anthropic-messages"])
def test_null_error_does_not_authorize_incomplete_output(protocol):
    config = _config()
    config = config.model_copy(
        update={"targets": {"test": config.targets["test"].model_copy(update={"protocol": protocol})}}
    )
    request = _send()
    if protocol == "openai-responses":
        request = request.model_copy(
            update={"payload": _payload({"model": "test", "max_output_tokens": 64, "input": "safe", "store": False})}
        )
    send = check_context(request, config=config)
    assert send.decision == "allow"
    payloads = {
        "openai-chat": {"choices": [{"message": {"content": "partial"}, "finish_reason": "length"}]},
        "openai-responses": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}},
        "anthropic-messages": {"stop_reason": "max_tokens", "content": [{"type": "text", "text": "partial"}]},
    }
    release = _release().model_copy(
        update={"payload": _payload({"model": "test", "error": None, **payloads[protocol]})}
    )
    result = check_context(release, config=config)
    assert result.decision == "withhold"
    assert result.reason_codes == ("response_incomplete",)
    assert not result.coverage.complete


def test_raw_request_and_response_block_without_echoing_content():
    config = _config()
    blocked = check_context(_send("synthetic-forbidden-value"), config=config)
    assert blocked.decision == "block"
    assert "synthetic-forbidden-value" not in blocked.model_dump_json()
    allowed = check_context(_send(), config=config)
    assert allowed.decision == "allow"
    blocked = check_context(_release("synthetic-forbidden-value"), config=config)
    assert blocked.decision == "block"
    assert "synthetic-forbidden-value" not in blocked.model_dump_json()


@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory", "enforcing"])
def test_send_and_release_honor_privacy_mode(mode):
    config = _config(mode=mode)
    send = check_context(_send("synthetic-forbidden-value"), config=config)
    if mode == "enforcing":
        assert send.decision == "block"
        send = check_context(_send(), config=config)
    assert send.decision == "allow"
    assert send.coverage.complete is (mode == "enforcing")
    if mode in ("shadow", "advisory"):
        assert send.reason_codes == ("forbidden_content",)
    release = check_context(_release("synthetic-forbidden-value"), config=config)
    if mode == "enforcing":
        assert release.decision == "block"
    else:
        assert release.decision == "allow" and not release.coverage.complete
    assert "synthetic-forbidden-value" not in send.model_dump_json() + release.model_dump_json()


@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory"])
def test_non_enforcing_modes_allow_uninspected_content(mode):
    config = _config(mode=mode)
    request = _send(
        payload=_payload({
            "model": "test",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "test-image"}}]}],
        })
    )
    send = check_context(request, config=config)
    assert send.decision == "allow" and not send.coverage.complete
    release = _release().model_copy(update={"payload": _payload({"image": "test-image"})})
    result = check_context(release, config=config)
    assert result.decision == "allow" and not result.coverage.complete


@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory", "enforcing"])
def test_unknown_target_is_withheld(mode):
    result = check_context(_send(target_profile="missing"), config=_config(mode=mode))
    assert result.decision == "withhold" and result.reason_codes == ("target_unsupported",)
    assert not result.coverage.complete


def test_total_utf8_budget_is_enforced_before_policy():
    with pytest.raises(ContextCheckTooLargeError):
        check_context(_send("数据" * 90), config=_config(max_payload_bytes=256))


def test_phase_dto_and_headers_do_not_accept_cross_phase_or_authority_override():
    value = _send().model_dump(mode="json")
    value["request_binding"] = "a request permit"
    with pytest.raises(ValidationError):
        CHECK_CONTEXT_REQUEST.validate_python(value)
    with pytest.raises(ValidationError):
        ModelJsonPayload(headers={"content-type": "application/json", "authorization": "arbitrary"}, body="{}")


def test_the_result_carries_no_credential_or_target_field():
    result = check_context(_send(), config=_config())
    assert set(result.model_dump()) == {
        "schema_version",
        "phase",
        "decision",
        "reason_codes",
        "coverage",
        "policy_version",
    }
    with pytest.raises(ValidationError):
        ContextCheckResult.model_validate({**result.model_dump(), "binding": "opaque"})
    with pytest.raises(ValidationError):
        ContextCheckResult.model_validate({**result.model_dump(), "valid_until": "2026-10-26T12:00:00Z"})


@pytest.mark.parametrize("allow_streaming", [False, True])
def test_responses_streaming_send_requires_approval_and_complete_json_release(allow_streaming):
    profile = UpstreamProfile(
        endpoint="https://model.example/v1/responses",
        model="test",
        protocol="openai-responses",
        allow_streaming=allow_streaming,
        context_window_tokens=65536,
        max_output_tokens=64,
        validated_utf8_token_bound=True,
    )
    protection = _config(targets={"test": profile})
    request = _send(
        payload=_payload({
            "model": "test",
            "input": "safe",
            "store": False,
            "stream": True,
            "max_output_tokens": 64,
        })
    )
    admitted = check_context(request, config=protection)
    if not allow_streaming:
        assert admitted.decision == "withhold" and admitted.reason_codes == ("streaming_unsupported",)
        return
    assert admitted.decision == "allow"
    output = {
        "model": "test",
        "status": "completed",
        "output": [
            {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "safe"}],
            }
        ],
    }
    released = check_context(_release().model_copy(update={"payload": _payload(output)}), config=protection)
    assert released.decision == "allow"
    partial = check_context(
        _release().model_copy(
            update={
                "payload": _payload({**output, "status": "incomplete"}),
            }
        ),
        config=protection,
    )
    assert partial.decision == "withhold" and partial.reason_codes == ("response_incomplete",)
    no_limit = check_context(
        _send(
            payload=_payload({
                "model": "test",
                "input": "safe",
                "store": False,
                "stream": True,
            })
        ),
        config=protection,
    )
    assert no_limit.decision == "withhold" and no_limit.reason_codes == ("output_limit_required",)


@pytest.mark.parametrize("protocol", ["google-codeassist", "google-codeassist-chat"])
@pytest.mark.parametrize("candidate_count", [None, 1, 2])
def test_codeassist_checks_final_envelope_and_selected_release_format(protocol, candidate_count):
    profile = UpstreamProfile(
        endpoint="https://cloudcode-pa.googleapis.com/v1internal:generateContent",
        model="test",
        protocol=protocol,
        context_window_tokens=65536,
        max_output_tokens=64,
        validated_utf8_token_bound=True,
    )
    protection = _config(targets={"test": profile})
    envelope = {
        "model": "test",
        "project": "synthetic-project",
        "request": {
            "contents": [{"role": "user", "parts": [{"text": "safe"}]}],
            "generationConfig": {"maxOutputTokens": 64},
        },
    }
    if candidate_count is not None:
        envelope["request"]["generationConfig"]["candidateCount"] = candidate_count
    admitted = check_context(_send(payload=_payload(envelope)), config=protection)
    if candidate_count == 2:
        assert admitted.decision == "withhold" and admitted.reason_codes == ("multiple_choices_unsupported",)
        return
    assert admitted.decision == "allow"
    raw = {
        "response": {
            "candidates": [{"content": {"role": "model", "parts": [{"text": "safe"}]}, "finishReason": "STOP"}]
        }
    }
    output = (
        raw
        if protocol == "google-codeassist"
        else {
            "model": "test",
            "choices": [{"message": {"role": "assistant", "content": "safe"}, "finish_reason": "stop"}],
        }
    )
    released = check_context(_release().model_copy(update={"payload": _payload(output)}), config=protection)
    assert released.decision == "allow"
    # Checking the intermediate carrier cannot authorize a different final release format.
    wrong = output if protocol == "google-codeassist" else raw
    if protocol == "google-codeassist":
        wrong = {"choices": [{"message": {"content": "safe"}, "finish_reason": "stop"}]}
    refused = check_context(_release().model_copy(update={"payload": _payload(wrong)}), config=protection)
    assert refused.decision == "withhold"
    poisoned = {
        **envelope,
        "request": {
            **envelope["request"],
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": "synthetic-forbidden-"},
                        {"text": "value"},
                    ],
                }
            ],
        },
    }
    blocked = check_context(_send(payload=_payload(poisoned)), config=protection)
    assert blocked.decision == "block" and blocked.reason_codes == ("forbidden_content",)
    oversized = {**envelope, "request": {**envelope["request"], "generationConfig": {"maxOutputTokens": 65}}}
    blocked = check_context(_send(payload=_payload(oversized)), config=protection)
    assert blocked.decision == "withhold" and blocked.reason_codes == ("output_limit_required",)


@pytest.mark.parametrize(
    "parts",
    [
        [{"inlineData": {"mimeType": "image/png", "data": "opaque"}}],
        [{"text": "safe", "thoughtSignature": "opaque"}],
        [{"fileData": {"fileUri": "gs://synthetic/private"}}],
    ],
)
def test_codeassist_opaque_content_is_withheld(parts):
    profile = UpstreamProfile(
        endpoint="https://cloudcode-pa.googleapis.com/v1internal:generateContent",
        model="test",
        protocol="google-codeassist",
        context_window_tokens=65536,
        max_output_tokens=64,
        validated_utf8_token_bound=True,
    )
    result = check_context(
        _send(
            payload=_payload({
                "model": "test",
                "project": "synthetic",
                "request": {
                    "contents": [{"role": "user", "parts": parts}],
                    "generationConfig": {"maxOutputTokens": 64},
                },
            })
        ),
        config=_config(targets={"test": profile}),
    )
    assert result.decision == "withhold"
    assert result.reason_codes == ("content_unsupported",)


def test_claude_prompt_approval_does_not_authorize_unobserved_http_when_policy_becomes_enforcing():
    profile = (
        _config()
        .targets["test"]
        .model_copy(update={"protocol": "claude-cli-prompt", "endpoint": "claude-cli://execute"})
    )
    prompt_only = _config(mode="advisory", targets={"test": profile})
    send = check_context(_send(), config=prompt_only)
    assert send.decision == "allow"
    release = check_context(_release(), config=prompt_only)
    assert release.decision == "allow"
    enforcing = prompt_only.model_copy(update={"mode": "enforcing"})
    refused_send = check_context(_send(), config=enforcing)
    assert refused_send.decision == "withhold" and refused_send.reason_codes == ("cli_http_unobservable",)
    refused_release = check_context(_release(), config=enforcing)
    assert refused_release.decision == "withhold" and refused_release.reason_codes == ("cli_http_unobservable",)


@pytest.mark.parametrize(
    "endpoint",
    [
        "claude-cli://other",
        "claude-cli://execute/path",
        "claude-cli://execute?x=1",
        "https://api.anthropic.com/v1/messages",
    ],
)
def test_cli_profile_has_one_exact_destination(endpoint):
    with pytest.raises(ValueError):
        UpstreamProfile(endpoint=endpoint, model="test-model", protocol="claude-cli-prompt")
    profile = UpstreamProfile(endpoint="claude-cli://execute", model="test-model", protocol="claude-cli-prompt")
    assert profile.endpoint == "claude-cli://execute"
    with pytest.raises(ValueError):
        UpstreamProfile(endpoint="claude-cli://execute", model="test-model", protocol="openai-chat")


@pytest.mark.parametrize("protocol", ["google-codeassist", "google-codeassist-chat"])
def test_codeassist_error_release_still_requires_content_inspection(protocol):
    config = _config(
        targets={
            "test": UpstreamProfile(
                endpoint="https://cloudcode-pa.googleapis.com/v1internal:generateContent",
                model="test",
                protocol=protocol,
                context_window_tokens=65536,
                max_output_tokens=64,
                validated_utf8_token_bound=True,
            )
        }
    )
    envelope = {
        "model": "test",
        "project": "project",
        "request": {
            "contents": [{"role": "user", "parts": [{"text": "safe"}]}],
            "generationConfig": {"maxOutputTokens": 64},
        },
    }
    admitted = check_context(_send(payload=_payload(envelope)), config=config)
    assert admitted.decision == "allow"
    for error, expected in [
        ({"code": 429, "message": "Quota exceeded"}, "allow"),
        ({"code": 429, "message": "synthetic-forbidden-value"}, "block"),
        ({}, "withhold"),
    ]:
        result = check_context(_release().model_copy(update={"payload": _payload({"error": error})}), config=config)
        assert result.decision == expected


def test_upstream_and_final_response_bodies_share_the_response_limit():
    config = _config(max_response_bytes=1024)
    release = _release(text="safe" * 130)
    assert len(release.payload.body.encode()) < config.max_response_bytes
    with pytest.raises(ContextCheckTooLargeError):
        check_context(
            release.model_copy(
                update={
                    "upstream_payload": UpstreamResponsePayload(
                        content_type="application/json", body=release.payload.body
                    )
                }
            ),
            config=config,
        )


def test_safe_upstream_evidence_cannot_override_forbidden_final_output():
    config = _config()
    safe = _release().payload
    result = check_context(
        _release(text="synthetic-forbidden-value").model_copy(
            update={"upstream_payload": UpstreamResponsePayload(content_type="application/json", body=safe.body)},
        ),
        config=config,
    )
    assert result.decision == "block" and result.reason_codes == ("forbidden_content",)


@pytest.mark.parametrize(
    "event_type,fragments",
    [
        ("response.output_text.delta", ("synthetic-forbidden-", "value")),
        ("response.function_call_arguments.delta", (r'{"name":"synthetic-forb\u0069', 'dden-value"}')),
    ],
)
def test_upstream_responses_evidence_joins_deltas_by_output_position(event_type, fragments):
    config = _config()
    config = config.model_copy(
        update={"targets": {"test": config.targets["test"].model_copy(update={"protocol": "openai-responses"})}}
    )
    events = [
        {"type": event_type, "output_index": 0, "item_id": "first", "delta": fragments[0]},
        {"type": event_type, "output_index": 0, "item_id": "second", "delta": fragments[1]},
        {"type": "response.completed", "response": {"status": "completed", "output": []}},
    ]
    upstream = UpstreamResponsePayload(
        content_type="text/event-stream",
        body="".join(f"data: {json.dumps(event)}\n\n" for event in events),
    )
    result = check_context(
        _release().model_copy(
            update={"payload": _payload({"status": "completed", "output": []}), "upstream_payload": upstream}
        ),
        config=config,
    )
    assert result.decision == "block" and result.reason_codes == ("forbidden_content",)


@pytest.mark.parametrize(
    "event_type,field,carrier",
    [
        ("response.output_item.done", "item", {"type": "reasoning", "encrypted_content": "opaque"}),
        ("response.content_part.done", "part", {"type": "image_generation_call"}),
    ],
)
def test_upstream_responses_evidence_withholds_opaque_event_carriers(event_type, field, carrier):
    config = _config()
    config = config.model_copy(
        update={"targets": {"test": config.targets["test"].model_copy(update={"protocol": "openai-responses"})}}
    )
    event = {"type": event_type, field: carrier}
    result = inspect_upstream_response(
        PrivacyPolicy(config), f"data: {json.dumps(event)}\n\n".encode(), {"content-type": "text/event-stream"}, "test"
    )
    assert result.decision == "withhold" and result.reason_codes == ("content_unsupported",)


def test_a_legacy_prepared_contexts_value_is_accepted_and_ignored():
    legacy: list[Any] = [
        {"binding": "opaque", "location": {"pointer": "/messages/0/content", "start_byte": 0, "end_byte": 4}},
        "an arbitrary legacy item",
        42,
    ]
    request = _send(prepared_contexts=legacy)
    assert request.prepared_contexts == tuple(legacy)
    result = check_context(request, config=_config())
    assert result.decision == "allow"
    assert "prepared_contexts" not in result.model_dump_json()


def test_a_legacy_request_binding_is_accepted_and_ignored():
    request = _release(request_binding="an-opaque-legacy-binding")
    assert request.request_binding == "an-opaque-legacy-binding"
    result = check_context(request, config=_config())
    assert result.decision == "allow"
    assert "request_binding" not in result.model_dump_json()


def test_an_injected_context_block_is_scanned_under_current_policy_without_provenance():
    config = _config()
    block = "BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1\n历史资料\nEND_POWERCONTEXT_PREPARED_CONTEXT_V1"
    # The payload carries a recalled-context block, and the legacy location claims bytes that do
    # not match it. Nothing verifies that claim, so the block is scanned as ordinary content.
    request = _send(
        block,
        prepared_contexts=[
            {"binding": "stale", "location": {"pointer": "/messages/0/content", "start_byte": 0, "end_byte": 7}}
        ],
    )
    result = check_context(request, config=config)
    assert result.decision == "allow"
    # The very same block is still scanned: current policy decides on the bytes it actually carries.
    poisoned = _send(
        block.replace("历史资料", "synthetic-forbidden-value"),
        prepared_contexts=[
            {"binding": "stale", "location": {"pointer": "/messages/0/content", "start_byte": 0, "end_byte": 7}}
        ],
    )
    blocked = check_context(poisoned, config=config)
    assert blocked.decision == "block" and blocked.reason_codes == ("forbidden_content",)


def test_repeated_checks_have_no_time_to_live(monkeypatch):
    config = _config()
    send = check_context(_send(), config=config)
    assert send.decision == "allow"
    assert "valid_until" not in send.model_dump_json()
    assert "correlate_until" not in send.model_dump_json()

    clock = {"now": 0.0}
    monkeypatch.setattr(time, "time", lambda: clock["now"])
    monkeypatch.setattr(time, "monotonic", lambda: clock["now"])

    # Far beyond the retired five-minute correlation window and the sixty-second send window.
    clock["now"] += 301
    assert check_context(_send(), config=config).decision == "allow"
    clock["now"] += 60
    assert check_context(_release(), config=config).decision == "allow"


def test_the_release_phase_is_decided_without_any_send_phase():
    config = _config()
    release = check_context(_release(), config=config)
    assert release.decision == "allow" and release.coverage.complete
    withheld = check_context(
        _release().model_copy(update={"payload": _payload({"model": "test", "choices": []})}), config=config
    )
    assert withheld.decision == "withhold" and withheld.reason_codes == ("response_incomplete",)


def test_the_two_phase_gate_blocks_a_send_and_withholds_a_release():
    config = _config()
    send = check_context(_send("synthetic-forbidden-value"), config=config)
    assert send.decision == "block" and send.reason_codes == ("forbidden_content",)
    # The scan was complete; a complete scan is what produced the block.
    assert send.coverage.complete
    release = check_context(
        _release().model_copy(update={"payload": _payload({"model": "test", "choices": []})}), config=config
    )
    assert release.decision == "withhold" and release.reason_codes == ("response_incomplete",)
    assert not release.coverage.complete


@pytest.mark.parametrize("mode", ["disabled", "shadow", "advisory", "enforcing"])
def test_coverage_semantics_per_privacy_mode(mode):
    config = _config(mode=mode)
    send = check_context(_send(), config=config)
    assert send.decision == "allow"
    assert send.coverage.complete is (mode == "enforcing")
    release = check_context(_release(), config=config)
    assert release.decision == "allow"
    assert release.coverage.complete is (mode == "enforcing")


def test_context_refresh_required_is_never_produced():
    config = _config()
    scenarios = [
        check_context(_send("synthetic-forbidden-value"), config=config),
        check_context(_send(target_profile="missing"), config=config),
        check_context(_send(prepared_contexts=[{"binding": "stale"}]), config=config),
        check_context(_release(request_binding="opaque"), config=config),
        check_context(
            _release().model_copy(update={"payload": _payload({"model": "test", "choices": []})}), config=config
        ),
        check_context(_send(), config=_config(mode="shadow")),
        check_context(_release(), config=_config(mode="advisory")),
    ]
    reasons = {reason for scenario in scenarios for reason in scenario.reason_codes}
    assert "context-refresh-required" not in reasons
