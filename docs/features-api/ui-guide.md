# 🖌️ NeuroStrata Visual Interface & Obsidian Guide

NeuroStrata provides two complementary visual interfaces for exploring, auditing, and curating your AI agent's cognitive graph:
1. **The Embedded Web UI & Tauri Desktop App (`web-ui/` / `src-tauri/`):** An interactive 3D/2D Force Graph, SynapticMesh Inspector, and SPARQL/Digital-Twin console connected directly to the Rust daemon (`http://127.0.0.1:34343`).
2. **NeuroVault Obsidian Integration — Shipped in v1.19.0:** Bidirectional YAML-LD Markdown note synchronization and Open JSON Canvas spatial topology export are available via the `neurostrata_vault_sync` MCP tool, the `neurostrata-mcp vault-sync` CLI subcommand, and `POST /vault-sync` on the daemon. See [`docs/features-api/ops/obsidian.md`](ops/obsidian.md).

For tasks there is a separate local page, the [task board](#2-task-board).

---

## 1. Interactive 3D & 2D SynapticGraph Canvas

The Web UI renders your project's exported graph (`.NeuroStrata/graph/graph.json` or live daemon stream) as an interactive spatial network:
- **Tri-Strata & Domain Filtering:** Filter nodes by namespace (`global` vs. project namespaces), memory type (`rule`, `fact`, `procedure`, `task`, `symbol`), or declarative domain shelf.
- **Directed Edge Inspection:** Visualize `GOVERNS`, `DEPENDS_ON`, `RELATES_TO`, `EXTRACTED_FROM`, and Tree-sitter AST (`calls`, `imports`) relationships in real time.
- **Leiden Community Coloring:** Color-code clusters discovered by NeuroStrata's Leiden community detection engine (`src/community.rs`) to spot architectural coupling at a glance.
- **Bi-Temporal Time Slider:** Inspect active memories (`valid_to == 0`) or toggle superseded and archived nodes (`--include-archived`) to audit how architectural rules evolved over time.

### Refreshing the Graph Export
```bash
neurostrata-mcp export-graph
```

---

## 2. Task Board

The task board is a local page with one project's tasks: what waits for you, what is being worked on, what is blocked, and what is open or done. It is read-only, and the Web UI does not have a board yet.

```bash
neurostrata-mcp task board [namespace] [--text]
```

The command opens the page in your browser and prints its path. Without a namespace it takes the project of the current folder. `--text` prints the board in the terminal and opens nothing.

| Section | What it shows |
| --- | --- |
| **Needs you** | Questions that agents put on unfinished tasks, each with the task's title and when it was asked. You answer in the agent's session, not on the page. |
| **Working** | Tasks in progress. Each shows its subtasks at any depth, how many are done, and when its session was last seen. `STALE` means that the session has given no sign for an hour; `no session` means that none holds the task. |
| **Blocked** | Other blocked tasks, with the unfinished tasks they wait for, if any are named. |
| **Open** | Other open tasks: first those that can be started, then those that wait for another task. |
| **Done, last 7 days** | Finished tasks, the newest first. One whose pull request is still open, or merged and not marked as installed, stays longer; the heading is then just "Done". |

Needs you and Working are always there. The other sections appear only when they have tasks, and you can fold them. A task can also show its upstream issue and pull request, as an agent reported them.

A task with restricted access is not shown. The page only says how many there are. It shows no session, agent, assignee, branch or worktree.

While a daemon runs, it writes the page again soon after a task changes, and an open page reloads itself. "Updated" is the time of the last change on the board, so an old time does not mean that the page is behind. Without a daemon the page does not update, and the command says so.

The pages are in `boards/` in NeuroStrata's config folder, `~/.config/neurostrata/boards/`, one per project, outside your repositories. To turn the board off, set `coordination.task_board` to `false`; see [Task board](ops/building.md#task-board). While it is off, the command says so and shows nothing, also with `--text`.

---

## 3. SynapticMesh, SPARQL & Digital Twin Panels

- **SynapticMesh Status:** Inspect queued outbox records, peer sync history, and any preserved conflict variants across your team's Git mesh (`docs/mesh/synaptic-mesh.md`).
- **SPARQL 1.1 & SHACL Console:** Run W3C SPARQL queries (`neurostrata_sparql_query`) and inspect SHACL shape conformance reports (`src/schemas/shacl/`).
- **Digital Twin Panel:** Inspect versioned state vectors, compare versions (`neurostrata_twin_diff`), and list the twins of a namespace (`neurostrata_twin_list`).

---

## 4. Obsidian Vault Synchronization (`NeuroVault`)

Available as of v1.19.0. The bidirectional Vault-LD Markdown sync is exposed three ways: the `neurostrata_vault_sync` MCP tool, the `neurostrata-mcp vault-sync` CLI subcommand, and `POST /vault-sync` on the daemon. Export writes one YAML-LD 1.0 Markdown note per readable memory plus `topology.canvas` (Open JSON Canvas 1.0, nodes grouped by epistemic tier, WikiLink edges); import secret-scans and SHACL-validates every note BEFORE any store write. See [`ops/obsidian.md`](ops/obsidian.md) for the full reference.
