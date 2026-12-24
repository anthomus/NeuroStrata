# Harness Pages Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Generate one committed page per harness and mode that says what
reaches the model, from one smoke run's logs.

**Architecture:**

- **Smoke run:** it writes a little more into its log folder: a run
  manifest, request lines with session and route, call links, and events.
  It writes these through a capture log that has a budget of its own. The
  log never throws, and never changes a check's verdict.
- **Page script:** an offline script reads that folder, works out per
  request where each piece of NeuroStrata text landed and what changed
  since the session's previous request, and writes the pages in one step.

**Tech Stack:** Node 22 ES modules, `node:test`, no new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-22-harness-box-design.md`.
Executors read both, including the spec's "Left for the plan" list. Every
item on that list is a test below.

## Global Constraints

- No check or verdict of `scripts/smoke-test.mjs` changes. The existing
  request accounting (`MAX_REQUESTS = 200`, `MAX_REQUEST_BYTES = 4 MiB`,
  `MAX_CAPTURE_BYTES = 200 MiB`) stays as it is.
- The new capture has its own budget: 20,000 lines and 20 MB per run.
  When it's exceeded, the run is marked `incomplete` and nothing throws.
- No text from a request is copied onto a page. Pages show only route
  labels, tool names, part names, sizes, placement, and placeholders.
- Route labels: `messages`, `responses`, `chat`, `count_tokens`, `other`.
- Allowed headers: `anthropic-beta`, `anthropic-version`, `openai-beta`.
  Auth headers are never written.
- Cache-key fields (`prompt_cache_key`, `metadata.user_id`, `cache_control`
  ids) are hashed in the copy written to disk: `sha256(value)` cut to 12
  hex characters.
- Pages: `claude.md`, `codex.md`, `opencode.md`, `opencode-code.md` in
  `docs/features-api/harness-specs/`. A page longer than 200 KB is
  refused.
- Committed content uses podman. Nothing private: no names, paths or
  personal details.
- This lands as its own PR, from main (the smoke suite merged as #946).
  Commits go on a new fork branch `test/harness-pages`, cut from main, and are not pushed
  upstream.

## Review Focus

1. A smoke run killed midway: its pages must be refused without
   `--partial`. Task 4, `refuses an interrupted run`.
2. Two smoke runs in one `--logs` folder: the reader reads only the folder
   given and never mixes them. Task 4, `reads only the given run`.
3. A rule corrected between two requests in one session: it must show as a
   change at the system or message part, not be hidden by placeholders.
   Task 5, `rule replaced is a change`.
4. A child request with no id that arrives between parent requests: it is
   marked `unknown` and its cache key is never compared. Task 5,
   `unknown child is not compared`.
5. A user name or home path left in a nested tool result: page writing
   stops with the path named, and no page is written. Task 5,
   `refuses leftover private names`.

---

### Task 1: Move the scripted model into an importable file

**Files:**

- Create: `scripts/smoke-model.mjs`: the `Model` class (from
  `smoke-test.mjs` lines 741–937), `tokensFor`, `anthropicReply`,
  `responsesReply` and `chatReply` (lines 942–1083), and the
  `MAX_REQUEST*`/`MAX_CAPTURE_BYTES` constants.
- Modify: `scripts/smoke-test.mjs`: delete those lines and import them.
- Test: `scripts/smoke-model.test.mjs`

**Interfaces:**

- Produces:

  - `export class Model`, with
    `static start(name, turns, { logDir, capture } = {}) → Promise<Model>`.
    `logDir` replaces the global `logs`. `capture` is a `CaptureLog`
    (Task 2) or `undefined`.
  - Every existing method and field, unchanged: `work`, `after`,
    `replyTo`, `added`, `addedBetween`, `countIn`, `memoryCalls`, `callOf`,
    `requests`, `compacting`, `overLimit`, `failure`, `stop`.

- [ ] **Step 1: Write the failing tests**
  - `imports without side effects`:
    `await import('./smoke-model.mjs')`. Assert that no new file appears in
    the folder and the process has no listening server.
  - `call ids are kept per request when turns overlap`:
    - Start a Model whose first turn is an async function that waits
      200 ms and returns `{tool:'neurostrata_task_get', args:{}}`, and
      whose second turn is `{tool:'read', args:{}}`.
    - POST two `/v1/messages` work requests (each with a `tools` array)
      without waiting between them.
    - Assert `model.callOf[0]` and `model.callOf[1]` are the ids of the
      calls in the replies to request 0 and request 1.
- [ ] **Step 2: Run them, and see them fail**
  - Run: `node --test scripts/smoke-model.test.mjs`
  - Expected: FAIL, because the module isn't found.
- [ ] **Step 3: Move the code**
  - In `answer()`, take the work index (`this.work.length - 1`) right
    after the push, before the turn is awaited, and use that index for
    `callOf`. That fixes the race.
  - Change no other behavior.
- [ ] **Step 4: Run the tests and a syntax check**
  - Run: `node --test scripts/smoke-model.test.mjs && node --check scripts/smoke-test.mjs`
  - Expected: PASS, and no output from the check.
- [ ] **Step 5: Commit:** `test: scripted smoke model in its own importable file (f0vr)`

### Task 2: Capture log with its own budget

**Files:**

- Create: `scripts/smoke-capture.mjs`
- Modify: `scripts/smoke-model.mjs`. `answer()` calls the capture for
  every request: served, token-count, and unserved alike.
- Test: `scripts/smoke-capture.test.mjs`

**Interfaces:**

- Consumes: `Model` from Task 1.
- Produces:

  - `export class CaptureLog`:
    - constructor `(dir, { maxLines = 20000, maxBytes = 20e6 } = {})`;
    - `request({ model, scenario, session, route, headers, body, kind }) → number`
      returns the request id. Ids are reserved in arrival order, before
      any await;
    - `call({ model, callId, fromRequest, neurostrata })`;
    - `result({ model, callId, inRequest })`;
    - `event({ model, scenario, session, name, how, data })`, where `how`
      is one of `requested`, `observed`, `inferred`;
    - `incomplete: boolean`.
    - No method ever throws. A write error or a spent budget sets
      `incomplete`.
  - It writes `capture.jsonl`, one JSON object per line, each with
    `t: 'request'|'call'|'result'|'event'`.
  - `export function routeLabel(urlPath) → 'messages'|'responses'|'chat'|'count_tokens'|'other'`
  - `export function redactForDisk(body) → object`: a deep copy with the
    cache-key fields hashed.

- [ ] **Step 1: Write the failing tests**
  - `routeLabel`:
    - `/v1/messages` gives `messages`;
    - `/x/v1/chat/completions?y=1` gives `chat`;
    - `/v1/messages/count_tokens` gives `count_tokens`;
    - `/etc/passwd` gives `other`.
  - `redactForDisk hides cache keys`: a body with `prompt_cache_key:
