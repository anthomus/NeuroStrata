"""Is `claim.history` in task_get / task_claim replies ever used?

Usage: python -I scripts/measure/claim_history_use.py <projects-dir> [name-filter]

Walks Claude Code transcripts (read-only). For each task_get / task_claim
reply whose `claim.history` is not empty, the history tokens are the session
ids, agent ids, timestamps and notes found there that appear nowhere else in
the same reply. A reply counts as used when one of those tokens shows up
later in the same transcript in text the agent wrote (an assistant text block
or a tool call input), not in a tool result. Subagent transcripts are walked
as their own files. Rate = used replies / replies with a non-empty history.

False positives that are not use: the transcript's own session id (and a
subagent file's parent session id); a token that appears only as a
uuid beside `.jsonl` in a Bash/PowerShell call (printed as EXCLUDED); a token
that appears only inside a `.jsonl` path or file name. Replies whose history
holds no quotable value are not counted. Replies with the same token set count once per
transcript. Every hit is printed so a person can check it. The method sees
only values quoted verbatim, so a zero count is a floor, not proof of non-use.
"""
import json
import re
import sys
from pathlib import Path

REPLY_TOOLS = ("task_get", "task_claim")


CONTROL = dict.fromkeys(i for i in range(32) if i not in (9, 10))
CONTROL[127] = None


def plain(text):
    """Transcript text without terminal control characters."""
    return str(text).translate(CONTROL)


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


UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
JSONL_PATH = re.compile(r"[^\s\"'=]*\.jsonl")
SHELL_TOOLS = ("Bash", "PowerShell")


def _only_beside_jsonl(token, text):
    """Every line of the command that names `token` also names a .jsonl."""
    lines = [ln for ln in re.split(r"\\n|\n", text) if token in ln]
    return bool(lines) and all(".jsonl" in ln for ln in lines)


def uses_of(token, written_blocks, excluded=None):
    """Where an agent used `token`, ignoring transcript paths and file names."""
    found = []
    for kind, text, name in written_blocks:
        if token not in text:
            continue
        if kind == "tool":
            text = text.replace("\\\\", "/")
            # A shell loop names transcripts by bare id and adds .jsonl later.
            # Only shell tools: an MCP call naming a transcript may still use it.
            if (name in SHELL_TOOLS and UUID.fullmatch(token)
                    and _only_beside_jsonl(token, text)):
                if excluded is not None:
                    excluded.append(token)
                continue
        text = JSONL_PATH.sub("", text)
        if token not in text:
            continue
        found.append(kind)
    return found


def scan(path, stats, hits=None, excluded=None):
    names = {}
    pending = []  # [tokens, used] per reply seen so far in this transcript
    own = {path.stem}
    if path.parent.name == "subagents":
        own.add(path.parent.parent.name)
    seen_sets = set()
    for line in path.open(encoding="utf-8", errors="replace"):
        try:
            d = json.loads(line)
        except ValueError:
            continue
        if not isinstance(d, dict):
            continue
        # A parent transcript's sidechain events belong to a subagent.
        if d.get("isSidechain") and path.parent.name != "subagents":
            continue
        content = (d.get("message") or {}).get("content")
        if not isinstance(content, list):
            continue
        if d.get("type") == "assistant":
            blocks = []
            for c in content:
                if not isinstance(c, dict):
                    continue
                if c.get("type") == "text":
                    blocks.append(("text", c.get("text", ""), ""))
                elif c.get("type") == "tool_use":
                    blocks.append(("tool", json.dumps(c.get("input", {})),
                                   c.get("name", "")))
            for c in content:
                if isinstance(c, dict) and c.get("type") == "tool_use":
                    names[c.get("id")] = c.get("name", "")
            for entry in pending:
                if entry[1]:
                    continue
                for t in sorted(entry[0]):
                    skipped = []
                    where = uses_of(t, blocks, skipped)
                    if excluded is not None:
                        excluded.extend(
                            (str(path), entry[2], v) for v in skipped)
                    if where:
                        entry[1] = True
                        if hits is not None:
                            hits.append((str(path), entry[2], t, where[0]))
                        break
        for c in content:
            if isinstance(c, dict) and c.get("type") == "tool_result":
                name = names.get(c.get("tool_use_id"), "")
                if not name.endswith(REPLY_TOOLS):
                    continue
                stats["replies"] += 1
                tokens = history_tokens(text_of(c.get("content")))
                if tokens is not None:
                    tokens = tokens - own
                    if not tokens:
                        continue  # nothing an agent could quote: not a sample
                    key = frozenset(tokens)
                    if key in seen_sets:
                        continue  # same history again: one reply, not many
                    seen_sets.add(key)
                    stats["with history"] += 1
                    pending.append([tokens, False, stats["replies"]])
    stats["used"] += sum(1 for _, used, _n in pending if used)


def run(root, flt="neurostrata", hits=None, excluded=None):
    stats = {"replies": 0, "with history": 0, "used": 0, "files": 0}
    for proj in Path(root).iterdir():
        if proj.is_dir() and flt.lower() in proj.name.lower():
            for f in proj.rglob("*.jsonl"):
                stats["files"] += 1
                scan(f, stats, hits, excluded)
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
    hits, excluded = [], []
    stats = run(argv[1], argv[2] if len(argv) > 2 else "neurostrata", hits,
                excluded)
    for transcript, reply_no, value in excluded:
        print(f"EXCLUDED transcript={plain(transcript)} reply#{reply_no} "
              f"value={plain(value)} (uuid beside .jsonl in a shell call)")
    for transcript, reply_no, value, where in hits:
        print(f"HIT transcript={plain(transcript)} reply#{reply_no} "
              f"value={plain(value)} used_in={where}")
    print(render(stats))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
