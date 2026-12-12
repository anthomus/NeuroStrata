# Measuring scripts

Read-only scripts that measure how NeuroStrata text reaches an agent. They
read Claude Code transcripts (`~/.claude/projects/<project>/*.jsonl`) and
write nothing. Python 3 standard library only.

## context_repeats.py

How many NeuroStrata tokens reach the agent, and how many of them repeat a
line the session already received.

```
python -I scripts/measure/context_repeats.py <since ISO> <until ISO> <transcript.jsonl>...
```

Prints NeuroStrata tokens per tool call, the repeated share, first-turn and
per-session-hour totals, context growth per API call, a per-surface table
(each hook event and each `mcp__neurostrata__*` tool), and the most repeated
lines. A /clear or compaction resets what counts as already received.

## claim_history_use.py

Whether agents use `claim.history` in `task_get` and `task_claim` replies.

```
python -I scripts/measure/claim_history_use.py <projects-dir> [name-filter]
```

Walks every transcript under project folders whose name contains the filter
(default `neurostrata`). A reply counts as used when a value only its claim
history carries (a session id, agent id, timestamp or note, not shown earlier
in the transcript) later appears in text the agent wrote. Prints each hit, then the use rate. The method sees only
values quoted verbatim, so a zero is a floor, not proof of non-use.

## Tests

```
python -I -m unittest discover -s scripts/measure -p "test_*.py"
```

CI runs them in the `scripts` job.
