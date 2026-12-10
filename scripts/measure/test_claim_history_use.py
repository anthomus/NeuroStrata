import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import claim_history_use as ch  # noqa: E402

PAST = "session-aaaa-1111"
HOLDER = "session-bbbb-2222"


def reply(history):
    return json.dumps({"claim": {"holder": {"session_id": HOLDER}, "history": history}})


def past(sid):
    return [{"holder": {"session_id": sid}, "claimed_at": "2026-12-01T10:00:00Z",
             "ended": {"reason": "stale", "at": "2026-12-01T12:00:00Z"}}]


def call(i, tool="mcp__neurostrata__neurostrata_task_get"):
    return {"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": i, "name": tool, "input": {}}]}}


def result(i, text):
    return {"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": i, "content": text}]}}


def says(text):
    return {"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}


class ClaimHistoryUse(unittest.TestCase):
    def measure(self, events):
        root = tempfile.mkdtemp()
        proj = Path(root) / "C--dev-NeuroStrata-x"
        proj.mkdir()
        (proj / "s.jsonl").write_text(
            "\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
        return ch.run(root)

    def test_history_only_token_quoted_later_counts_as_used(self):
        s = self.measure([call("1"), result("1", reply(past(PAST))), says("It was held by " + PAST)])
        self.assertEqual((s["with history"], s["used"]), (1, 1))

    def test_unused_history_and_empty_history(self):
        s = self.measure([
            call("1"), result("1", reply(past(PAST))), says("nothing about it"),
            call("2"), result("2", reply([])),
        ])
        self.assertEqual((s["replies"], s["with history"], s["used"]), (2, 1, 0))

    def test_a_token_the_reply_shows_elsewhere_is_not_history_only(self):
        tokens = ch.history_tokens(reply(past(HOLDER)))
        self.assertNotIn(HOLDER, tokens)

    def test_a_later_tool_result_is_not_use(self):
        s = self.measure([call("1"), result("1", reply(past(PAST))),
                          call("2"), result("2", "echo " + PAST)])
        self.assertEqual(s["used"], 0)


if __name__ == "__main__":
    unittest.main()
