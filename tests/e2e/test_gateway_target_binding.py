# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Gateway content scanning requires Scope access but no model-target approval."""

import pytest

from powercontext.client import PowerContextClient
from powercontext.http import CheckContextRequest
from tests.e2e.test_access_control_regressions import _grant, _scope, _server
from tests.e2e.test_context_check_authorization import _inference, _prepare, _release, _send


@pytest.mark.anyio
async def test_scope_viewer_scans_without_gateway_invoke_or_core_target_configuration(tmp_path):
    async with _server(tmp_path, inference=_inference()) as (_, client, _):
        scope = await _scope(client)
        await _grant(client, scope, "alice", "scope.viewer")
        sdk = PowerContextClient("http://localhost", token="alice", http_client=client)  # noqa: S106 - synthetic identity
        for request in (_send(scope, "safe"), _release(scope, "safe")):
            scanned = await sdk.check_context(CheckContextRequest.model_validate(request))
            assert scanned.decision == "allow" and scanned.coverage.complete
            assert not {"binding", "valid_until", "target_endpoint", "target_protocol"} & set(scanned.model_dump())
            legacy_header = await client.post(
                "/v1/context/check",
                json=request,
                headers={"Authorization": "Bearer alice", "X-PowerContext-Resolve-Target": "true"},
            )
            assert legacy_header.status_code == 200, legacy_header.text
            assert not {"target_endpoint", "target_protocol"} & set(legacy_header.json())


@pytest.mark.anyio
async def test_capabilities_report_trusted_mode_and_scan_resources_without_credentials(tmp_path):
    async with _server(tmp_path, inference=_inference("shadow")) as (_, client, _):
        response = await client.get("/v1/capabilities")
        assert response.status_code == 200, response.text
        protection = response.json()["context_protection"]
        assert protection["check_versions"] == ["powercontext.context-check.v2"]
        assert protection["mode"] == "shadow" and protection["enforcing"] is False
        assert set(protection) == {"check_versions", "payload_versions", "mode", "enforcing", "limits"}
        assert protection["limits"]["payload_bytes"] > 0
        assert set(protection["limits"]) <= {"payload_bytes", "atomic_memory_input_tokens", "capture_batch_sources"}


@pytest.mark.anyio
@pytest.mark.parametrize("backend", ["builtin", "casbin"])
async def test_gateway_epoch_role_is_manageable_without_granting_context_access(tmp_path, backend):
    async with _server(tmp_path, backend=backend, inference=_inference()) as (_, client, _):
        scope = await _scope(client)
        resource = {"type": "scope", "scope_id": scope}
        headers = {"Authorization": "Bearer alice"}
        binding = await _grant(client, scope, "alice", "gateway.user")
        roles = await client.post("/v1/access/roles/list", json={"resource_type": "scope"})
        assert roles.status_code == 200, roles.text
        assert "gateway.user" in {item["role"] for item in roles.json()["items"]}
        listed = await client.post("/v1/access/bindings/list", json={"management_resource": resource})
        assert listed.status_code == 200, listed.text
        assert any(
            item["binding_id"] == binding["binding_id"] and item["role"] == "gateway.user"
            for item in listed.json()["items"]
        )

        async def can_manage_epoch():
            checked = await client.post(
                "/v1/access/check",
                headers=headers,
                json={"match": "all", "requirements": [{"action": "gateway.invoke", "resource": resource}]},
            )
            assert checked.status_code == 200, checked.text
            return checked.json()["allowed"]

        assert await can_manage_epoch()
        prepared = await _prepare(client, scope, headers=headers)
        assert prepared.status_code == 403, prepared.text
        scanned = await client.post("/v1/context/check", json=_send(scope, "safe"), headers=headers)
        assert scanned.status_code == 403, scanned.text
        audited = await client.post("/v1/access/audit/list", json={"resource": resource})
        assert audited.status_code == 200, audited.text
        assert any(event["action"] == "gateway.invoke" for event in audited.json()["items"])
        revoked = await client.post(
            "/v1/access/bindings/revoke",
            json={
                "binding_id": binding["binding_id"],
                "expected_version": binding["version"],
                "idempotency_key": "revoke-epoch-role",
            },
        )
        assert revoked.status_code == 200, revoked.text
        assert revoked.json()["role"] == "gateway.user" and revoked.json()["state"] == "revoked"
        assert not await can_manage_epoch()
