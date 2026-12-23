# Harness pages: what each harness sends to the model

Task: neurostrata-f0vr. Answers issue #743. This is the light version, the
owner's choice on 2026-12-22.

## Why

The maintainer wants each harness's "token model" written down, so that a
context change made for one harness can be checked against the others.

The smoke test already runs Claude Code, Codex and OpenCode (plain and in
Code Mode) for real, against a scripted model. That model writes each
inference request it accepts to `logs/<agent>-requests.jsonl` (token counts,
unserved routes and over-limit requests are not written), but nothing turns
those logs into something a person can read. This adds that, and the small
amount of extra recording that it needs.

## Goals

- One page per harness and mode, generated from one smoke run. Each page
  says:
  - what reaches the model at session start, at each prompt, at tool calls
    and their results, at compaction and in subagents;
  - what stays the same from one request to the next, for caching;
  - what the run couldn't see.
- The pages are committed. When a harness version changes they are
  generated again, and the PR diff shows what moved.

## Non-goals

- Splitting the smoke script into a library.
- A check that fails when a page changes. The PR diff is the review.
- New harnesses (Copilot CLI, OpenClaw) and a real-model mode. Those are
  task neurostrata-b5wm. When the real-model mode comes, the committed
  pages still come from the scripted model: its replies are fixed, and
  the page script replaces what varies between runs (markers, temporary
  paths, times, ids) with placeholders, so two runs of the same versions
  give the same pages and a diff means something changed. Run dates stay
  in `run.json` and never reach a page. Requests are listed per session
  in arrival order; child sessions follow the parent call that spawned
  them, so a different schedule between runs does not reorder a page.
  The last step of the plan checks this with two independent runs.
  A call the driver itself makes only on some schedules (the Codex
  driver's wait while a child finishes) is shown once, as "the driver
  waited for the child", with no count, so whether it ran does not
  change the page.
  A real-model run goes through the same
  page script, marked "real model", is not committed, and is compared
  with the committed pages. A difference in where NeuroStrata's text sits
  or what is sent, not in reply wording, means the scripted replies need
  updating.
- Billed tokens, cache hits and tokenizing. A scripted model can't show
  them, and each page says so.

## How it lands

1. **The smoke suite as built:** #152, with the follow-up cases (task
   0q5c) folded in, as one PR from main.
2. **The harness pages:** a small PR from main, after the first one
   merges.

## Design

### What the smoke run adds to its logs

All of this is added to the existing capture. The existing checks and
their verdicts don't change, and a test pins that.

- **`run.json`, the run manifest.** It's written at the start and
  completed at the end. It holds:
  - `log_schema: 1`;
  - the UTC start time;
  - the tested and older NeuroStrata versions, each read separately;
  - each harness's pinned package and version;
  - each scenario that ran, with its harness, mode (`plain`, `code`),
    scenario name (`first`, `next`, `live`, `clear`, `child`, `upgraded`,
    and so on) and outcome (`ran`, `skipped`, `failed to run`);
  - the run's end state (`complete` or `interrupted`).

  The manifest only says whether each scenario ran. It holds no check
  verdicts, so a check failing for a known bug doesn't make the run
  incomplete.
- **Request lines.** Each one gains:
  - an id, in order;
  - the scenario;
  - the session it belongs to, as the driver knows it (the driver sends
    one session's turns at a time, and `twoSessions` switches sessions in
    known turns; `liveSession` stays one session across its daemon
    restart, which is logged as an event). When the driver can't tell, it
    writes `unknown`;
  - the route, as a fixed label (`messages`, `responses`, `chat`,
    `count_tokens`) or `other`; the path itself is never copied;
  - the headers on a fixed allowlist: `anthropic-beta`, `anthropic-version`
    and `openai-beta`. Cache keys are stored as a short hash, so they can
    be compared without being kept.
- **Call lines.** For each call the model made, the log records:
  - the call id;
  - the request it came from;
  - whether it is a NeuroStrata call, including one made from Code Mode
    `execute`, which the model already marks;
  - the request in which its result came back.

  Today these links exist only in memory.
