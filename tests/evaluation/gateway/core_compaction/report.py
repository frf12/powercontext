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
"""Recompute the four cohorts from content-free trial events, without a model."""

import json
from pathlib import Path

from compaction_metrics import require, summarize


def cohort(root, arm):
    paths = sorted(root.glob(f"{arm}-*.jsonl"))
    require(len(paths) == 3, "expected three independent sessions")
    trials = [[json.loads(line) for line in path.read_text().splitlines()] for path in paths]
    result = summarize(trials)
    require(result["arm"] == arm, "wrong arm")
    scores, first, cuts, reused = [], 0, [], 0
    for trial in trials:
        correct = [e["turn"] for e in trial if e["event"] == "turn" and e["correct"]]
        scores.append(len(correct))
        first += sum(i % 6 == 0 for i in correct)
        summaries = [e["turn"] for e in trial if e["event"] == "request" and e["summary"]]
        cuts.append(summaries)
        if arm == "core":
            rows = [e for e in trial if e["event"] == "projection"]
            reused += sum(e["reused"] for e in rows)
            for e in rows:
                if e["applied"]:
                    require(e["fresh"] and e["active_blocks"] == 1, "open turn not preserved")
                    require(e["after"] < e["before"], "no savings")
            require([e["turn"] for e in rows if e["applied"]] == summaries, "summary mismatch")
    return {
        "arm": arm,
        "sessions": scores,
        "first": first,
        "followups": result["correct"] - first,
        "correct": result["correct"],
        "zero_based_summary_turns": cuts,
        "requests_reusing_cut": reused if arm == "core" else None,
        "all": result["all"],
        "summary": result["summary"],
        "task": result["task"],
        "first_two_after_cut": result["recovery"][:2],
        "denied_extra_tools": result["extra"],
    }


if __name__ == "__main__":
    root = Path(__file__).parent / "traces"
    print(json.dumps([cohort(root, arm) for arm in ("current", "native", "managed", "core")], indent=2))
