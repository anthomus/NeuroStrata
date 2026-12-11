"""Had the session already received the Golden Rules a claim/create reply sends?

For each task_claim / task_create reply in Claude Code transcripts, check
whether every golden rule id it lists appeared earlier in the same transcript
via a hook (SessionStart / PreToolUse / PostToolUse context) or a
get_snapshot reply, and classify the replies where some did not.

Usage: python -I scripts/measure/claim_golden_rules.py <projects-dir> [name-filter]

Read-only. Walks the *.jsonl transcripts of every project folder whose name
contains name-filter (default "neurostrata"), subagent transcripts included.
A rule counts as already received when its id appeared earlier in the same
transcript in hook text, a get_snapshot reply, an earlier claim/create reply,
or a prompt the agent was given, since the last compaction. Each reply lands
in one row: all ids via hooks, all via hooks or snapshot, or missing, split by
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


def scan(path, stats, examples):
    seen_hook, seen_snap = set(), set()
    names = {}
    had_session_start = False
    compacted = False
    subagent = "subagents" in path.parts
    for line in path.open(encoding="utf-8", errors="replace"):
        try:
            d = json.loads(line)
        except Exception:
            continue
        t = d.get("type")
        if t == "system" and d.get("subtype") == "compact_boundary":
            compacted = True
            seen_hook.clear()
            seen_snap.clear()
        att = d.get("attachment") or {}
        if t == "attachment" and att.get("type") in ("hook_additional_context", "hook_success"):
            if att.get("hookEvent") == "SessionStart":
                had_session_start = True
            seen_hook.update(UUID.findall(json.dumps(att)))
            continue
        msg = d.get("message") or {}
        content = msg.get("content")
        if t == "user" and msg.get("role") == "user":
            # A prompt the agent was given (a pasted subagent_prompt_injection).
            prompt = content if isinstance(content, str) else "".join(
                c.get("text", "") for c in content or [] if isinstance(c, dict) and c.get("type") == "text"
            )
            seen_prompt = UUID.findall(prompt)
            seen_snap.update(seen_prompt)
        if not isinstance(content, list):
            continue
        for c in content:
            if not isinstance(c, dict):
                continue
            if c.get("type") == "tool_use":
                names[c.get("id")] = c.get("name", "")
            elif c.get("type") == "tool_result":
                name = names.get(c.get("tool_use_id"), "")
                body = text_of(c.get("content"))
                if name.endswith("get_snapshot"):
                    seen_snap.update(UUID.findall(body))
                elif name.endswith(("task_claim", "task_create")):
                    ids = golden_ids(body)
                    if not ids:
                        continue
                    stats["replies"] += 1
                    if ids <= seen_hook:
                        stats["all via hook"] += 1
                    elif ids <= seen_hook | seen_snap:
                        stats["all via hook or snapshot"] += 1
                    else:
                        kind = (
                            "subagent" if subagent
                            else "after compact" if compacted
                            else "no SessionStart hook" if not had_session_start
                            else "main session with SessionStart"
                        )
                        stats["missing: " + kind] += 1
                        if len(examples[kind]) < 3:
                            missing = ids - seen_hook - seen_snap
                            examples[kind].append(f"{path.name} {name.split('__')[-1]} missing {len(missing)}/{len(ids)}")
                # rules a claim reply itself delivered count as seen later
                if name.endswith(("task_claim", "task_create")):
                    seen_snap.update(golden_ids(body) or ())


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
            print("  ", e)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
