"""NeuroStrata context use in Claude Code transcripts, per surface.

Usage: python -I scripts/measure/context_repeats.py <since ISO> <until ISO> <transcript.jsonl>...

Main chain only. A line counts as repeated when the same session already
received the identical line (stripped, >= 20 chars) on any NeuroStrata surface
since the last /clear or compaction boundary. Surfaces: hook events whose text
carries a NeuroStrata marker ("[NeuroStrata"; other plugins' hook text is not
counted), and the replies of mcp__neurostrata__* tools by tool name, also a
reply inside the window to a call made just before it. Text is converted to
tokens at the measured ~2.24 chars per token; API usage supplies context growth.

Hook size is the text length of the hook content, not len(json.dumps(...)) as
the older burn.py measured, so hook numbers run slightly lower than old runs.
First turn: NeuroStrata text received before the session's first API call with
usage inside the window (a mid-session window measures its first in-window
turn). Per session hour: total tokens over the first-to-last in-window event
span of each session, idle gaps included.
"""
import collections
import json
import statistics
import sys
from datetime import datetime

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


def _parse(ts):
    try:
        return datetime.fromisoformat(ts.replace("Z", "+00:00"))
    except ValueError:
        return None


def analyze(since, until, paths):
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
                e = json.loads(line)
                ts = e.get("timestamp") or ""
                if e.get("isSidechain"):
                    continue
                if not (since <= ts < until):
                    # A call made just before the window names the reply
                    # that lands inside it.
                    if e.get("type") == "assistant":
                        ns_ids.update(ns_calls(e["message"]))
                    continue
                dt = _parse(ts)
                if dt:
                    first_ts = first_ts or dt
                    last_ts = dt
                if e.get("isCompactSummary") or (
                    e.get("type") == "system" and e.get("subtype") == "compact_boundary"
                ):
                    seen = set()
                t = e.get("type")
                surface = None
                body = ""
                if t == "attachment":
                    a = e.get("attachment", {})
                    if a.get("type") in ("hook_additional_context", "hook_system_message"):
                        text = text_of(a.get("content"))
                        if MARKER in text:
                            surface = "hook " + str(a.get("hookEvent"))
                            body = text
                elif t == "assistant":
                    m = e["message"]
                    for b in m.get("content") or []:
                        if b.get("type") == "tool_use":
                            tool_ids.add(b["id"])
                    ns_ids.update(ns_calls(m))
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
                elif t == "user":
                    c = e["message"].get("content")
                    if isinstance(c, list):
                        for b in c:
                            if (isinstance(b, dict) and b.get("type") == "tool_result"
                                    and b.get("tool_use_id") in ns_ids):
                                surface = ns_ids[b["tool_use_id"]]
                                body = text_of(b.get("content"))
                                _tally(surface, body, seen, total, rep, count, top)
                                if not first_seen:
                                    first_turn += len(body)
                                surface = None
                if surface:
                    _tally(surface, body, seen, total, rep, count, top)
                    if not first_seen:
                        first_turn += len(body)
        sessions += used
        if first_ts and last_ts:
            session_hours += (last_ts - first_ts).total_seconds() / 3600
    return {
        "total": total, "rep": rep, "count": count, "top": top,
        "tools": len(tool_ids), "growth": growth, "first_turn": first_turn,
        "hours": session_hours, "sessions": sessions, "api_calls": api_calls,
    }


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
    out.append(f'{"surface":<26}{"n":>6}{"tokens":>10}{"repeat":>9}{"rep%":>6}{"tok/n":>8}')
    for s, v in sorted(total.items(), key=lambda x: -x[1])[:14]:
        out.append(f'{s:<26}{count[s]:>6}{v/CPT:>10,.0f}{rep[s]/CPT:>9,.0f}'
                   f'{100*rep[s]/max(v,1):>5.0f}%{v/CPT/count[s]:>8,.0f}')
    out.append("top repeated lines (tokens):")
    for (s, k), v in r["top"].most_common(8):
        out.append(f'  {v/CPT:>7,.0f}  {s:<18} {k}')
    return "\n".join(out)


def main(argv):
    if len(argv) < 4:
        print(__doc__)
        return 2
    print(render(run(argv[1], argv[2], argv[3:])))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
