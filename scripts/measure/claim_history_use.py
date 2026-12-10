"""Is `claim.history` in task_get / task_claim replies ever used?

Usage: python -I scripts/measure/claim_history_use.py <projects-dir> [name-filter]

Walks Claude Code transcripts (read-only). For each task_get / task_claim
reply whose `claim.history` is not empty, the history tokens are the session
ids, agent ids, timestamps and notes found there that appear nowhere else in
the same reply. A reply counts as used when one of those tokens shows up
later in the same transcript in text the agent wrote (an assistant text block
or a tool call input), not in a tool result. Subagent transcripts are walked
as their own files. Rate = used replies / replies with a non-empty history.
"""
import json
import sys
from pathlib import Path

REPLY_TOOLS = ("task_get", "task_claim")


def text_of(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(
            text_of(c.get("text", "") if isinstance(c, dict) else c) for c in content
        )
    return ""


# Only values an agent could act on; enum words such as "taken_over" also
# occur in ordinary prose and would count as use by accident.
IDENTIFYING = ("session_id", "agent_id", "claimed_at", "at", "note")


def _strings(value, out, key=None, only=None):
    if isinstance(value, str):
        if len(value) >= 8 and (only is None or key in only):
            out.add(value)
    elif isinstance(value, dict):
        for k, v in value.items():
            _strings(v, out, k, only)
    elif isinstance(value, list):
        for v in value:
            _strings(v, out, key, only)


def history_tokens(reply_text):
    """Strings only `claim.history` carries, or None when there is no history."""
    try:
        d = json.loads(reply_text)
    except ValueError:
        return None
    claim = d.get("claim") if isinstance(d, dict) else None
    history = claim.get("history") if isinstance(claim, dict) else None
    if not isinstance(history, list) or not history:
        return None
    tokens, elsewhere = set(), set()
    _strings(history, tokens, only=IDENTIFYING)
    rest = dict(d)
    rest["claim"] = {k: v for k, v in claim.items() if k != "history"}
    _strings(rest, elsewhere)  # every string, any key
    return tokens - elsewhere


def scan(path, stats):
    names = {}
    pending = []  # [tokens, used] per reply seen so far in this transcript
    for line in path.open(encoding="utf-8", errors="replace"):
        try:
            d = json.loads(line)
        except ValueError:
            continue
        content = (d.get("message") or {}).get("content")
        if not isinstance(content, list):
            continue
        if d.get("type") == "assistant":
            written = "\n".join(
                c.get("text", "") if c.get("type") == "text"
                else json.dumps(c.get("input", {}))
                for c in content
                if isinstance(c, dict) and c.get("type") in ("text", "tool_use")
            )
            for c in content:
                if isinstance(c, dict) and c.get("type") == "tool_use":
                    names[c.get("id")] = c.get("name", "")
            for entry in pending:
                if not entry[1] and any(t in written for t in entry[0]):
                    entry[1] = True
        for c in content:
            if isinstance(c, dict) and c.get("type") == "tool_result":
                name = names.get(c.get("tool_use_id"), "")
                if not name.endswith(REPLY_TOOLS):
                    continue
                stats["replies"] += 1
                tokens = history_tokens(text_of(c.get("content")))
                if tokens is not None:
                    stats["with history"] += 1
                    entry = [tokens, False]
                    pending.append(entry)
    stats["used"] += sum(1 for _, used in pending if used)


def run(root, flt="neurostrata"):
    stats = {"replies": 0, "with history": 0, "used": 0, "files": 0}
    for proj in Path(root).iterdir():
        if proj.is_dir() and flt.lower() in proj.name.lower():
            for f in proj.rglob("*.jsonl"):
                stats["files"] += 1
                scan(f, stats)
    return stats


def render(s):
    with_h = s["with history"]
    return (
        f'files {s["files"]}  task_get/claim replies {s["replies"]}  '
        f'with non-empty claim.history {with_h}  used later {s["used"]}\n'
        f'use rate among replies with history: '
        f'{100 * s["used"] / max(with_h, 1):.1f}%   '
        f'among all replies: {100 * s["used"] / max(s["replies"], 1):.1f}%'
    )


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    print(render(run(argv[1], argv[2] if len(argv) > 2 else "neurostrata")))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
