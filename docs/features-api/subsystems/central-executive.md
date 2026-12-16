# Central Executive — Goal Lifecycle, State Machine & The 3 Soft Locks

> **Why you care:** Work is not closed until the agent learns from it — experience is forced into long-term memory before a goal can transition to `done`. The Central Executive enforces that single non-negotiable rule through a four-state machine guarded by three soft locks, plus an auto-retrieved context block injected into every spawned subagent.

## 4-State Task Machine

Every Goal in NeuroStrata moves through a strict sequential lifecycle in `src/task/machine.rs`:

| State         | Trigger                                                         | Prohibition                                                                                                                                                                                                              |
| :------------ | :-------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `open`        | `neurostrata_task_create`                                       | Edits are blocked until a task exists; no bench-mark mutations succeed.                                                                                                                                                  |
| `in_progress` | `neurostrata_task_update` (status set to `in_progress`)         | The task is active but not yet committed.                                                                                                                                                                                |
| `blocked`     | External event / declared dependency                            | The claim is released. Leaves only to `open`, with a note on what resolved it; `neurostrata_task_update` with the caller's `session_id` and a note can also resume it straight to `in_progress` (`src/task/machine.rs`). |
| `done`        | `neurostrata_task_complete` **only after** knowledge extraction | Refused while a subtask is unfinished, and unless at least one architectural rule, fix, or fact was extracted or linked to the goal (`EXTRACTED_FROM`).                                                                  |

This ordering prevents phantom completions: a subagent cannot self-close a task mid-edit by claiming it finished, because the funnel still requires actual extracted memory.

## Zero-Action Start & Exclusive Claim Leases

Before an agent touches any file or runs any mutating command, it must first claim an active goal:

1. **Snapshot gate:** Call `neurostrata_get_snapshot` — returns top-5 high-salience cognitive nodes for the project. This grounds the session in the codebase's governing rules immediately.
2. **Claim lease:** `neurostrata_task_claim` (`src/task/mod.rs`) takes an exclusive, time-bounded claim. A stale 60-minute lease is automatically taken over by a fresh claiming session; concurrent sessions targeting the same task yield and retry rather than clobber each other.
3. **Edit lock:** Once claimed, edits and shell commands proceed; unclaimed attempts are rejected at the tool boundary so the file system is never mutated without an asserted goal.

## One Task Tree per Session

A session works on one task at a time: the one it claims first, its subtasks, and tasks that block them. Other claims are refused. When new work comes up, ask: can the current task be finished without it? If not, add it as a subtask, or list an existing task in `blocked_by`, and give it to a subagent where you can. If it can, file it with `neurostrata_task_create`, tell the user in one line ("Filed as TITLE. Say 'switch' to do it now.") and carry on. If you are not sure, ask the user. When you split a task, set `blocked_by` on each subtask that must wait for another; the rest can run side by side. If a claim's reply has `waits_for`, do those tasks first. To change tasks, release the current one with a note that says why; its subtasks are released with it. A task completes after its subtasks.

The tree is worked out from the tasks' parents and `blocked_by`, at any depth, and nothing extra is stored. The rule applies within one namespace and covers the session's subagents. A call without a session id has no such limit.

**Claims.** A session that holds nothing can claim any free task. After that it can claim only within the tree of what it holds. The refusal names the task it is working on and says what to do. A session that already holds several separate tasks keeps them and can work in each, but cannot start another.

**Blockers.** Claiming a task that waits for others is allowed, since a session holds its task while it clears what blocks it. `waits_for` in the reply lists the unfinished blockers with id, title and status.

**Parents.** `parent_id` on `neurostrata_task_update` makes a task a subtask of another, and an empty string removes the parent. A missing parent, a row that is not a task, and a loop are refused. So is pulling an existing task from outside into the tree the session works on: list it in `blocked_by` instead. A change of `parent_id` or `blocked_by` that would leave the session holding a second, separate task is refused too.

**Releasing.** Moving a task to `open` or `blocked` also releases what its holder has claimed in its tree, except what that session's other work still needs. `released_with` in the reply names those tasks. `still_held` names the ones that could not be released; release each of them yourself.

**Completing.** A task with an unfinished subtask at any depth cannot be completed, neither as `done` nor as `wont_do`, with or without a session id. The refusal names the subtasks and their status. An unfinished blocker does not stop completion.