- **Event lines.** These come from what the driver already knows:
  - a session id seen;
  - a prompt sent;
  - `/clear` sent;
  - a compaction started;
  - a subagent spawn answered;
  - a session ended;
  - the store's state after the end (a claim, a handoff note).

  An event that produces no model request still gets its line.
- **Token-count and unserved routes.** Each gets one line.
- **A budget of its own.** The new lines have their own limits: 20,000
  lines and 20 MB per run. The existing request accounting is left exactly
  as it is, so no smoke verdict can change. When the new budget runs out,
  `run.json` records the capture as incomplete.
- **Cache keys** (`prompt_cache_key`, `metadata.user_id` and
  `cache_control` ids) are replaced by a short hash in the copy that is
  written to disk. The in-memory request that the checks read is left
  unchanged. A test seeds a sentinel key and checks that it appears in none
  of the capture files (requests, calls, events, `run.json`). The child
  programs' own diagnostic logs are not part of the capture, and pages
  and fixtures are never built from them.
- **One small move:** the `Model` class and the log writer move into
  `scripts/smoke-model.mjs`, which can be imported without starting
  anything. The smoke script imports it, and the writer and reader test
  imports it too.

### The page script

```
node scripts/smoke-test.mjs ... --logs DIR --keep
#   prints: logs are in DIR/neurostrata-smoke-XXXXXX
node scripts/harness-pages.mjs --run DIR/neurostrata-smoke-XXXXXX \
  --out docs/features-api/harness-specs
```

- `--keep` matters, because a passing run deletes its logs.
- `--run` takes the exact run folder that smoke printed. There's no
  guessing among several runs. In a container smoke prints the container
  path (`/logs/neurostrata-smoke-XXXXXX`); pass the same folder as the host
  sees it, under the folder mounted at `/logs`. If the copy to `--logs`
  failed, the logs were inside the container and are gone; smoke says so
  and there is nothing to read. The page script
needs no container, network or binary. It writes one page per harness and
mode: `claude.md`, `codex.md`, `opencode.md`, `opencode-code.md`.

**What the script refuses:**
- a run without `run.json`;
- a run with an older or newer `log_schema`;
- a run with malformed or cut-off lines;
- an `interrupted` run, one where a scenario `failed to run`, or one
  started with any `--skip` or harness filter, unless `--partial` is
  given. Committed pages come only from a full run with no skips, so a
  scenario's outcome never depends on which options were left out. With `--partial`, each page says "partial run" at
  the top and lists what is missing.

It writes every page to a temporary folder, checks them all, then moves
them into place, so a failed or competing run never leaves a mix.

**Each page has:**
- **Header:** the harness, its version and mode, and the NeuroStrata
  version, taken from `run.json`. No date: two runs of the same versions
  must give the same page.
- **Sessions:** one section per scenario in run order (first, next, live,
  clear, child, upgraded, and so on). Upgrade sessions get a section of
  their own, labeled.
- **For each model request in a section:**
  - the route and API;
  - where the harness's own instructions sit (`system`, `instructions`,
    or the first message) and their size;
  - the tools offered. The full list is shown once per session; after
    that, only changes.
  - each piece of NeuroStrata text, with where it landed (system, which
    message, or the result of which call) and its UTF-8 size.
- **How a piece's size is measured:** exactly, when the piece has its own
  limits, such as the `[NeuroStrata Active Context] … [NeuroStrata End
  Active Context]` frame, a tagged block, or a NeuroStrata call result
  matched by call id. Otherwise the page gives the size of the message
  around it, labeled "inside a block of N bytes".
- **Kinds of text:** text the model wrote in its own calls is never
  counted as delivered. A NeuroStrata call result is labeled as a call
  result, which is different from text a hook added. A replay of an
  earlier message is labeled as a replay.
- **Events:** the steps that produced no model request, such as `/clear`
  or an end, are listed with what the driver or the store saw. They are
  never tied to the nearest request.
