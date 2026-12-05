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

"""Read-only admission for final model bytes.

The caller owns rendering, execution, and delivery. Approval never proves that
an external executor used these bytes, and it never authorizes model spending.
Each phase is a stateless, point-in-time privacy scan of the bytes it guards:
the release phase never cites the send phase, and no phase issues, carries, or
revalidates a context credential or a time-to-live.
"""

from __future__ import annotations

from typing import Annotated, Any, Literal, TypeAlias

from pydantic import BaseModel, ConfigDict, Field, TypeAdapter, field_validator

from powercontext.builtin.inference.privacy import (
    InferenceProtectionConfig,
    PrivacyCoverage,
    PrivacyPolicy,
)
from powercontext.builtin.runtime.errors import InvalidRuntimeRequestError
from powercontext.errors import PowerContextError

MAX_CHECK_BODY_BYTES = 1_048_576
_ALLOWED_HEADERS = frozenset({"content-type", "anthropic-version", "anthropic-beta"})


class ContextCheckTooLargeError(PowerContextError):
    """The complete payload cannot be inspected within the declared limit."""

    def __init__(self) -> None:
        super().__init__("context check payload exceeds its byte limit")


class _CheckModel(BaseModel):
    model_config = ConfigDict(extra="forbid", frozen=True, populate_by_name=True, hide_input_in_errors=True)


class ModelJsonPayload(_CheckModel):
    schema_version: Literal["powercontext.model-json-payload.v1"] = Field(
        default="powercontext.model-json-payload.v1", alias="schema"
    )
    headers: dict[str, str] = Field(min_length=1, max_length=16)
    body: str = Field(min_length=2, max_length=MAX_CHECK_BODY_BYTES, strict=True)

    @field_validator("headers")
    @classmethod
    def relevant_headers(cls, headers: dict[str, str]) -> dict[str, str]:
        normalized = {name.lower(): value for name, value in headers.items()}
        if (
            len(normalized) != len(headers)
            or not normalized.keys() <= _ALLOWED_HEADERS
            or "content-type" not in normalized
            or any(len(value) > 1024 or "\r" in value or "\n" in value for value in normalized.values())
        ):
            raise ValueError("only unique content and protocol headers are supported")  # noqa: TRY003
        return normalized


class UpstreamResponsePayload(_CheckModel):
    content_type: str = Field(min_length=1, max_length=1024, pattern=r"^[^\r\n]+$", strict=True)
    body: str = Field(min_length=2, max_length=MAX_CHECK_BODY_BYTES, strict=True)


class CheckContextBeforeSend(_CheckModel):
    phase: Literal["before_send"]
    target_profile: str = Field(min_length=1, max_length=128, strict=True)
    payload: ModelJsonPayload
    # Deprecated: accepted so an older caller keeps working, and never read.
    prepared_contexts: tuple[Any, ...] | None = None


class CheckContextBeforeRelease(_CheckModel):
    phase: Literal["before_release"]
    target_profile: str = Field(min_length=1, max_length=128, strict=True)
    payload: ModelJsonPayload
    # Deprecated: accepted so an older caller keeps working, and never read.
    request_binding: str | None = None
    completion: Literal["complete"]
    upstream_payload: UpstreamResponsePayload | None = None


CheckContextRequest: TypeAlias = Annotated[
    CheckContextBeforeSend | CheckContextBeforeRelease, Field(discriminator="phase")
]
CHECK_CONTEXT_REQUEST = TypeAdapter(CheckContextRequest)


class ContextCheckResult(_CheckModel):
    schema_version: Literal["powercontext.context-check.v1"] = Field(
        default="powercontext.context-check.v1", alias="schema"
    )
    phase: Literal["before_send", "before_release"]
    decision: Literal["allow", "block", "withhold"]
    reason_codes: tuple[str, ...] = ()
    coverage: PrivacyCoverage
    policy_version: str


def _withheld(request: CheckContextRequest, config: InferenceProtectionConfig, reason: str) -> ContextCheckResult:
    return ContextCheckResult(
        phase=request.phase,
        decision="withhold",
        reason_codes=(reason,),
        coverage=PrivacyCoverage(complete=False),
        policy_version=config.policy_version,
    )


def _bounded_payload_bodies(request: CheckContextRequest, config: InferenceProtectionConfig) -> tuple[bytes, bytes]:
    upstream = request.upstream_payload if isinstance(request, CheckContextBeforeRelease) else None
    try:
        body = request.payload.body.encode("utf-8")
        upstream_body = upstream.body.encode("utf-8") if upstream is not None else b""
    except UnicodeEncodeError:
        raise InvalidRuntimeRequestError("context-payload-encoding") from None
    limit = config.max_payload_bytes if request.phase == "before_send" else config.max_response_bytes
    if len(body) + len(upstream_body) > min(limit, MAX_CHECK_BODY_BYTES):
        raise ContextCheckTooLargeError
    return body, upstream_body


def check_context(request: CheckContextRequest, *, config: InferenceProtectionConfig) -> ContextCheckResult:
    """Scan the exact bytes this phase guards under current policy; nothing is retained between phases."""
    body, upstream_body = _bounded_payload_bodies(request, config)
    upstream = request.upstream_payload if isinstance(request, CheckContextBeforeRelease) else None
    if request.target_profile not in config.targets:
        return _withheld(request, config, "target_unsupported")
    policy = PrivacyPolicy(config)
    # Match the existing transport: observation modes do not inspect responses.
    assessed = (
        policy.inspect_json(
            body, phase=request.phase, target_profile=request.target_profile, headers=request.payload.headers
        )
        if policy.enforcing or request.phase == "before_send"
        else policy.decision(request.phase, "allow")
    )
    if policy.enforcing and upstream is not None:
        from powercontext.builtin.inference.carrier_checks import inspect_upstream_response

        original = inspect_upstream_response(
            policy, upstream_body, {"content-type": upstream.content_type}, request.target_profile
        )
        if original.decision != "allow" or not original.coverage.complete:
            assessed = original
    if policy.enforcing and (assessed.decision != "allow" or not assessed.coverage.complete):
        return ContextCheckResult(
            phase=request.phase,
            decision=assessed.decision if assessed.decision != "allow" else "withhold",
            reason_codes=assessed.reason_codes,
            coverage=assessed.coverage,
            policy_version=assessed.policy_version,
        )
    return ContextCheckResult(
        phase=request.phase,
        decision="allow",
        reason_codes=assessed.reason_codes,
        coverage=assessed.coverage if policy.enforcing else PrivacyCoverage(complete=False),
        policy_version=config.policy_version,
    )