**Ending and resuming.** When a session ends or compacts, the automatic handoff goes on the task at the top of the tree it was working in. `/clear` moves the whole tree to the new session, unless that session already works on something else. When a session resumes within one hour of its end, a lookup or a guarded edit for one of its tasks brings back its claims in that tree. Claiming one of the tasks brings them back at any age. Tasks another session has claimed since stay with that session. Work on a subtask also renews the session's claims above it, so no other session can take the parent as stale. That covers lookups, snapshots, guarded edits, claims, completion, and the session's own notes and updates. A note by another session renews nothing.

**Switch.** `coordination.one_task_tree: false` in the daemon's config file turns off only the limit to one tree: when a session claims a task, when it changes a task's `parent_id` or `blocked_by`, when `/clear` hands claims to a session that has other work, and when ended claims come back beside other work. An action that gives a session a claim beside its other work then leaves that claim in place; with the limit on, it ends the claim. Releasing, completing and the push check follow the tree either way. See [Task claim limit](../ops/building.md#task-claim-limit).

## Task Board

The task board is a local read-only page that shows the user a project's tasks. The [UI guide](../ui-guide.md#2-task-board) describes what is on it. The store stays the only record: the page is computed from the task rows, and no agent has to keep it current.

When only the user can decide something, an agent puts the question on the task with `needs_user` on `neurostrata_task_update`, and the board shows it first. The task board is for the user: an agent calls `neurostrata_task_board` only when the user asks to see it, and uses `neurostrata_task_list` for its own work.

**Tool.** `neurostrata_task_board` brings the project's page up to date and returns its path, and the board as text when asked. It needs no session and changes no task. `neurostrata-mcp task board` calls it. There is no HTTP route for it.

**How it stays current.** The board follows the store's writes, because no event covers every task change: a claim, a release or a status change sends none. A write to a task only adds its project to a set in memory (`src/store/task_changes.rs`), so a task call never waits for the page. A loop in the daemon (`src/task/board_file.rs`) waits 2 seconds for more changes, reads the tasks of each changed project, and replaces the file if the board is different. Then it pauses for 10 seconds. A failure is logged and tried again. At its start the daemon goes through every project, since tasks may have changed without it.

**One set of rules.** What counts as ready, stale or part of a tree comes from the same code that the task tools use (`src/task/board.rs`).

**Switch.** `coordination.task_board: false` in the daemon's config file turns the pages off and removes them. The tool then leaves the tool list, as a client sees the next time it lists the tools, and a call is refused with an error whose message says the board is off and in which file. See [Task board](../ops/building.md#task-board).

## The Three Soft Locks

### Lock 1 — Pre-Push Git Gate

`git push` runs `neurostrata-mcp task gate <namespace> --strict` once for each namespace the push touches. The hook reads the refs git hands it on stdin and passes them to one call, `neurostrata-mcp namespace resolve --pushed`, which prints each namespace once:

1. The checkout's folder name, always, so a push is never gated on fewer namespaces than before.
2. The namespace configured for the project (`neurostrata-mcp namespace resolve`).
3. The namespace of every path the pushed commits change. The changed paths are `git diff <remote sha> <local sha>` when the remote tip is known locally. For a new branch or a remote tip never fetched, they are the paths touched by the commits on no remote-tracking ref (`git rev-list <local sha> --not --remotes`); when that lists nothing, the tip commit's own paths. A deleted path counts and resolves from its parent folder. Each path's project marker (`.NeuroStrata/config.json`) is read from the pushed commit (`git show <sha>:<folder>/.NeuroStrata/config.json`, walking up to the checkout top), then from untracked markers in the working tree and the main checkout. A working-tree marker the checkout's `HEAD` tracks is skipped (valid or not), since it is the checked-out branch's copy; the search goes on to the main checkout's marker in the same folder and then up. The working-tree search does not enter a nested checkout (a folder with its own `.git`). The deeper marker wins. A path with no marker maps to the folder name. When the remote tip is known, a marker the push deletes or changes is also read at the remote tip, and the namespace it named there is gated too.

The hook blocks the push (exit 1) when `neurostrata-mcp` is missing, when `--pushed` fails (an invalid marker on a pushed path, a stdin line it cannot read, or a committed and an untracked marker in the same folder naming different namespaces), when `neurostrata-mcp` is too old to know `--pushed` (it says to upgrade), or when a gate exits with anything but 0. `NEUROSTRATA_SKIP_GATE=1` is the only way past it. Nothing is stored, so a split committed on another branch or in another clone, a nested split, and a marker added by hand are all gated.

The gate refuses to ship when any of the following exist:

**Task conditions** (`src/task/gate.rs`):

- A task `in_progress` that was claimed on the branch or in the worktree being pushed, or that records neither. A task with unfinished subtasks does not block, so a finished subtask can be pushed while its parent is held. A subtask in progress there does, and the parent blocks again once all its subtasks are done.
- Any task marked `done` that lacks an extracted memory (the Done-Funnel guard).
- Any P0 task open for more than 24 hours.

**Rule-honesty conditions** (`src/task/gate.rs:399-530`) — a `rule` row is a load-bearing claim, and the gate refuses to ship one that overclaims:

- A live rule with no `metadata.source`.
- A rule whose `metadata.enforcement` is not `ENFORCED`, `PARTIAL` or `NOT_ENFORCED`.
- A rule claiming `ENFORCED` whose `metadata.guard` names no known wire, or names an advisory/reminder wire that never blocks.
- A rule claiming `PARTIAL` whose `metadata.guard` names no known wire.
- A rule claiming `NOT_ENFORCED` that still names a guard.
- A rule that names a guard but declares no enforcement value.

The pre-push hook (`pre-push` binary hook, installed via `neurostrata-mcp hooks install`) enforces this — including on merged branches and pushed tags. A hard failure exits the hook non-zero so git refuses the push automatically.

### Lock 2 — Done-Funnel Mandatory Extraction

`neurostrata_task_complete` fails unless the task has produced at least one architectural rule, fix, or lesson captured permanently. `neurostrata_add_memory` is the extraction surface — writing a `rule` or `fact` row whose `EXTRACTED_FROM` references the completed goal is what makes the funnel close. If an agent claims `done` without this step, the tool throws and the session errors out rather than silently closing the goal.

This is the central Anti-Amnesia mechanism: every finished task makes the codebase smarter. The requirement is not optional metadata; the engine treats its absence as an illegal transition.

### Lock 3 — The Breath Working-Memory Prompt

Every 3–5 mutation steps, the agent pauses and records a state checkpoint onto the task's immutable history log via `neurostrata_task_update` (`note` field). This gives instant crash recovery — if a session dies mid-edit, the replay log reconstructs exactly where the agent was, rather than losing weeks of reasoning archaeology. The working-memory notes are stamped with a timestamp, session ID, and a compact summary of the current intent.

The checkpoint budget is **enforced, not advisory**: the guard state machine (`src/guard/fsm.rs`) returns a `BreathRequired` rejection once `mutations_since_note >= 5`, which blocks further mutations until the agent records a note via `neurostrata_task_update(note=...)`. The rejection names the session, the task and the worktree, plus the next legal transition.

## Auto-Retrieved Graph Context & Subagent Prompt Injection

Creating or claiming a task triggers `build_task_graph_context` (`src/task/mod.rs`) — a hybrid vector + 1-hop graph search across governing rules, facts, procedures, and AST nodes relevant to the goal. The result is returned as a ready-to-paste block (`subagent_prompt_injection`) containing the task ID, governing rules, and call/import neighbors. The JSON `auto_retrieved_context` deliberately diverges: its Golden Rule delivery budget is 6,500 bytes, so an oversized rule defers later rules for the session even though `subagent_prompt_injection` renders every collected rule whole. Golden Rules are always whole in the prompt. Above 3,500 characters it drops code and document rows first, then cross-domain bridges, then the project background; one line, not counted in the 3,500, names what was left out and how many rows. Golden Rules and the other memory rows (at most five, each shortened) always stay, so the block can be longer than that.

Each spawned subagent plugin (OpenCode, Claude Code, Hermes, Codex CLI, GitHub Copilot CLI, OpenClaw) prepends this block automatically. A blank-brain subagent never spawns — context arrives before the prompt text begins. This is the brokerless team sync equivalent at the individual-subagent level: the graph does not care whether you share code over SSH or docker, the same context comes to every worker.
