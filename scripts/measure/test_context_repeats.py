import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import context_repeats as cr  # noqa: E402

RULE = "[NeuroStrata Golden Rules] always claim a task before editing any file."


def hook(ts, text):
    return {"type": "attachment", "timestamp": ts,
            "attachment": {"type": "hook_additional_context",
                           "hookEvent": "PostToolUse", "content": text}}


class ContextRepeats(unittest.TestCase):
    def write(self, events):
        fd, path = tempfile.mkstemp(suffix=".jsonl")
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write("\n".join(json.dumps(e) for e in events) + "\n")
        self.addCleanup(os.remove, path)
        return path

    def test_a_repeated_hook_line_counts_as_repeat(self):
        path = self.write([
            hook("2026-12-10T10:00:00Z", RULE),
            hook("2026-12-10T10:01:00Z", RULE + "\n"),
            hook("2026-12-10T10:02:00Z", RULE),
        ])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertEqual(r["count"]["hook PostToolUse"], 3)
        # blocks 2 and 3 repeat the one line; block 1 does not
        self.assertEqual(r["rep"]["hook PostToolUse"], 2 * len(RULE))
        self.assertIn("hook PostToolUse", cr.render(r))
        # no tool calls: the per-call column divides by one, not zero
        self.assertIn("tok/call", cr.render(r))

    def test_mcp_reply_surface_first_turn_compact_and_hours(self):
        line = "Governing memory: use one implementation per rule."
        use = {"type": "assistant", "timestamp": "2026-12-10T10:00:01Z",
               "message": {"id": "m0", "content": [
                   {"type": "tool_use", "id": "t1",
                    "name": "mcp__neurostrata__neurostrata_search_memory"}]}}

        def result(ts, tid):
            return {"type": "user", "timestamp": ts, "message": {"content": [
                {"type": "tool_result", "tool_use_id": tid,
                 "content": [{"type": "text", "text": line}]}]}}

        def call(ts, mid, tid):
            return {"type": "assistant", "timestamp": ts, "message": {
                "id": mid, "usage": {"input_tokens": 100},
                "content": [{"type": "tool_use", "id": tid,
                             "name": "mcp__neurostrata__neurostrata_search_memory"}]}}

        path = self.write([
            hook("2026-12-10T10:00:00Z", RULE),
            use,
            result("2026-12-10T10:00:02Z", "t1"),
            call("2026-12-10T10:30:00Z", "m1", "t2"),
            result("2026-12-10T10:30:01Z", "t2"),
            {"type": "system", "subtype": "compact_boundary",
             "timestamp": "2026-12-10T11:00:00Z"},
            hook("2026-12-10T11:00:01Z", RULE),
            call("2026-12-10T11:00:02Z", "m2", "t3"),
            result("2026-12-10T11:00:03Z", "t3"),
        ])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        s = "mcp search_memory"
        self.assertEqual(r["count"][s], 3)
        # second reply repeats; third follows compaction so it is not a repeat
        self.assertEqual(r["rep"][s], len(line))
        # the post-compact hook repeats nothing either
        self.assertEqual(r["rep"]["hook PostToolUse"], 0)
        # only the hook and first reply arrive before the first API call
        self.assertEqual(r["first_turn"], len(RULE) + len(line))
        self.assertAlmostEqual(r["hours"], 1 + 3 / 3600, places=6)
        self.assertEqual(r["tools"], 3)

    def test_only_neurostrata_hook_text_counts(self):
        other = "Another plugin: remember to run the formatter before committing."
        path = self.write([
            hook("2026-12-10T10:00:00Z", other),
            hook("2026-12-10T10:01:00Z", other),
            hook("2026-12-10T10:02:00Z", RULE),
        ])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertEqual(r["count"]["hook PostToolUse"], 1)
        self.assertEqual(r["total"]["hook PostToolUse"], len(RULE))
        self.assertEqual(r["rep"]["hook PostToolUse"], 0)

    def test_a_reply_to_a_call_made_before_the_window_counts(self):
        text = "Governing memory: use one implementation per rule."
        path = self.write([
            {"type": "assistant", "timestamp": "2026-12-10T09:59:59Z",
             "message": {"id": "m0", "content": [
                 {"type": "tool_use", "id": "t0",
                  "name": "mcp__neurostrata__neurostrata_get_snapshot"}]}},
            {"type": "user", "timestamp": "2026-12-10T10:00:01Z",
             "message": {"content": [
                 {"type": "tool_result", "tool_use_id": "t0",
                  "content": [{"type": "text", "text": text}]}]}},
        ])
        r = cr.run("2026-12-10T10:00:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertEqual(r["count"]["mcp get_snapshot"], 1)
        self.assertEqual(r["total"]["mcp get_snapshot"], len(text))
        # The call itself is outside the window: it is not counted.
        self.assertEqual(r["tools"], 0)

    def test_text_sent_before_the_window_makes_a_repeat_inside_it(self):
        path = self.write([
            hook("2026-12-10T09:00:00Z", RULE),
            hook("2026-12-10T10:00:00Z", RULE),
        ])
        r = cr.run("2026-12-10T09:30:00Z", "2026-12-11T00:00:00Z", [path])
        # Only the in-window block counts, and it repeats the earlier one.
        self.assertEqual(r["count"]["hook PostToolUse"], 1)
        self.assertEqual(r["total"]["hook PostToolUse"], len(RULE))
        self.assertEqual(r["rep"]["hook PostToolUse"], len(RULE))
        self.assertEqual(r["first_turn"], len(RULE))

    def test_a_compaction_before_the_window_forgets_earlier_text(self):
        path = self.write([
            hook("2026-12-10T09:00:00Z", RULE),
            {"type": "system", "subtype": "compact_boundary",
             "timestamp": "2026-12-10T09:10:00Z"},
            hook("2026-12-10T10:00:00Z", RULE),
        ])
        r = cr.run("2026-12-10T09:30:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertEqual(r["rep"]["hook PostToolUse"], 0)

    def test_single_event_session_has_zero_per_hour(self):
        path = self.write([hook("2026-12-10T10:00:00Z", RULE)])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertEqual(r["hours"], 0)
        self.assertIn("per session hour 0 tok", cr.render(r))


class WindowTimes(unittest.TestCase):
    def test_window_compares_times_not_strings(self):
        fd, path = tempfile.mkstemp(suffix=".jsonl")
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps(hook("2026-12-10T10:00:00.500Z", RULE)) + "\n")
            fh.write(json.dumps(hook("2026-12-10T12:30:00+02:00", RULE)) + "\n")
        self.addCleanup(os.remove, path)
        r = cr.run("2026-12-10T10:00:00Z", "2026-12-10T10:31", [path])
        # fractional seconds after the start, and an offset time equal to
        # 10:30Z, both fall inside the window
        self.assertEqual(r["count"]["hook PostToolUse"], 2)


class Findings(unittest.TestCase):
    def write(self, lines):
        fd, path = tempfile.mkstemp(suffix=".jsonl")
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")
        self.addCleanup(os.remove, path)
        return path

    def test_a_partly_written_line_is_skipped(self):
        path = self.write([json.dumps(hook("2026-12-10T10:00:00Z", RULE)), '{"type": "att'])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertEqual(r["count"]["hook PostToolUse"], 1)

    def test_growth_restarts_after_a_compaction(self):
        def api(ts, mid, size):
            return json.dumps({"type": "assistant", "timestamp": ts, "message": {
                "id": mid, "content": [], "usage": {"input_tokens": size}}})
        path = self.write([
            api("2026-12-10T10:00:00Z", "a", 100000),
            json.dumps({"type": "system", "subtype": "compact_boundary",
                        "timestamp": "2026-12-10T10:01:00Z"}),
            api("2026-12-10T10:02:00Z", "b", 70000),
            api("2026-12-10T10:03:00Z", "c", 71000),
        ])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        # without the reset, 70,000 would count as growth of -30,000
        self.assertEqual(r["growth"], [1000])

    def test_render_strips_terminal_control_characters(self):
        path = self.write([json.dumps(hook("2026-12-10T10:00:00Z", RULE + "\x1b[2J")),
                           json.dumps(hook("2026-12-10T10:01:00Z", RULE + "\x1b[2J"))])
        r = cr.run("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", [path])
        self.assertNotIn("\x1b", cr.render(r))


if __name__ == "__main__":
    unittest.main()