- **Caching:** each request is compared with the previous request of the
  same session, never with a request of `unknown` session. Parts are compared field by field, in a fixed order per API. That
  shows what the harness changed between requests; it does not show what
  a provider actually caches:
  - Anthropic Messages: `tools`, `system`, `messages`. Explicit
    `cache_control` breakpoints are listed.
  - Responses: `instructions`, `tools`, `input`.
  - Chat Completions: `tools`, then `messages` in order. Entries with
    role `system` or `developer` there count as the harness's
    instructions. The
  page shows:
  - the first part that differs in the raw request;
  - the first part that differs once ids and markers are replaced. Each
    distinct value gets its own placeholder (`marker#1`, `marker#2`), so a
    corrected rule still counts as a change;
  - whether a cache key is present, and whether it equals the parent's
    (subagents) or the previous session's. Keys are compared only when
    both sides have one.
- **Subagents:** each child request is marked by how it was attributed:
  - `seen`: the request carries the child's id;
  - `inferred`: the existing check worked it out, for example a Codex
    request without the parent's prompt;
  - `unknown`: neither.

  Cache keys are compared only for requests marked `seen`.
- **Not seen:** each fact the run couldn't show, with the reason:
  - Codex encrypts the child's task;
  - the Codex driver sends one prompt per run;
  - billed tokens, cache hits and tokenizing;
  - each scenario the smoke suite does not run in this harness and mode
    (for example Code Mode has no subagent, worktree, edit-gate,
    two-session or automatic-compaction case, and only Claude Code runs
    the upgrade), told apart from a scenario that was skipped or failed.

### Privacy

- Pages are built from an allowlist of fields: routes, tool names, part
  names, sizes, and placeholders. Cache keys appear as stable aliases
  (`key A`, `key B`, in order of first use), never as hashes, so a key
  that changes every run does not change the page. Sizes are measured
  after placeholders replace markers, paths, times and ids. No text from
  a request is copied onto a page.
- Routes appear only as their fixed labels, and tool
  names must match `[A-Za-z0-9_.:-]+`. Both are escaped for Markdown.
- Before writing a page or a test fixture, the script scans the rest of
  it and refuses on:
  - any absolute Unix or Windows path;
  - any home-folder or user name taken from the run's environment;
  - anything that looks like a key or a token;
  - a route with an unexpected segment.

### Size

- New log lines count only against their own budget (above).
- A page lists the tool inventory once per session, so pages stay
  small.
- A page longer than 200 KB is refused, with a message naming the
  section.

### Tests

- **Reader:** `scripts/harness-pages.test.mjs` runs on fixture logs cut
  from a real run, cleaned, and checked by the same scanner. It covers:
  - every section kind;
  - an OpenCode A → B → A session switch;
  - a Claude `/clear` with no request;
  - a Code Mode `execute` call compared with a direct MCP call;
  - a rule added before the cache boundary;
  - a rule replaced with another;
  - a marker-only change;
  - reordered tools;
  - a shortened history;
  - a `seen` child against an `unknown` one;
  - missing cache keys;
  - leftover paths and keys;
  - refused runs: interrupted, partial, wrong schema, cut-off.
- **Writer and reader together:** a test runs the scripted `Model` and the
  log writer with a fake client, then the page script. Generating twice
  gives the same pages.
- **No change to the smoke result:** a full smoke run after the change
  gives the same pass and fail set as before.

## Calls I made (the owner can overrule)

- OpenCode Code Mode gets its own page.
- Where a piece can't be measured exactly, the size of the message around
  it is given, labeled as such.
- Partial runs can make pages only with `--partial`, and those pages say
  so.
- Upgrade sessions get their own labeled section on the harness's page.
- Caching shows both the raw change and the change after placeholders.

## Left for the plan

Review round 5 also asked for more exact rules on several points. The plan
settles them as tests, without adding new parts:
- the expected scenario matrix and the skip variants;
- interleaved parent and child requests;
- call ids that are reserved before a turn is awaited;
- events labeled requested, observed or inferred;
- replay detection;
- the expected record counts that prove a capture is complete;
- where `run.json` sits when the logs could not be copied;
- versions that could not be read (shown as `unavailable`);
- writing the four pages as one step;
- limits on what the reader loads;
- updating the smoke docs.

## Left to the builder

- The exact page layout.
- The fixture sizes.
