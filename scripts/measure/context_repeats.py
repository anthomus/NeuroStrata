"""NeuroStrata context use in Claude Code transcripts, per surface.

Usage: python -I scripts/measure/context_repeats.py <since ISO> <until ISO> <transcript.jsonl>...

Main chain only. A line counts as repeated when the same session already
received the identical line (stripped, >= 20 chars) on any NeuroStrata surface
since the last /clear or compaction boundary, also when it received it before
the window starts (that earlier text is not counted itself). Surfaces: hook events whose text
carries a NeuroStrata marker ("[NeuroStrata"; other plugins' hook text is not
counted), and the replies of mcp__neurostrata__* tools by tool name, also a
reply inside the window to a call made just before it. Text is converted to
tokens at the measured ~2.24 chars per token; API usage supplies context growth.

Hook size is the text length of the hook content, not len(json.dumps(...)) as
the older burn.py measured, so hook numbers run slightly lower than old runs.
The tok/call column is each surface's tokens over all tool calls in the window.
First turn: NeuroStrata text received before the session's first API call with
usage inside the window (a mid-session window measures its first in-window
turn). Per session hour: total tokens over the first-to-last in-window event
span of each session, idle gaps included.
"""
import collections
import json
import statistics
import sys
from datetime import datetime, timezone

CPT = 2.24
MIN_LINE = 20
# Every NeuroStrata hook block starts with one ("[NeuroStrata Active Context]",
# "[NeuroStrata Golden Rules ...]", "[NeuroStrata Governing Memories ...]").
MARKER = "[NeuroStrata"
NS_TOOL = "mcp__neurostrata__"


def ns_calls(message):
    """(id, surface) of the NeuroStrata tool calls in an assistant message."""
    for b in message.get("content") or []:
        if b.get("type") == "tool_use" and b["name"].startswith(NS_TOOL):
            yield b["id"], b["name"].replace("mcp__neurostrata__neurostrata_", "mcp ")


def text_of(c):
    if isinstance(c, str):
        return c
    if isinstance(c, list):
        return "\n".join(text_of(x.get("text", "") if isinstance(x, dict) else x) for x in c)
    return json.dumps(c) if c is not None else ""


def _is_boundary(e):
    """A compaction: the context the session had is gone."""
    return bool(e.get("isCompactSummary")) or (
        e.get("type") == "system" and e.get("subtype") == "compact_boundary")


def _ns_texts(e, ns_ids):
    """(surface, text) of the NeuroStrata text a main-chain event delivers:
    a hook block carrying the marker, or replies to NeuroStrata tool calls
    (named in `ns_ids`). An assistant event adds its NeuroStrata calls to
    `ns_ids`."""
    t = e.get("type")
    if t == "attachment":
        a = e.get("attachment", {})
        if a.get("type") in ("hook_additional_context", "hook_system_message"):
            text = text_of(a.get("content"))
            if MARKER in text:
                yield "hook " + str(a.get("hookEvent")), text
    elif t == "assistant":
        ns_ids.update(ns_calls(e["message"]))
    elif t == "user":
        c = e["message"].get("content")
        if isinstance(c, list):
            for b in c:
                if (isinstance(b, dict) and b.get("type") == "tool_result"
                        and b.get("tool_use_id") in ns_ids):
                    yield ns_ids[b["tool_use_id"]], text_of(b.get("content"))


def _parse(ts):
    """An aware datetime (a time without an offset is UTC), or None."""
    try:
        dt = datetime.fromisoformat(ts.replace("Z", "+00:00"))
    except (TypeError, ValueError):
        return None
    return dt if dt.tzinfo else dt.replace(tzinfo=timezone.utc)


