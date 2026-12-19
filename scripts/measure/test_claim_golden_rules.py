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
        self.assertEqual(stats[cg.VIA_HOOK], 1)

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
        self.assertEqual(stats[cg.VIA_EARLIER], 1)

    def test_folders_outside_the_filter_are_skipped(self):
        other = os.path.join(self.root.name, "C--src-other")
        os.makedirs(other)
        with open(os.path.join(other, "b.jsonl"), "w", encoding="utf-8") as fh:
            fh.write("\n".join(json.dumps(e) for e in claim("t1", [RULE_A])) + "\n")
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats["replies"], 0)

    def test_a_compact_summary_also_forgets(self):
        self.write("a.jsonl", [hook("SessionStart", RULE_A),
                               {"type": "user", "isCompactSummary": True,
                                "message": {"role": "user", "content": "summary"}},
                               *claim("t1", [RULE_A])])
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats["missing: after compact"], 1)

    def test_rule_ids_need_not_be_uuids(self):
        rid = "rule-honest-status-lines"
        self.write("a.jsonl", [hook("SessionStart", rid), *claim("t1", [rid])])
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats[cg.VIA_HOOK], 1)

    def test_a_snapshot_in_the_same_message_counts_whatever_its_order(self):
        use, res = claim("t1", [RULE_A])
        use["message"]["content"].append(
            {"type": "tool_use", "id": "s1", "name": "mcp__neurostrata__neurostrata_get_snapshot"})
        res["message"]["content"].append(
            {"type": "tool_result", "tool_use_id": "s1", "content": RULE_A})
        self.write("a.jsonl", [hook("SessionStart", "none"), use, res])
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats[cg.VIA_EARLIER], 1)

    def test_parent_sidechain_events_are_skipped(self):
        side = hook("SessionStart", RULE_A)
        side["isSidechain"] = True
        self.write("a.jsonl", [side, *claim("t1", [RULE_A])])
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats["missing: no SessionStart hook"], 1)

    def test_malformed_lines_are_skipped(self):
        path = os.path.join(self.proj, "a.jsonl")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(json.dumps(hook("SessionStart", RULE_A)) + "\n{\"type\": \"us\n")
            fh.write("\n".join(json.dumps(e) for e in claim("t1", [RULE_A])) + "\n")
        stats, _ = cg.run(self.root.name)
        self.assertEqual(stats[cg.VIA_HOOK], 1)


if __name__ == "__main__":
    unittest.main()
