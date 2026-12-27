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
"""Produce a per-session CSV from the checked-in content-free traces."""

import argparse
import csv
import json
import sys
from pathlib import Path


def labels(ids):
    return "".join("ABC"[int(n) - 1] for n in ids) or "-"


def summarize(path):
    events = list(map(json.loads, path.read_text().splitlines()))
    if events[-1]["event"] != "end":
        raise ValueError(path.name)
    host, profile, policy, rep = path.stem.split("-")
    clients = [r for r in events if r["event"] == "client"]
    requests = [r for r in events if r["event"] in {"request", "summary"}]
    answered = [r for r in requests if r.get("http") == 200]
    host_summary = [r for r in answered if r.get("native")]
    server = [r for r in answered if r["event"] == "summary"]
    probes = [r for r in answered if r.get("stage") == 3]
    c = probes[-1] if probes else {}
    b = [r for r in answered if r.get("stage") == 2]
    result = next((r["exact"] for r in clients if r["turn"] == 3), None)
    counters = []
    for obs in clients:
        calls = [r for r in answered if r.get("stage") == obs["turn"]]
        if calls and obs["input"] is not None:
            counters.append(all(calls[-1][k] == obs[k] for k in ("input", "cached")))
    return {
        "client": host,
        "profile": profile,
        "arm": policy,
        "rep": rep,
        "explicit_limit": events[0]["window"],
        "client_summary_calls": len(host_summary),
        "client_summary_raw": "/".join(labels(r["raw"]) for r in host_summary),
        "client_summaries_with_raw_A": sum("1" in r["raw"] for r in host_summary),
        "client_summaries_keeping_raw_A_id": sum("1" in r["raw"] and r["ticket_output"] for r in host_summary),
        "adopted": "/".join(labels(ids) for r in requests for ids in r.get("adopted", [])),
        "client_event_turns": "".join(str(r["turn"]) for r in clients if r["compacted"]),
        "server_summaries": len(server),
        "server_summary_raw": "/".join(labels(r["raw"]) for r in server),
        "server_summaries_with_raw_A": sum("1" in r["raw"] for r in server),
        "server_summaries_keeping_raw_A_id": sum("1" in r["raw"] and r["ticket_output"] for r in server),
        "early_echo": any(r.get("stage") in {1, 2} and r["ticket_output"] for r in answered),
        "B_input": b[-1]["input"] if b else None,
        "C_raw": labels(c["raw"]) if c else None,
        "C_server_reuse": c.get("reused"),
        "C_client_has_id": c.get("ticket_in_client"),
        "C_model_has_id": c.get("ticket_in_render"),
        "C_exact": result,
        "status": clients[-1]["status"],
        "withheld": sum(bool(r.get("refused")) for r in requests),
        "other_errors": sum(r.get("http") != 200 and not r.get("refused") for r in requests),
        "successful_calls": len(answered),
        "input": sum(r["input"] for r in answered),
        "cached": sum(r["cached"] for r in answered),
        "output": sum(r["output"] for r in answered),
        "summary_ms": sum(r["ms"] for r in host_summary + server),
        "usage_compared": len(counters),
        "usage_matches": sum(counters),
    }


def collect(folder):
    return [summarize(p) for p in sorted(folder.glob("*.jsonl"))]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, nargs="?", default=Path(__file__).parent / "runs")
    rows = collect(parser.parse_args().folder)
    writer = csv.DictWriter(sys.stdout, fieldnames=list(rows[0]), lineterminator="\n")
    writer.writeheader()
    writer.writerows(rows)
