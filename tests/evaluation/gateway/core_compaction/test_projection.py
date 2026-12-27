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
"""Behavior of Core-managed history with a deterministic, synthetic character budget."""

import json

import pytest
from core_projection import OverBudget, Projection


def request(*messages):
    return {
        "model": "m",
        "input": [{"role": "user" if i % 2 == 0 else "assistant", "content": text} for i, text in enumerate(messages)],
    }


def serialized(body):
    return json.dumps(body["input"], ensure_ascii=False)


def count(body):
    """Charge one unit per serialized input character. This is not a model tokenizer."""
    return len(serialized(body))


def unexpected_summary(_body):
    pytest.fail("A summary should not be requested for this history")


def test_historical_recall_reaches_the_summarizer_intact(tmp_path):
    projection = Projection(
        tmp_path / "state.db", "scope", "chat", trigger=20000, window=32000, reserve=1024, count=count
    )
    first = "Inspect the environment and perform the requested upgrade."
    original = "Python 3.11\n" + "x" * 6000 + "\nMIGRATION-END-782"
    projection.render(request(first), original, unexpected_summary)
    repeated, _ = projection.render(request(first), "Python 3.14", unexpected_summary)
    assert "Python 3.11" in serialized(repeated)
    assert "Python 3.14" not in serialized(repeated)

    history = (first, "Upgrade complete.", "Check the environment again.")
    updated, _ = projection.render(request(*history), "Python 3.14", unexpected_summary)
    text = serialized(updated)
    assert text.index("Python 3.11") < text.index("Python 3.14")

    def summarize(body):
        evidence = serialized(body)
        assert "Python 3.11" in evidence
        assert "MIGRATION-END-782" in evidence
        assert "LATEST-QUESTION-82" not in evidence
        assert "LATEST-FACT-91" not in evidence
        return "Upgrade recorded in SUMMARY-73."

    current = request(*history, "Confirmed.", "LATEST-QUESTION-82 " + "y" * 16000)
    rendered, _ = projection.render(current, "LATEST-FACT-91", summarize)
    text = serialized(rendered)
    assert text.count("SUMMARY-73") == 1
    assert "MIGRATION-END-782" not in text
    assert text.count("LATEST-FACT-91") == 1


def test_injection_crosses_window_and_reopened_store_reuses_summary(tmp_path):
    path = tmp_path / "state.db"
    window, reserve = 128000, 4096

    def open_projection():
        return Projection(path, "scope", "chat", trigger=126000, window=window, reserve=reserve, count=count)

    projection = open_projection()
    projection.render(request("Read the report."), "OLD-ONLY-482", unexpected_summary)
    history = ("Read the report.", "a" * 99000, "CURRENT-QUESTION-26 " + "b" * 950)
    recall = "CURRENT-FACT-22 " + "c" * 30000
    assert count(request(*history)) + reserve < window
    assert count(request(*history)) + len(recall) > window
    calls = []

    def summarize(body):
        assert count(body) + reserve <= window
        text = serialized(body)
        assert "OLD-ONLY-482" in text
        assert "CURRENT-QUESTION-26" not in text
        assert "CURRENT-FACT-22" not in text
        calls.append(True)
        return "SUMMARY-97"

    result, _ = projection.render(request(*history), recall, summarize)
    assert len(calls) == 1
    reopened = open_projection()
    repeated, _ = reopened.render(request(*history), "CHANGED-998", unexpected_summary)
    continued, _ = reopened.render(request(*history, "Done.", "Next step?"), "NEXT-FACT-99", unexpected_summary)
    for body in (result, repeated, continued):
        assert count(body) + reserve <= window
        text = serialized(body)
        assert text.count("SUMMARY-97") == 1
        assert "OLD-ONLY-482" not in text
        assert text.count("CURRENT-QUESTION-26") == 1
        assert text.count("CURRENT-FACT-22") == 1
        assert "CHANGED-998" not in text
    assert serialized(continued).count("NEXT-FACT-99") == 1


def test_oversized_current_turn_cannot_be_summarized_away(tmp_path):
    projection = Projection(
        tmp_path / "state.db", "scope", "chat", trigger=120000, window=128000, reserve=4096, count=count
    )
    with pytest.raises(OverBudget):
        projection.render(request("Only question"), "x" * 129000, unexpected_summary)


