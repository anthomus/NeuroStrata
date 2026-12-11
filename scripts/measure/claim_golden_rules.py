"""Had the session already received the Golden Rules a claim/create reply sends?

For each task_claim / task_create reply in Claude Code transcripts, check
whether every golden rule id it lists appeared earlier in the same transcript
via a hook (SessionStart / PreToolUse / PostToolUse context) or a
get_snapshot reply, and classify the replies where some did not.

Usage: python -I scripts/measure/claim_golden_rules.py <projects-dir> [name-filter]

Read-only. Walks the *.jsonl transcripts of every project folder whose name
contains name-filter (default "neurostrata"), subagent transcripts included.
A rule counts as already received when its id appeared earlier in the same
transcript in hook text, a get_snapshot reply (also one in the same message),
an earlier claim/create reply, or a prompt the agent was given, since the last
compaction. Only replies that list Golden Rules are counted. Claude Code
starts a new transcript file on /clear, so a file never spans one. Each reply lands
in one row: all ids via hooks, all via hooks or other earlier text, or missing, split by
where the session stood (subagent, after compact, no SessionStart hook, main
session with SessionStart). Up to three examples per missing kind are printed.
"""
import json
import re
import sys
from collections import Counter, defaultdict
from pathlib import Path

UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def text_of(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(text_of(c.get("text", "") if isinstance(c, dict) else c) for c in content)
    return ""


def golden_ids(reply_text):
    try:
        d = json.loads(reply_text)
    except Exception:
        return None
    if not isinstance(d, dict):
        return None
    ctx = d.get("auto_retrieved_context")
    ctx = ctx if isinstance(ctx, dict) else {}
    rules = ctx.get("golden_rules") or d.get("golden_rules")
    if not isinstance(rules, list):
        return None
    ids = set()
    for r in rules:
        if isinstance(r, dict) and isinstance(r.get("id"), str):
            ids.add(r["id"])
        elif isinstance(r, str):
            ids.update(UUID.findall(r))
    return ids


VIA_HOOK = "all via hook"
VIA_EARLIER = "all via hook, snapshot, prompt or claim"
CONTROL = dict.fromkeys(i for i in range(32) if i not in (9, 10))
CONTROL.update({127: None})


def plain(text):
    """Transcript text without terminal control characters."""
    return str(text).translate(CONTROL)


def is_boundary(d):
    """A compaction: the context the session had is gone."""
    return bool(d.get("isCompactSummary")) or (
        d.get("type") == "system" and d.get("subtype") == "compact_boundary")


def received(rule_id, texts):
    # Substring, not a UUID scan: rule ids need not be UUID-shaped.
    return any(rule_id in t for t in texts)


def scan(path, stats, examples):
    hook_texts, other_texts = [], []
    names = {}
    had_session_start = False
    compacted = False
    subagent = "subagents" in path.parts
    for line in path.open(encoding="utf-8", errors="replace"):
        try:
            d = json.loads(line)
        except ValueError:
            continue
        if not isinstance(d, dict):
            continue
        # A parent transcript's sidechain events belong to a subagent.
        if d.get("isSidechain") and not subagent:
            continue
        if is_boundary(d):
            compacted = True
            hook_texts.clear()
            other_texts.clear()
        t = d.get("type")
        att = d.get("attachment") or {}
        if t == "attachment" and att.get("type") in ("hook_additional_context", "hook_success"):
            if att.get("hookEvent") == "SessionStart":
                had_session_start = True
            hook_texts.append(json.dumps(att))
            continue
        msg = d.get("message") or {}
        content = msg.get("content")
        if t == "user" and msg.get("role") == "user":
            # A prompt the agent was given (a pasted subagent_prompt_injection).
            other_texts.append(content if isinstance(content, str) else "".join(
                c.get("text", "") for c in content or []
                if isinstance(c, dict) and c.get("type") == "text"))
        if not isinstance(content, list):
            continue
        results = []
        for c in content:
            if not isinstance(c, dict):
                continue
            if c.get("type") == "tool_use":
                names[c.get("id")] = c.get("name", "")
            elif c.get("type") == "tool_result":
                results.append((names.get(c.get("tool_use_id"), ""), text_of(c.get("content"))))
        # Results of one message land together: a snapshot beside a claim
        # reply is in the context with it, whatever their order.
        other_texts.extend(body for name, body in results if name.endswith("get_snapshot"))
        for name, body in results:
            if not name.endswith(("task_claim", "task_create")):
                continue
            ids = golden_ids(body)
            if ids:
                stats["replies"] += 1
                if all(received(i, hook_texts) for i in ids):
                    stats[VIA_HOOK] += 1
                elif all(received(i, hook_texts) or received(i, other_texts) for i in ids):
                    stats[VIA_EARLIER] += 1
                else:
                    kind = (
                        "subagent" if subagent
                        else "after compact" if compacted
                        else "no SessionStart hook" if not had_session_start
                        else "main session with SessionStart"
                    )
                    stats["missing: " + kind] += 1
                    if len(examples[kind]) < 3:
                        missing = {i for i in ids
                                   if not received(i, hook_texts) and not received(i, other_texts)}
                        examples[kind].append(
                            f"{path.name} {name.split('__')[-1]} missing {len(missing)}/{len(ids)}")
            # rules a claim reply itself delivered count as received later
            other_texts.append(body)


def run(root, flt="neurostrata"):
    stats, examples = Counter(), defaultdict(list)
    for proj in sorted(Path(root).iterdir()):
        if not proj.is_dir() or flt.lower() not in proj.name.lower():
            continue
        for f in sorted(proj.rglob("*.jsonl")):
            scan(f, stats, examples)
    return stats, examples


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    stats, examples = run(argv[1], argv[2] if len(argv) > 2 else "neurostrata")
    total = stats["replies"] or 1
    for k, v in stats.most_common():
        print(f"{k:40} {v:6} {100 * v / total:5.1f}%")
    for k, ex in examples.items():
        print(f"\n{k}:")
        for e in ex:
            print("  ", plain(e))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
