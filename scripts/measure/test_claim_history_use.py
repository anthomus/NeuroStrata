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
    def tmp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        return d.name

    def measure(self, events):
        root = self.tmp()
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

    def measure_named(self, name, events):
        root = self.tmp()
        proj = Path(root) / "C--dev-NeuroStrata-x"
        proj.mkdir()
        (proj / name).write_text(
            "\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
        return ch.run(root)

    def tool(self, name, inp):
        return {"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "x", "name": name, "input": inp}]}}

    def test_own_session_id_passed_back_as_argument_is_not_use(self):
        own = "ownsess-0000-1111"
        s = self.measure_named(own + ".jsonl", [
            call("1"), result("1", reply(past(own))),
            self.tool("mcp__neurostrata__neurostrata_task_update",
                      {"session_id": own, "note": "done"})])
        self.assertEqual((s["with history"], s["used"]), (1, 0))

    def test_own_session_id_from_a_resumed_transcript_is_not_use(self):
        own = "resumed-0000-2222"
        events = [call("1"), result("1", reply(past(own))),
                  self.tool("mcp__neurostrata__neurostrata_task_claim",
                            {"session_id": own})]
        for e in events:
            e["sessionId"] = own
        s = self.measure_named("other-file-name.jsonl", events)
        self.assertEqual(s["used"], 0)

    def test_an_id_a_hook_showed_before_the_reply_is_not_history_only(self):
        hook = {"type": "attachment", "attachment": {
            "type": "hook_additional_context",
            "content": "[NeuroStrata Handoff] session x replaced by " + PAST}}
        s = self.measure([hook, call("1"), result("1", reply(past(PAST))),
                          self.tool("t", {"session_id": PAST})])
        self.assertEqual(s["used"], 0)

    def test_a_holders_id_passed_as_session_id_argument_is_use(self):
        s = self.measure([call("1"), result("1", reply(past(PAST))),
                          self.tool("t", {"session_id": PAST})])
        self.assertEqual(s["used"], 1)

    def test_reply_with_nothing_quotable_is_not_in_the_denominator(self):
        # Every history value also shows elsewhere in the reply.
        same = json.dumps({"claim": {"holder": {"session_id": PAST},
                                     "history": [{"holder": {"session_id": PAST}}]}})
        s = self.measure([call("1"), result("1", same)])
        self.assertEqual((s["replies"], s["with history"]), (1, 0))

    def test_mcp_call_mentioning_jsonl_is_still_use(self):
        tid = "8cdcc034-f877-4363-9e7f-52ca78a244e3"
        s = self.measure([call("1"), result("1", reply(past(tid))),
                          self.tool("mcp__neurostrata__neurostrata_task_update",
                                    {"note": "held by " + tid + ", see a.jsonl"})])
        self.assertEqual(s["used"], 1)

    def test_shell_skip_is_reported_as_excluded(self):
        tid = "8cdcc034-f877-4363-9e7f-52ca78a244e3"
        ex = []
        root = self.tmp()
        proj = Path(root) / "C--dev-NeuroStrata-x"
        proj.mkdir()
        events = [call("1"), result("1", reply(past(tid))),
                  self.tool("Bash", {"command": "for f in " + tid + "; do cat $f.jsonl; done"})]
        (proj / "s.jsonl").write_text(
            "\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
        ch.run(root, excluded=ex)
        self.assertEqual([v for _, _, v in ex], [tid])

    def test_transcript_file_name_in_a_command_is_not_use(self):
        s = self.measure([call("1"), result("1", reply(past(PAST))),
                          self.tool("Bash", {"command": "python burn.py /x/" + PAST + ".jsonl"})])
        self.assertEqual(s["used"], 0)

    def test_transcript_id_in_a_shell_loop_over_jsonl_files_is_not_use(self):
        tid = "8cdcc034-f877-4363-9e7f-52ca78a244e3"
        s = self.measure([call("1"), result("1", reply(past(tid))),
                          self.tool("Bash", {"command": "for f in " + tid + "; do cat $f.jsonl; done"})])
        self.assertEqual(s["used"], 0)

    def test_repeated_identical_history_counts_once(self):
        s = self.measure([call("1"), result("1", reply(past(PAST))),
                          call("2"), result("2", reply(past(PAST))),
                          says(PAST)])
        self.assertEqual((s["with history"], s["used"]), (1, 1))

    def test_a_later_tool_result_is_not_use(self):
        s = self.measure([call("1"), result("1", reply(past(PAST))),
                          call("2"), result("2", "echo " + PAST)])
        self.assertEqual(s["used"], 0)


if __name__ == "__main__":
    unittest.main()