def analyze(since, until, paths):
    # Compare times, not strings: "10:00:00.500Z" sorts before "10:00:00Z".
    since, until = _parse(since), _parse(until)
    if since is None or until is None:
        raise ValueError("since and until must be ISO timestamps")
    total, rep, count, top = (collections.Counter() for _ in range(4))
    tool_ids = set()
    growth = []
    first_turn = 0
    session_hours = 0.0
    api_calls = sessions = 0
    seen_api = set()

    for p in paths:
        seen = set()
        ns_ids = {}
        prev = None
        used = False
        first_ts = last_ts = None
        first_seen = False
        with open(p, encoding="utf-8") as fh:
            for line in fh:
                if not line.strip():
                    continue
                try:
                    e = json.loads(line)
                except ValueError:
                    continue  # a partly written last line of a live session
                if not isinstance(e, dict):
                    continue
                dt = _parse(e.get("timestamp") or "")
                if e.get("isSidechain"):
                    continue
                if dt is not None and dt >= until:
                    continue
                if _is_boundary(e):
                    seen = set()
                    prev = None  # growth restarts from the compacted size
                if dt is None or dt < since:
                    # Text the session already holds when the window starts:
                    # a repeat of it inside the window is a repeat, but it is
                    # not counted itself. A call made just before the window
                    # names the reply that lands inside it.
                    for _, body in _ns_texts(e, ns_ids):
                        _remember(body, seen)
                    continue
                if dt:
                    first_ts = first_ts or dt
                    last_ts = dt
                for surface, body in _ns_texts(e, ns_ids):
                    _tally(surface, body, seen, total, rep, count, top)
                    if not first_seen:
                        first_turn += len(body)
                if e.get("type") == "assistant":
                    m = e["message"]
                    for b in m.get("content") or []:
                        if b.get("type") == "tool_use":
                            tool_ids.add(b["id"])
                    u = m.get("usage") or {}
                    c = (u.get("input_tokens", 0) + u.get("cache_read_input_tokens", 0)
                         + u.get("cache_creation_input_tokens", 0))
                    if c and m.get("id") not in seen_api:
                        seen_api.add(m.get("id"))
                        api_calls += 1
                        used = True
                        first_seen = True
                        if prev and c > prev * 0.6:
                            growth.append(c - prev)
                        prev = c
        sessions += used
        if first_ts and last_ts:
            session_hours += (last_ts - first_ts).total_seconds() / 3600
    return {
        "total": total, "rep": rep, "count": count, "top": top,
        "tools": len(tool_ids), "growth": growth, "first_turn": first_turn,
        "hours": session_hours, "sessions": sessions, "api_calls": api_calls,
    }


def _remember(body, seen):
    for ln in body.splitlines():
        k = ln.strip()
        if len(k) >= MIN_LINE:
            seen.add(k)


def _tally(surface, body, seen, total, rep, count, top):
    count[surface] += 1
    total[surface] += len(body)
    for ln in body.splitlines():
        k = ln.strip()
        if len(k) >= MIN_LINE:
            if k in seen:
                rep[surface] += len(ln)
                top[(surface, k[:90])] += len(ln)
            seen.add(k)


def run(since, until, paths):
    return analyze(since, until, paths)


CONTROL = dict.fromkeys(i for i in range(32) if i not in (9, 10))
CONTROL[127] = None


def plain(text):
    """Transcript text without terminal control characters."""
    return str(text).translate(CONTROL)


def render(r):
    total, rep, count = r["total"], r["rep"], r["count"]
    T = sum(total.values())
    R = sum(rep.values())
    tools = r["tools"]
    # a zero-length span (one event) has no meaningful rate
    per_hour = T / CPT / r["hours"] if r["hours"] else 0
    out = [
        f'tool calls {tools}   NeuroStrata text {T/CPT:,.0f} tok   repeated {R/CPT:,.0f} tok '
        f'({100*R/max(T,1):.0f}%)   per tool call {T/CPT/max(tools,1):.0f} tok',
        f'first turn {r["first_turn"]/CPT:,.0f} tok   per session hour '
        f'{per_hour:,.0f} tok   '
        f'sessions {r["sessions"]}   api calls {r["api_calls"]}',
    ]
    if r["growth"]:
        out.append(f'context growth per call: median {statistics.median(r["growth"]):.0f}'
                   f'  mean {sum(r["growth"])/len(r["growth"]):.0f} tokens')
    out.append(f'{"surface":<26}{"n":>6}{"tokens":>10}{"repeat":>9}{"rep%":>6}'
               f'{"tok/n":>8}{"tok/call":>10}')
    for s, v in sorted(total.items(), key=lambda x: -x[1])[:14]:
        out.append(f'{plain(s):<26}{count[s]:>6}{v/CPT:>10,.0f}{rep[s]/CPT:>9,.0f}'
                   f'{100*rep[s]/max(v,1):>5.0f}%{v/CPT/count[s]:>8,.0f}'
                   f'{v/CPT/max(tools,1):>10.1f}')
    out.append("top repeated lines (tokens):")
    for (s, k), v in r["top"].most_common(8):
        out.append(f'  {v/CPT:>7,.0f}  {plain(s):<18} {plain(k)}')
    return "\n".join(out)


def main(argv):
    if len(argv) < 4:
        print(__doc__)
        return 2
    print(render(run(argv[1], argv[2], argv[3:])))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
