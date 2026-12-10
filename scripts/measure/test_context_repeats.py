import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import context_repeats as cr  # noqa: E402

RULE = "Rule: always claim a task before editing any file."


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


if __name__ == "__main__":
    unittest.main()
