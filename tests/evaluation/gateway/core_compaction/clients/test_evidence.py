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
"""Offline checks on the published, body-free experiment. No model access."""

import json
from pathlib import Path

import pytest
from tabulate_runs import collect, summarize

ROOT = Path(__file__).parent
CASES = sorted((ROOT / "results").glob("*.jsonl")) + sorted((ROOT / "repeat").glob("*.jsonl"))


def test_matrix():
    index = {(r["host"], r["mode"]) for r in collect(ROOT / "results")}
    assert len(index) == 66
    assert len(CASES) == 69


@pytest.mark.parametrize("path", CASES, ids=lambda p: f"{p.parent.name}/{p.stem}")
def test_transcript(path):
    rows = list(map(json.loads, path.read_text().splitlines()))
    assert path.stem == rows[0]["host"] + "-" + rows[0]["mode"]
    assert {r["event"] for r in rows} <= {"start", "request", "summary", "client", "end"}
    clients = [r for r in rows if r["event"] == "client"]
    assert [r["turn"] for r in clients] == list(range(1, rows[-1]["turns"] + 1))
    for r in rows:
        if r.get("refused"):
            assert r["http"] == 400 and "input" not in r
            assert rows[0]["mode"] in {"overflow", "fail128"}
        elif r["event"] in {"request", "summary"}:
            assert r["http"] == 200
            assert 0 <= r["cached"] <= r["input"]
            assert r["output"] >= 0
        if r.get("applied"):
            assert r["after"] < r["before"]
            assert r["active_blocks"] == 1
    # Compare the primary reply for each user prompt with the client's own record.
    # A failed turn with no model response contributes no usage observation.
    for client in clients:
        calls = [r for r in rows if r.get("stage") == client["turn"] and r.get("http") == 200]
        if not calls:
            assert client["input"] is None
            continue
        assert (client["input"], client["cached"]) == (calls[-1]["input"], calls[-1]["cached"])
    summary = summarize(path)
    assert summary["input_matches"] == summary["cache_matches"] == summary["comparable"]
    if rows[0]["mode"] == "stock":
        assert summary["gateway_injections"] > 0
    if rows[0]["mode"] == "core":
        assert summary["server_summaries"] == 1
        assert summary["server_reused_C"] and summary["ticket_in_C_render"]
        assert not any(r.get("ticket_in_client") for r in rows)
