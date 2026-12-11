import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import claim_golden_rules as cg  # noqa: E402

RULE_A = "11111111-1111-1111-1111-111111111111"
RULE_B = "22222222-2222-2222-2222-222222222222"


def hook(event, text):
    return {"type": "attachment", "attachment": {
        "type": "hook_additional_context", "hookEvent": event, "content": text}}


def claim(tid, ids):
    reply = {"auto_retrieved_context": {
        "golden_rules": [{"id": i, "content": "rule"} for i in ids]}}
    return [
        {"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": tid,
             "name": "mcp__neurostrata__neurostrata_task_claim"}]}},
        {"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tid,
             "content": [{"type": "text", "text": json.dumps(reply)}]}]}},
    ]


class ClaimGoldenRules(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.TemporaryDirectory()
        self.addCleanup(self.root.cleanup)
        self.proj = os.path.join(self.root.name, "C--src-NeuroStrata")
        os.makedirs(self.proj)

    def write(self, name, events):
        with open(os.path.join(self.proj, name), "w", encoding="utf-8") as fh:
            fh.write("\n".join(json.dumps(e) for e in events) + "\n")

    def test_rules_already_sent_by_a_hook_count_as_received(self):
        self.write("a.jsonl", [hook("SessionStart", f"{RULE_A} {RULE_B}"),
                               *claim("t1", [RULE_A, RULE_B])])
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats["replies"], 1)
        self.assertEqual(stats["all via hook"], 1)

    def test_a_compaction_forgets_what_the_hook_sent(self):
        self.write("a.jsonl", [hook("SessionStart", RULE_A),
                               {"type": "system", "subtype": "compact_boundary"},
                               *claim("t1", [RULE_A])])
        stats, examples = cg.run(self.root.name)
        self.assertEqual(stats["missing: after compact"], 1)
        self.assertEqual(len(examples["after compact"]), 1)

    def test_an_earlier_claim_reply_counts_for_the_next(self):
        self.write("a.jsonl", [hook("SessionStart", "no ids here"),
                               *claim("t1", [RULE_A]), *claim("t2", [RULE_A])])
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats["replies"], 2)
        self.assertEqual(stats["missing: main session with SessionStart"], 1)
        self.assertEqual(stats["all via hook or snapshot"], 1)

    def test_folders_outside_the_filter_are_skipped(self):
        other = os.path.join(self.root.name, "C--src-other")
        os.makedirs(other)
        with open(os.path.join(other, "b.jsonl"), "w", encoding="utf-8") as fh:
            fh.write("\n".join(json.dumps(e) for e in claim("t1", [RULE_A])) + "\n")
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats["replies"], 0)


if __name__ == "__main__":
    unittest.main()
