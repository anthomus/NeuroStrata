// Tests for the harness pages script: node --test scripts/harness-pages.test.mjs
import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { loadRun } from './harness-pages.mjs'

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'harness-pages-'))

/** Writes a small run folder: run.json, capture.jsonl and request bodies. */
function writeRun(dir, { manifest = {}, capture, requests = {} } = {}) {
  fs.mkdirSync(dir, { recursive: true })
  const run = {
    log_schema: 1,
    started_at: '2026-01-01T00:00:00.000Z',
    versions: { new: '1.2.3', old: '1.1.0' },
    harnesses: [{ name: 'claude', package: 'p', version: '1', mode: 'plain' }],
    planned: [
      {
        key: 'claude/plain/first',
        harness: 'claude',
        mode: 'plain',
        scenario: 'first'
      }
    ],
    options: { skip: [] },
    outcomes: { 'claude/plain/first': 'ran' },
    markers: [],
    private_names_sha256: [],
    capture_incomplete: false,
    state: 'complete',
    ...manifest
  }
  fs.writeFileSync(path.join(dir, 'run.json'), JSON.stringify(run))
  const lines = capture ?? [
    {
      t: 'request',
      id: 0,
      model: 'claude',
      scenario: 'claude/plain/first',
      session: 'main',
      route: 'messages',
      kind: 'work',
      headers: {},
      bytes: 10,
      line: 0
    },
    {
      t: 'event',
      model: 'claude',
      scenario: 'claude/plain/first',
      session: 'main',
      name: 'prompt',
      how: 'requested'
    }
  ]
  fs.writeFileSync(
    path.join(dir, 'capture.jsonl'),
    lines
      .map((l) => (typeof l === 'string' ? l : JSON.stringify(l)))
      .join('\n') + '\n'
  )
  const bodies = Object.keys(requests).length
    ? requests
    : {
        claude: [
          { kind: 'work', body: { messages: [], tools: [{ name: 'Read' }] } }
        ]
      }
  for (const [model, list] of Object.entries(bodies))
    fs.writeFileSync(
      path.join(dir, `${model}-requests.jsonl`),
      list.map((l) => JSON.stringify(l)).join('\n') + '\n'
    )
  return dir
}

const refuses = async (dir, word, opts = {}) =>
  assert.rejects(loadRun(dir, opts), (e) => {
    assert.match(e.message, new RegExp(word))
    assert.ok(e.message.includes(dir), `names the folder: ${e.message}`)
    return true
  })

test('loads a complete run', async () => {
  const dir = writeRun(tmp())
  const run = await loadRun(dir)
  const s = run.scenarios.get('claude/plain/first')
  assert.equal(s.requests.length, 1)
  assert.deepEqual(s.requests[0].body.tools, [{ name: 'Read' }])
  assert.equal(s.events.length, 1)
  assert.deepEqual(run.missing, [])
})

test('reads only the given run', async () => {
  const parent = tmp()
  const a = writeRun(path.join(parent, 'neurostrata-smoke-a'))
  writeRun(path.join(parent, 'neurostrata-smoke-b'), {
    manifest: {
      planned: [
        {
          key: 'codex/plain/first',
          harness: 'codex',
          mode: 'plain',
          scenario: 'first'
        }
      ],
      outcomes: { 'codex/plain/first': 'ran' }
    },
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'codex',
        scenario: 'codex/plain/first',
        session: 'main',
        route: 'responses',
        kind: 'work',
        headers: {},
        bytes: 1,
        line: 0
      }
    ],
    requests: { codex: [{ kind: 'work', body: { input: [] } }] }
  })
  const run = await loadRun(a)
  assert.deepEqual([...run.scenarios.keys()], ['claude/plain/first'])
})

test('fallback layout', async () => {
  const dir = tmp()
  writeRun(path.join(dir, 'logs'))
  const run = await loadRun(dir)
  assert.equal(run.scenarios.get('claude/plain/first').requests.length, 1)
})

test('refuses no manifest', async () => {
  const dir = tmp()
  await refuses(dir, 'no run.json')
})

test('refuses wrong schema', async () => {
  for (const log_schema of [0, 2]) {
    const dir = writeRun(tmp(), { manifest: { log_schema } })
    await refuses(dir, 'log_schema')
  }
})

test('refuses a cut-off line', async () => {
  const dir = writeRun(tmp())
  fs.appendFileSync(path.join(dir, 'capture.jsonl'), '{"t":"event","name":"x"')
  await refuses(dir, 'malformed')
})

test('refuses an interrupted run', async () => {
  const dir = writeRun(tmp(), {
    manifest: {
      state: 'interrupted',
      planned: [
        {
          key: 'claude/plain/first',
          harness: 'claude',
          mode: 'plain',
          scenario: 'first'
        },
        {
          key: 'claude/plain/next',
          harness: 'claude',
          mode: 'plain',
          scenario: 'next'
        }
      ]
    }
  })
  await refuses(dir, 'interrupted')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.missing, ['claude/plain/next'])
})

test('refuses failed to run', async () => {
  const dir = writeRun(tmp(), {
    manifest: { outcomes: { 'claude/plain/first': 'failed to run' } }
  })
  await refuses(dir, 'failed to run')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.missing, ['claude/plain/first'])
})

test('refuses capture_incomplete', async () => {
  const dir = writeRun(tmp(), { manifest: { capture_incomplete: true } })
  await refuses(dir, 'incomplete')
  await loadRun(dir, { partial: true })
})

test('refuses oversize', async () => {
  const dir = writeRun(tmp())
  fs.appendFileSync(
    path.join(dir, 'capture.jsonl'),
    JSON.stringify({ t: 'event', data: 'x'.repeat(6e6) }) + '\n'
  )
  await refuses(dir, '5 MB')
})

test('refuses a run with skips', async () => {
  const dir = writeRun(tmp(), { manifest: { options: { skip: ['handoff'] } } })
  await refuses(dir, 'handoff')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.skipped, ['handoff'])
})
