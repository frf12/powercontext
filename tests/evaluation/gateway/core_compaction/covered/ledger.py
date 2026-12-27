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
"""Test-only Core ledger. One writer. Turn IDs are fixture markers, never model answers."""

import json
import sqlite3
from contextlib import closing
from pathlib import Path

from core_projection import Projection, canonical, digest, note

TAGS = ("ALPHA-ONE", "ALPHA-TWO", "ALPHA-THREE")


def strings(obj):
    if isinstance(obj, str):
        yield obj
    elif isinstance(obj, list):
        for part in obj:
            yield from strings(part)
    elif isinstance(obj, dict):
        for part in obj.values():
            yield from strings(part)


def normalized(text):
    return " ".join(text.split())


def echoed(summary, items):
    key = normalized(summary)
    return bool(key) and any(key in normalized(text) for text in strings(items))


def positions(items, host, compact):
    """Only user turns in the summarized transcript qualify. Ignore quoted earlier summaries."""
    found = {}
    for i, item in enumerate(items):
        if item.get("role") != "user":
            continue
        for part in strings(item.get("content")):
            if compact and host == "openclaw":
                part = part.split("<conversation>")[-1].split("</conversation>")[0]
            if host == "kimi" and "The conversation so far has been compacted" in part[:250]:
                continue
            for j, marker in enumerate(TAGS, 1):
                if marker in part:
                    found.setdefault(str(j), i)
    return found


def inline(item, blocks):
    """Replay into a serialized transcript without replacing its summary prompt."""
    remaining = dict(blocks)

    def visit(value):
        if isinstance(value, str):
            for turn in list(remaining):
                marker = "Alpha port migration, checkpoint " + TAGS[int(turn) - 1]
                loc = value.find(marker)
                if loc == -1:
                    loc = value.find(TAGS[int(turn) - 1])
                if loc >= 0:
                    value = value[:loc] + "\n" + remaining.pop(turn) + "\n" + value[loc:]
            return value
        if isinstance(value, list):
            return [visit(x) for x in value]
        if isinstance(value, dict):
            return {k: visit(v) for k, v in value.items()}
        return value

    result = visit(item)
    if remaining:
        raise ValueError("unmatched")
    return result


class Book:
    def __init__(self, path, trial):
        self.path = Path(path)
        self.trial = trial
        with closing(sqlite3.connect(self.path)) as db:
            db.execute("CREATE TABLE IF NOT EXISTS book (trial TEXT PRIMARY KEY, state TEXT)")
            row = db.execute("SELECT state FROM book WHERE trial=?", (trial,)).fetchone()
        self.data = json.loads(row[0]) if row else {"notes": {}, "pending": [], "retired": [], "cut": None}

    def save(self):
        with closing(sqlite3.connect(self.path)) as db, db:
            db.execute("INSERT OR REPLACE INTO book VALUES (?,?)", (self.trial, canonical(self.data)))

    def delivered(self, p):
        state = self.data
        if p["native"]:
            if p["answer"]:
                state["pending"].append({"answer": p["answer"], "covered": p["covered"]})
        elif p["stage"]:
            state["notes"].setdefault(str(p["stage"]), p["note"])
        self.save()

    def render(self, p, measure, summarize):  # noqa: C901 - ordered per-request experiment
        state = self.data
        body = p["body"]
        items = body["input"]
        compact = p["native"]
        stage = str(p["stage"])
        pos = positions(items, p["host"], compact)
        adopted = []
        pending = []
        for entry in state["pending"]:
            if echoed(entry["answer"], items):
                adopted.append(entry["covered"])
                state["retired"] = sorted(set(state["retired"] + entry["covered"]))
            else:
                pending.append(entry)
        state["pending"] = pending
        notes = {k: v for k, v in state["notes"].items() if k not in state["retired"]}
        expected = sorted(set(pos) & set(notes))
        if p["stage"]:
            if stage not in pos:
                raise ValueError("no-turn")
            notes.setdefault(stage, p["note"])
        current = pos.get(stage, len(items))
        cut = state["cut"]
        reuse = bool(cut and cut["length"] <= current and digest(items[: cut["length"]]) == cut["prefix"])
        start = cut["length"] if reuse else 0
        fixed = [m for m in items[:current] if m.get("role") in {"system", "developer"}]
        old = [note(cut["answer"])] if reuse else []
        tail = []
        injected = []
        for i, item in enumerate(items):
            if i < start or (i < current and item.get("role") in {"system", "developer"}):
                continue
            dest = old if i < current else tail
            blocks = {k: notes[k] for k in sorted(pos) if k in notes and pos[k] == i}
            if blocks:
                injected.extend(blocks)
                if compact and p["host"] in {"opencode", "openclaw"}:
                    item = inline(item, blocks)
                else:
                    dest.extend(note(text) for text in blocks.values())
            dest.append(item)
        rendered = {**body, "input": fixed + old + tail}
        stats = {"before": measure(rendered), "applied": False, "reused": reuse}
        if p["core"] and p["stage"] and current and (expected or reuse):
            # The fresh user prompt and all trailing host reminders stay together.
            engine = Projection(
                self.path, p["scope"], p["trial"], trigger=p["trigger"], window=p["window"], reserve=1024, count=measure
            )
            parts = (start, cut["answer"] if reuse else None, fixed, old, tail, len(injected), 1)
            # The parent treats anything after the user as an open tool continuation.
            # Kimi adds user-role reminders, which stay in tail and must not suppress a cut.
            fit_body = body
            if p["host"] == "kimi" and all(x.get("role") == "user" for x in items[current + 1 :]):
                fit_body = {**body, "input": items[: current + 1]}
            rendered, stats, replacement = engine._fit(fit_body, current, parts, summarize)
            if replacement:
                state["cut"] = {"answer": replacement, "length": current, "prefix": digest(items[:current])}
        wire = canonical(rendered["input"])
        raw = [k for k in injected if canonical(notes[k])[1:-1] in wire]
        stats.update(
            after=measure(rendered),
            adopted=adopted,
            retired=state["retired"],
            pending=len(pending),
            matched=sorted(pos),
            eligible=expected,
            inserted=injected,
            raw=raw,
        )
        self.save()
        return {"input": rendered["input"], "stats": stats}