'SENTINEL-KEY-1'`, `metadata.user_id: 'SENTINEL-KEY-2'` and a nested
    `cache_control` id. The file text contains no `SENTINEL`, and the
    original object is unchanged.
  - `drops auth headers`: headers `authorization`, `x-api-key` and
    `anthropic-beta`. Only `anthropic-beta` is written.
  - `own budget`: with `maxLines: 3`, the fourth call sets `incomplete`
    and doesn't throw. With the folder made read-only, `request()` sets
    `incomplete` and doesn't throw.
  - `model counts every route`:
    - Start a Model with a capture, then POST a count-token call, an
      unserved route and a work request.
    - The capture has three request lines, with labels `count_tokens`,
      `other` and `messages`.
    - `model.requests.length` is still 1, as today.
  - `call and result links`: a work request whose reply calls a tool, then
    a request carrying that tool's result. There is one call line and one
    result line, with matching `callId` and the right request ids.
- [ ] **Step 2: Run them, and see them fail**
  - Run: `node --test scripts/smoke-capture.test.mjs`
  - Expected: FAIL, because the module isn't found.
- [ ] **Step 3: Implement it**
  - `CaptureLog` uses `appendFileSync` inside try/catch.
  - The Model calls the capture before its own limit checks, so the
    existing accounting is untouched.
  - A result's request is found by scanning that request's messages for
    the call id: `tool_use_id`, `call_id` or `tool_call_id`.
- [ ] **Step 4: Run all script tests**
  - Run: `node --test scripts/smoke-capture.test.mjs scripts/smoke-model.test.mjs`
  - Expected: PASS.
- [ ] **Step 5: Commit:** `test: smoke capture log with its own budget (f0vr)`

### Task 3: Manifest, markers, scenarios and events in the smoke run

**Files:**

- Create: `scripts/smoke-manifest.mjs`
- Modify: `scripts/smoke-test.mjs`:
  - `marker()`;
  - `runSession`;
  - the drivers' prompt, `/clear` and spawn points;
  - `twoSessions`, `clearSession`, `liveSession` and `autoCompactSession`;
  - the run's end and its signal handlers.
- Test: `scripts/smoke-manifest.test.mjs`

**Interfaces:**

- Consumes: `CaptureLog` (Task 2).
- Produces:

  - `export class RunManifest(dir)`, with these methods:
    - `start({ newVersion, oldVersion, harnesses, planned, privateNames })`;
    - `ran(scenarioKey, outcome)`, where outcome is `ran`, `skipped` or
      `failed to run`;
    - `marker(kind, value)`;
    - `end(state)`, where state is `complete` or `interrupted`.
  - It writes `run.json` through a temporary file and a rename, at start
    and again at each change. `run.json` holds:
    - `log_schema: 1`;
    - `started_at`, in UTC ISO format;
    - `versions`: `{new, old}`, each a version string or `unavailable`.
      Diagnostic text is never stored;
    - `harnesses`: `[{name, package, version, mode}]`;
    - `planned`: `[{key, harness, mode, scenario}]`;
    - `outcomes`: `{key: outcome}`;
    - `markers`: `[{kind, value}]`;
    - `private_names_sha256`: the sha256 of the user name, of the home
      folder's base name, and of the run root's base name;
    - `capture_incomplete: boolean`;
    - `state`.
  - Marker kind comes from the marker's prefix:
    - `rule`, `newrule` and `liverule` give `rule`;
    - `fact` gives `fact`;
    - `look` gives `file`;
    - `note` gives `handoff`;
    - `label` gives `task`;
    - `edit` gives `edit`.
  - Scenario key: `${harness}/${mode}/${scenario}`. The modes are `plain`
    and `code`. The scenario is the `runSession` label without its leading
    `-`, or `first` when the label is empty.
  - Sessions and their labels, set by the driver as `model.session`:
    - `main` by default;
    - `twoSessions` uses `A` and `B` in its known turns;
    - `clearSession` uses `before-clear` and `after-clear`;
    - `liveSession` stays `main`, with an `observed` event
      `daemon-restart`.
  - Events:
    - `prompt` (`requested`), sent by each driver at each prompt it sends;
    - `/clear` (`requested`);
    - `compaction`: `requested` when the driver asks, `observed` when a
      summary request arrives, `inferred` when OpenCode's history gets
      shorter;
    - `subagent-spawn` (`observed`), when the model answers a spawn turn;
    - `end`: `observed`, from `session.sawEnd`;
    - `daemon-restart`.

- [ ] **Step 1: Write the failing tests**
  - `manifest round trip`: `start`, then two `ran` calls, a marker and
    `end('complete')`. `run.json` parses, has `log_schema` 1, and keeps its
    outcomes.
  - `interrupted is written on a signal path`: call `end('interrupted')`
    without `ran`. The planned scenario is still there, with no outcome.
  - `unreadable version`: `versions.new` is `'unavailable'` when given
    `{ok:false, text:'exited 1: boom'}`, and the text `boom` appears
    nowhere in the file.
  - `marker kinds`: each prefix in the mapping above gives its kind.
- [ ] **Step 2: Run them, and see them fail**
  - Run: `node --test scripts/smoke-manifest.test.mjs`
  - Expected: FAIL, because the module isn't found.
- [ ] **Step 3: Implement `RunManifest`, then wire it into
      `smoke-test.mjs`**
  - `planned` is built at start from the same calls the main flow makes,
    minus `--skip` entries. `run.json` also records `options`: every
    `--skip` value and any harness filter given.
  - The `exit`, `uncaughtException` and signal handlers call
    `end('interrupted')`. Only the normal finish calls `end('complete')`.
- [ ] **Step 4: Run all script tests and a syntax check**
  - Run: `node --test scripts/*.test.mjs && node --check scripts/smoke-test.mjs`
  - Expected: PASS.
- [ ] **Step 5: Commit:** `test: smoke run manifest, markers and events (f0vr)`

### Task 4: Page reader: load and refuse

**Files:**

- Create: `scripts/harness-pages.mjs`. It exports its functions, and
  `main()` runs only when it is called as a program.
- Create: `scripts/harness-pages.test.mjs` and
  `scripts/fixtures/harness-pages/`, holding small run folders written by
  the tests' own helper.

**Interfaces:**

- Consumes: the `run.json` and `capture.jsonl` formats (Tasks 2–3), plus
  the existing `<model>-requests.jsonl` bodies.
- Produces:

  - `export async function loadRun(dir, { partial = false }) → Run`.
    `Run` holds: `manifest`, `scenarios`, which is a `Map` from key to
    `{requests[], calls[], results[], events[]}`, and `missing[]`.
  - `dir` is the folder that holds `run.json`, or a folder whose `logs/`
    holds it (the fallback layout when the logs couldn't be copied).
  - Limits: each line at most 5 MB, each file at most 250 MB, the run at
    most 1 GB. Files are read line by line, and a request body is cut down
    to its parts' digests and sizes once it has been analyzed (Task 5).

- [ ] **Step 1: Write the failing tests.** Each one builds a fixture
      folder.
  - `reads only the given run`: two run folders under one parent. Loading
    one returns only its scenarios.
  - `fallback layout`: `run.json` sits under `logs/`, and it loads.
  - `refuses no manifest`. `refuses wrong schema`, which covers
    `log_schema` 0 and 2.
  - `refuses a cut-off line`: the last line has no closing brace.
  - `refuses an interrupted run`: the error names `interrupted`. With
    `partial: true` it loads, and `missing` lists the scenarios that have
    no outcome.
  - `refuses failed to run`, and `refuses capture_incomplete`. Both load
    with `partial`.
  - `refuses oversize`: a 6 MB line.
  - `refuses a run with skips`: `options.skip` is `["handoff"]`; the error
    names the skip. With `partial` it loads.
- [ ] **Step 2: Run them, and see them fail**
  - Run: `node --test scripts/harness-pages.test.mjs`
  - Expected: FAIL.
- [ ] **Step 3: Implement `loadRun`**
  - Each error message names the run folder and the reason.
- [ ] **Step 4: Run the tests**
  - Run: `node --test scripts/harness-pages.test.mjs`
  - Expected: PASS.
- [ ] **Step 5: Commit:** `test: harness pages reader refuses bad runs (f0vr)`

### Task 5: Page reader: analyze, render, check, publish

**Files:**

- Modify: `scripts/harness-pages.mjs`
- Test: `scripts/harness-pages.test.mjs`

**Interfaces:**

- Consumes: `loadRun` (Task 4).
- Produces:

  - `export function parts(body, api) → [{name, bytes, digest}]`:
    - for Anthropic: `tools`, `system`, then `messages[i]`;
    - for Responses: `instructions`, `tools`, then `input[i]`;
    - for Chat: `tools`, then `messages[i]`. A message whose role is
      `system` or `developer` is tagged as instructions.
  - `export function pieces(request, run) → [{kind, where, bytes, exact, delivery}]`,
    where:
    - `kind` is one of `rule`, `fact`, `handoff`, `file`, `task`, `frame`;
    - `where` is `system`, `instructions`, `message[i]`, or
      `result:<callId>`;
    - `delivery` is one of `first`, `replay`, `call result`, `unclear`.
    - Text matches in this order:
      1. a NeuroStrata call result, matched by call id;
      2. a whole frame: `[NeuroStrata Active Context]` up to
         `[NeuroStrata End Active Context]`, or a `[NeuroStrata Handoffs]`
         block;
      3. a marker found anywhere else. Then `exact` is false, and `bytes`
         is the size of the block around it.
    - The model's own call arguments are skipped.
    - A piece is a `replay` when the same session's previous request has a
      message with the same digest at the same index.
  - `export function firstDifference(prev, cur, placeholders) → {raw, normalized}`.
    Each value is a part name or `none`.
    - `placeholders` is one map per session, from marker or id value to
      `kind#n`, filled in order of first sighting. It is never reset
      within a session.
    - Comparison is only ever within one session. A request in an
      `unknown` session is never compared.
  - `export function attribution(request, run) → 'own'|'seen'|'inferred'|'unknown'`:
    - `seen`: the request's body or headers carry the child id that an
      event recorded;
    - `inferred`: the existing rule, meaning no user message contains the
      parent's prompt;
    - `unknown` in every other case.
    - Cache keys are compared only between `own` and `seen` requests, and
      only when both sides carry a key.
  - `export function render(run) → Map<filename, markdown>`. The four page
    names are listed under Global Constraints. Each page has these
    sections:
    - a header from the manifest: harness, version, mode and NeuroStrata
      version, with no date; marked "Partial run" when `missing.length`
      or any skip;
    - cache keys as aliases `key A`, `key B`, in order of first use per
      page, never hashes; sizes measured after placeholders are applied;
    - the Codex driver's own wait call (a `sleep` shell call the driver
      makes while a child finishes) shown once as "the driver waited for
      the child", with no count;
    - one section per scenario, in `planned` order;
    - per request: the route label, the instructions' place and size, the
      tools (the full list on a session's first request, only changes
      after that), and the pieces;
    - events, listed separately;
    - "Other requests": token-count calls and `other` routes, counted per
      session, with no path shown;
    - caching;
    - "Not seen", with the reasons below.
  - The "Not seen" text, exactly as written here:
    - "Billed tokens, cache hits and tokenizing: the scripted model can't
      show them."
    - For Codex: "A second prompt in one run: the current driver sends one
      prompt per `codex exec`."
    - For Codex: "The child's task: Codex sends it in an encrypted field,
      so only its size is shown."
  - `export function privacyProblems(text, run) → string[]`. It finds:
    - absolute POSIX paths, meaning a `/` followed by two or more
      segments, outside a route label;
    - Windows paths, such as `C:\` or `\\server`;
    - URLs with credentials;
    - strings shaped like keys: `sk-`, `ghp_`, or 32 or more hex or
      base64 characters;
    - any word whose sha256 is in `private_names_sha256`.
  - `export async function publish(pages, outDir)`. It writes in four
    steps:

    1. take a lock, `outDir + '.lock'`, created exclusively;
    2. write every page into `outDir + '.tmp-' + pid`;
    3. run `privacyProblems` and the 200 KB check on each page;
    4. rename `outDir` to `.old-<pid>`, rename the temporary folder to
       `outDir`, then remove `.old`.

    On any failure it puts the old folder back. A leftover `.tmp` or
    `.old` folder from an earlier crash is removed first, while the lock
    is held.

  - `main`: `node scripts/harness-pages.mjs --run DIR --out DIR [--partial]`.

- [ ] **Step 1: Write the failing tests.** Fixtures are built by the test
      helper, from trimmed bodies of a real smoke run (Task 6 adds those).
  - `each section kind`: a fixture with start, prompt, tool result,
    compaction, subagent and end gets every section heading.
  - `A to B to A`: the second `A` request is compared with the first `A`
    request, not with `B`.
  - `clear has no request`: `/clear` appears under Events, and no request
    row is tied to it.
  - `code mode result`: an `execute` result marked as a NeuroStrata call
    is a `call result`, the same as a direct MCP call.
  - `rule added before the boundary`: a request whose system part gains a
    rule frame. Its `normalized` value is `system` (Anthropic). Its `raw`
    value is also `system`.
  - `rule replaced is a change`: the same rule frame with a different rule
    marker. `normalized` is still `system`, because the new value gets
    `rule#2`.
  - `marker-only rerun is equal`: two fixture runs that are identical
    except for their marker values render byte-identical pages.
  - `two runs of the same versions give the same page`: two fixture runs
    that differ only in date, cache keys, markers, temporary paths, ids
    and whether the Codex driver's wait call ran; `render` gives
    byte-identical pages.
  - `reordered tools`: `normalized` is `tools`.
  - `shortened history`: `normalized` is `message[n]`, at the first
    removed index.
  - `Anthropic order`: when both tools and system change, the result is
    `tools`.
  - `Chat instructions`: a `developer` message counts as instructions and
    is not counted again as a message.
  - `unknown child is not compared`: a child request with no id, arriving
    between two parent requests, is marked `unknown`, and the page shows
    no key comparison for it.
  - `missing keys`: when neither request has a key, the page says "no
    cache key". It never says "equal".
  - `refuses leftover private names`: a nested tool result holding the
    hashed user name, `/home/<name>/x`, `C:\Users\x` and `sk-abc…`.
    `publish` rejects it and names each problem, and the old pages are
    unchanged.
  - `route labels are not paths`: a page with `messages` and
    `count_tokens` passes `privacyProblems`.
  - `publish is all or nothing`: if writing the third page throws, all
    four old pages are still in place. A second `publish` holding the lock
    waits, or fails with "locked".
  - `over 200 KB`: the error names the scenario section.
  - `fixtures are clean`: `privacyProblems` on every committed fixture
    file finds nothing.
- [ ] **Step 2: Run them, and see them fail**
  - Run: `node --test scripts/harness-pages.test.mjs`
  - Expected: the Task 4 tests pass, and the new ones fail.
- [ ] **Step 3: Implement**
  - `parts`, `pieces`, `firstDifference`, `attribution`, `render`,
    `privacyProblems`, `publish` and `main`.
- [ ] **Step 4: Run the tests**
  - Run: `node --test scripts/*.test.mjs`
  - Expected: PASS.
- [ ] **Step 5: Commit:** `test: harness pages from a smoke run's logs (f0vr)`

### Task 6: Real run, pages, docs

**Files:**

- Create: `docs/features-api/harness-specs/{claude,codex,opencode,opencode-code}.md`,
  generated.
- Create: `scripts/fixtures/harness-pages/` additions: trimmed, cleaned
  request bodies from this run.
- Modify: `docs/features-api/ops/smoke-test.md`:
  - the logs section now describes `run.json` and `capture.jsonl`;
  - a new section, "Harness pages", with the two commands;
  - the note that a passing run deletes its logs unless `--keep`.
- Modify: `docs/README.md`: link the harness pages.

- [ ] **Step 1: Run the full smoke in a container, keeping the logs.**
      Check that the host has 4 GB free first.
  - Run, from Git Bash on this machine (Docker Desktop is allowed here;
    committed docs say podman):
    `MSYS_NO_PATHCONV=1 docker run --rm --init --memory 2g --memory-swap 2g --cpus 2 --pids-limit 512 --oom-score-adj 1000 -v "<scripts>:/scripts:ro" -v "<new>:/new:ro" -v "<old>:/old:ro" -v "<logs>:/logs" -v ns-smoke-trial-models:/models ns-smoke-trial:1 node /scripts/smoke-test.mjs --binary /new/neurostrata-mcp --old-binary /old/neurostrata-mcp --model-cache /models --logs /logs --keep`
  - Expected: the same PASS and FAIL set as a run of the unchanged script
    on the same build (main `a33cbd964` gave 69/23, `results/night-main-a9ce`), and `run.json` with `state: complete` and
    `capture_incomplete: false`.
  - If the set differs, stop and use superpowers:systematic-debugging.
    The change must not alter verdicts.
- [ ] **Step 2: Generate the pages**
  - Run: `node scripts/harness-pages.mjs --run <logs>/neurostrata-smoke-XXXXXX --out docs/features-api/harness-specs`
  - Expected: four pages, with no privacy refusal.
- [ ] **Step 3: Read each page against the run.** Check that:
  - each harness's instructions, its tools and the NeuroStrata frames sit
    where the existing checks say they do;
  - the known bugs from the smoke docs show as missing pieces, not as
    errors.
- [ ] **Step 4: Generate a second time from the same run**
  - Run: `node scripts/harness-pages.mjs --run <same> --out <tmp>`, then
    `diff -r`.
  - Expected: no difference.
- [ ] **Step 4b: A second, independent smoke run of the same binaries.**
      Run Step 1 again into a new logs folder, generate pages into `<tmp2>`,
      then `diff -r` against Step 2's pages.
  - Expected: no difference. If something differs, name what varies
    (marker, path, time, id, request order), make `render` replace it with
    a placeholder or a stable sort, add that value to the test
    `two runs of the same versions give the same page`, and repeat this
    step.
- [ ] **Step 5: Add trimmed fixtures from this run.** Re-run
      `node --test scripts/*.test.mjs`.
  - Expected: PASS, including `fixtures are clean`.
- [ ] **Step 6: Update the docs, then commit:** `docs: harness pages for Claude Code, Codex and OpenCode (f0vr, #743)`
