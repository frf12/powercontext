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
"""Regenerate a compact public comparison without using a provider or a client."""

import argparse
import csv
import json
import sys
from pathlib import Path

HOSTS = ("codex", "dsh", "opencode", "openclaw", "kimi")
MODES = (
    "stock",
    "default",
    "default-core",
    "native",
    "native-core",
    "light",
    "client",
    "core",
    "overflow",
    "rescue",
    "small128",
    "near128",
    "fail128",
    "core128",
)


def summarize(path):
    rows = [json.loads(line) for line in path.read_text().splitlines()]
    header = rows[0]
    if rows[-1]["event"] != "end" or header["event"] != "start":
        msg = f"Unfinished session in {path.name}"
        raise ValueError(msg)
    client = [r for r in rows if r["event"] == "client"]
    sent = [r for r in rows if r["event"] in {"request", "summary"} and r.get("http") == 200]
    aligned = []
    for c in client:
        calls = [r for r in sent if r.get("stage") == c["turn"]]
        if c.get("input") is not None and calls:
            result = calls[-1]
            aligned.append((result["input"] == c["input"], result["cached"] == c["cached"]))
    second = [r for r in sent if r.get("stage") == 2]
    rendered = [r for r in rows if r.get("stage") == 2]
    probe = [r for r in sent if r.get("stage") == 3]
    answer = next((r for r in client if r["turn"] == 3), {})
    return {
        "host": header["host"],
        "mode": header["mode"],
        "client_window_setting": header["window"],
        "input_matches": sum(a for a, _ in aligned),
        "cache_matches": sum(b for _, b in aligned),
        "comparable": len(aligned),
        "gateway_injections": sum(r.get("counters_delta", [0] * 4)[2] for r in sent)
        if header["mode"] == "stock"
        else None,
        "client_B_est": rendered[0]["client_est"] if rendered else None,
        "expanded_B_est": rendered[0].get("before") if rendered else None,
        "provider_B_input": second[-1]["input"] if second else None,
        "client_B_input": client[1].get("input") if len(client) > 1 else None,
        "client_compact_turns": ",".join(str(c["turn"]) for c in client if c["compacted"]),
        "simulated_400": sum(bool(r.get("refused")) for r in rows),
        "server_summaries": sum(r["event"] == "summary" for r in sent),
        "server_reused_C": probe[-1].get("reused") if probe else None,
        "ticket_in_C_render": probe[-1].get("ticket_in_render") if probe else None,
        "ticket_exact": answer.get("exact"),
        "final_turn": client[-1]["turn"],
        "status": client[-1]["status"],
        "provider_calls": len(sent),
        "input_total": sum(r["input"] for r in sent),
        "cached_total": sum(r["cached"] for r in sent),
        "output_total": sum(r["output"] for r in sent),
    }


def collect(folder):
    for mode in MODES:
        for host in HOSTS:
            if mode.startswith("native") and host in {"opencode", "kimi"}:
                continue
            path = folder / f"{host}-{mode}.jsonl"
            yield summarize(path)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", nargs="?", type=Path, default=Path(__file__).parent / "results")
    data = list(collect(parser.parse_args().path))
    writer = csv.DictWriter(sys.stdout, fieldnames=list(data[0]), lineterminator="\n")
    writer.writeheader()
    writer.writerows(data)