def test_failed_summary_leaves_original_prefix_available(tmp_path):
    path = tmp_path / "state.db"

    def open_projection():
        return Projection(path, "scope", "chat", trigger=24000, window=32000, reserve=1024, count=count)

    projection = open_projection()
    projection.render(request("Read this."), "ORIGINAL-84", unexpected_summary)
    history = ("Read this.", "a" * 20000, "Use the result.")
    recall = "b" * 14000
    attempts = []

    def summarize(body):
        assert "ORIGINAL-84" in serialized(body)
        attempts.append(True)
        if len(attempts) == 1:
            message = "Synthetic summary failure"
            raise RuntimeError(message)
        return "RECOVERED-63"

    with pytest.raises(RuntimeError, match="Synthetic summary failure"):
        projection.render(request(*history), recall, summarize)
    recovered, _ = open_projection().render(request(*history), recall, summarize)
    assert len(attempts) == 2
    assert serialized(recovered).count("RECOVERED-63") == 1
    assert "ORIGINAL-84" not in serialized(recovered)


@pytest.mark.parametrize(("scope", "chat"), [("other-scope", "chat"), ("scope", "other-chat")])
def test_same_input_is_isolated_by_scope_and_conversation(tmp_path, scope, chat):
    path = tmp_path / "state.db"
    first = Projection(path, "scope", "chat", trigger=20000, window=32000, reserve=1024, count=count)
    other = Projection(path, scope, chat, trigger=20000, window=32000, reserve=1024, count=count)
    first.render(request("Inspect."), "FIRST-FACT", unexpected_summary)
    rendered, _ = other.render(request("Inspect."), "OTHER-FACT", unexpected_summary)
    assert "OTHER-FACT" in serialized(rendered)
    assert "FIRST-FACT" not in serialized(rendered)


def test_same_question_on_divergent_branches_has_independent_history(tmp_path):
    projection = Projection(
        tmp_path / "state.db", "scope", "chat", trigger=20000, window=32000, reserve=1024, count=count
    )
    projection.render(request("Start."), "ROOT-FACT", unexpected_summary)
    for branch in ("east", "west"):
        projection.render(request("Start.", branch, "Status?"), f"{branch}-fact", unexpected_summary)
    for branch, sibling in (("east", "west"), ("west", "east")):
        body = request("Start.", branch, "Status?", "OK.", "Now?")
        rendered, _ = projection.render(body, "LATEST", unexpected_summary)
        text = serialized(rendered)
        assert text.count("ROOT-FACT") == 1
        assert text.count(f"{branch}-fact") == 1
        assert f"{sibling}-fact" not in text


def test_summary_request_must_fit_the_window_too(tmp_path):
    projection = Projection(
        tmp_path / "state.db", "scope", "chat", trigger=20000, window=32000, reserve=1024, count=count
    )
    history = request("Read.", "x" * 33000, "What next?")
    with pytest.raises(OverBudget):
        projection.render(history, "Small new fact", unexpected_summary)


def test_soft_limit_defers_during_tool_execution_but_hard_limit_still_applies(tmp_path):
    projection = Projection(tmp_path / "state.db", "scope", "chat", trigger=2000, window=5000, reserve=256, count=count)
    first = request("First")
    projection.render(first, "Old ticket", unexpected_summary)
    body = request("First", "Recorded.", "Next")
    projection.render(body, "New ticket", unexpected_summary)
    body["input"].extend([
        {"type": "function_call", "call_id": "a", "name": "read_trace", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "a", "output": "z" * 2500},
    ])
    rendered, _ = projection.render(body, "", unexpected_summary)
    assert rendered["input"][-2:] == body["input"][-2:]
    assert serialized(rendered).count("New ticket") == 1
    body["input"][-1]["output"] = "z" * 6000
    with pytest.raises(OverBudget):
        projection.render(body, "", unexpected_summary)


def test_empty_summary_does_not_retire_the_original(tmp_path):
    engine = Projection(tmp_path / "state.db", "scope", "chat", trigger=2000, window=5000, reserve=256, count=count)
    engine.render(request("First"), "ORIGINAL-129", unexpected_summary)
    body = request("First", "x" * 2300, "Next")
    with pytest.raises(ValueError, match="no summary"):
        engine.render(body, "New fact", lambda _req: " ")

    def confirm(req):
        assert "ORIGINAL-129" in serialized(req)
        return "Recovered."

    recovered, _ = engine.render(body, "New fact", confirm)
    assert "Recovered." in serialized(recovered)
