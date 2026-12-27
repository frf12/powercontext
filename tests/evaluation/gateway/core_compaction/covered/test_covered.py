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
"""Exercise snapshot coverage without a model. Trace checks are independent of live runs."""

import json
from pathlib import Path

import pytest
from ledger import Book, canonical


def turn(text, role="user"):
    return {"role": role, "content": text}


def test_summary_adoption_and_partial_replay(tmp_path):
    path = tmp_path / "book.sqlite"

    def read(items, native=False):
        p = {"body": {"input": items}, "stage": 0, "host": "dsh", "core": False, "native": native}
        return Book(path, "fixture").render(p, lambda x: len(canonical(x)), None)

    def commit(i, value):
        Book(path, "fixture").delivered({"stage": i, "native": False, "note": value})

    commit(1, "original")
    commit(1, "edited later")
    commit(2, "still live")
    first, second = turn("ALPHA-ONE"), turn("ALPHA-TWO")
    staged = read([first, turn("ALPHA-THREE")], True)
    assert staged["stats"]["raw"] == ["1"]
    assert "original" in canonical(staged) and "edited later" not in canonical(staged)
    Book(path, "fixture").delivered({"native": True, "answer": "compact answer", "covered": ["1"]})
    assert read([first, second])["stats"]["raw"] == ["1", "2"]
    replacement = [turn("compact answer"), first, second]
    result = read(replacement)
    assert result["stats"]["retired"] == ["1"]
    assert result["stats"]["raw"] == ["2"]
    assert read(replacement, True)["stats"]["raw"] == ["2"]


@pytest.mark.parametrize("host", ["opencode", "openclaw"])
def test_embedded_transcript(tmp_path, host):
    book = Book(tmp_path / "file", "run")
    book.delivered({"stage": 1, "native": False, "note": "original"})
    p = {
        "body": {"input": [turn("<conversation>\n[User]: ALPHA-ONE\n</conversation>")]},
        "stage": 0,
        "host": host,
        "core": False,
        "native": True,
    }
    wire = book.render(p, lambda x: len(canonical(x)), None)
    assert wire["stats"]["raw"] == ["1"]
    assert "original" in wire["input"][0]["content"]


def test_no_covered_turns(tmp_path):
    book = Book(tmp_path / "file", "run")
    book.delivered({"stage": 1, "native": False, "note": "private note"})
    p = {
        "body": {"input": [turn("<conversation></conversation>")]},
        "stage": 0,
        "host": "openclaw",
        "core": False,
        "native": True,
    }
    assert book.render(p, lambda x: len(canonical(x)), None)["stats"]["raw"] == []


RUNS = Path(__file__).parent / "runs"


def test_pairs():
    specs = [
        (h, profile, rep)
        for h in ("codex", "dsh", "kimi", "opencode", "openclaw")
        for profile in ("short", "near", "hard", "direct")
        for rep in range(1, 4 if profile == "short" else 2)
    ]
    specs.append(("openclaw", "tail", 1))
    assert {p.name for p in RUNS.glob("*.jsonl")} == {
        f"{h}-{profile}-{policy}-{rep}.jsonl" for h, profile, rep in specs for policy in ("client", "core")
    }


@pytest.mark.parametrize("path", sorted(RUNS.glob("*.jsonl")), ids=lambda p: p.stem)
def test_body_free_trace(path):
    rows = list(map(json.loads, path.read_text().splitlines()))
    assert rows[0]["event"] == "start" and rows[-1]["event"] == "end"
    live = set()
    calls = {}
    for r in rows:
        assert r["event"] in {"start", "request", "client", "end", "summary"}
        if r["event"] == "client" and r["input"] is not None:
            primary = calls[r["turn"]]
            assert (primary["input"], primary["cached"]) == (r["input"], r["cached"])
        if r["event"] == "summary":
            assert r["http"] == 200
            assert set(r["raw"]) <= live
            continue
        if r["event"] != "request":
            continue
        assert not set(r["raw"]).intersection(r["retired"])
        for adopted in r["adopted"]:
            live.difference_update(adopted)
        if r["native"]:
            assert set(r["matched"]) & live == set(r["eligible"]) == set(r["raw"])
            if "1" in r["raw"]:
                assert r["ticket_in_render"]
        if r.get("refused"):
            assert r["http"] == 400 and r.get("input") is None
        if r["http"] == 200 and r["stage"]:
            calls[r["stage"]] = r
            live.add(str(r["stage"]))
        check_probe_and_size(r)


def check_probe_and_size(r):
    if r["stage"] == 3 and r["http"] == 200:
        assert r["ticket_in_render"]  # Visibility is independent of answer accuracy.
        if "1" in r["retired"]:
            assert r["ticket_in_client"] and "1" not in r["raw"]
    if r.get("applied"):
        assert r["after"] < r["before"]
