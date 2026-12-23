import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import {
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
  mkdirSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  canonicalTempDir,
  writeMarker
} from '../../tests/fixtures/root-marker-layout.mjs'
import plugin, {
  createHarnessPlugin,
  detectTaskIntentsLocal,
  parseGuardValidate,
  parseFileMemoryHits,
  resolveConfig,
  NeuroStrataMCPClient,
  adapterStatus,
  onTurnEnd,
  fetchContextPlan,
  resetClientForTesting,
  prefetchMemoriesForFile,
  SUBAGENT_CONTEXT_MARKER,
  buildSubagentContextHeader,
  injectSubagentPrompt,
  WORKING_SET_FRAME_OPEN,
  WORKING_SET_FRAME_CLOSE,
  __workingSetTest
} from './dist/index.js'

function resetModuleState() {
  resetClientForTesting()
}

test('Plugin.define exports V2 setup and registers execute.before hook', async () => {
  assert.equal(plugin.id, 'neurostrata')
  assert.equal(typeof plugin.setup, 'function')

  let registeredHook = null
  let registeredCallback = null
  const ctx = {
    config: {
      namespace: 'test-ns',
      endpoint: 'http://127.0.0.1:1/mcp',
      bearerToken: 'test-token',
      strictMode: true,
      requestTimeoutMs: 100
    },
    tool: {
      hook: async (name, cb) => {
        registeredHook = name
        registeredCallback = cb
      }
    }
  }

  await plugin.setup(ctx)
  assert.equal(registeredHook, 'execute.before')
  assert.equal(typeof registeredCallback, 'function')

  // Non-mutating tool passes through without throwing
  await registeredCallback({
    tool: 'read',
    input: { path: 'foo' },
    sessionID: 's1'
  })

  // Mutating tool invokes guard_validate and fails closed when core unreachable
  await assert.rejects(
    () =>
      registeredCallback({
        tool: 'write',
        input: { path: 'foo.txt', content: 'bar' },
        sessionID: 's1'
      }),
    /Guard validation unavailable/
  )
})

test('parseGuardValidate and detectTaskIntentsLocal', () => {
  const verdict = parseGuardValidate(
    JSON.stringify({
      verdict: {
        bucket: 'DeterministicReject',
        reasons: ['claim task first']
      },
      rule_ids_triggered: ['r1']
    })
  )
  assert.equal(verdict.verdict, 'reject')
  assert.deepEqual(verdict.reasons, ['claim task first'])

  const intents = detectTaskIntentsLocal('TODO: wire up validation later')
  assert.equal(intents.length, 1)
  assert.equal(intents[0].marker, 'todo:')
})

// ─── Mock local HTTP JSON-RPC server for healthy daemon round-trip ───

function makeMockRpcResponse(id, resultObj, errorObj = null) {
  return JSON.stringify({
    jsonrpc: '2.0',
    id,
    ...(errorObj ? { error: errorObj } : { result: resultObj })
  })
}

function createMockDaemonServer(port = 0) {
  // Cross-test call counter, surfaced so tests can assert a deduped touch
  // did not re-query the daemon.
  const counters = { memoriesForFile: 0 }
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      if (req.method !== 'POST') {
        res.writeHead(405)
        res.end()
        return
      }
      let body = ''
      req.on('data', (chunk) => (body += chunk))
      req.on('end', () => {
        try {
          const payload = JSON.parse(body)
          const id = payload.id ?? 0
          const method = payload.method
          if (method === 'tools/list') {
            res.writeHead(200, { 'Content-Type': 'application/json' })
            res.end(
              makeMockRpcResponse(id, {
                tools: [
                  { name: 'neurostrata_guard_validate' },
                  { name: 'neurostrata_task_create' },
                  { name: 'neurostrata_get_snapshot' },
                  { name: 'neurostrata_append_log' },
                  { name: 'neurostrata_search_memory' },
                  { name: 'neurostrata_context_plan' },
                  { name: 'neurostrata_memories_for_file' }
                ]
              })
            )
            return
          }
          if (method === 'tools/call') {
            const params = payload.params ?? {}
            const name = params.name ?? params.arguments?.name
            if (
              name === 'neurostrata_context_plan' &&
              params.arguments?.trigger === 'file_touch'
            ) {
              counters.memoriesForFile++
              counters.fileTouchArgs = params.arguments
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: JSON.stringify({
                        files: (params.arguments?.files ?? []).map((path) => ({
                          path,
                          memories: [
                            {
                              id: 'mem-rule-1',
                              valid_from: '2026-01-01T00:00:00Z',
                              memory_type: 'rule',
                              content:
                                'Always claim a task before editing files.'
                            },
                            {
                              id: 'mem-fact-2',
                              valid_from: '2026-01-02T00:00:00Z',
                              memory_type: 'fact',
                              content:
                                'The daemon serves MCP on 127.0.0.1:34343.'
                            }
                          ]
                        }))
                      })
                    }
                  ]
                })
              )
              return
            }
            // Healthy pass for guard; snapshot / log / search return ready + unlocked
            if (name === 'neurostrata_get_snapshot') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"status":"ready","preflight_unlocked":true}'
                    }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_append_log') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"status":"ready","preflight_unlocked":true,"logged":true}'
                    }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_search_memory') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"status":"ready","unlocked_preflight":true}'
                    }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_context_plan') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    { type: 'text', text: '{"schema_version":"v1","items":[]}' }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_guard_validate') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"verdict":{"bucket":"Pass"},"rule_ids_triggered":[]}'
                    }
                  ]
                })
              )
              return
            }
            // Unknown tool → error response
            res.writeHead(200, { 'Content-Type': 'application/json' })
            res.end(
              makeMockRpcResponse(id, null, {
                code: -32601,
                message: 'Unknown tool'
              })
            )
            return
          }
          // Unknown method
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.end(
            makeMockRpcResponse(id, null, {
              code: -32601,
              message: 'Unknown method'
            })
          )
        } catch {
          res.writeHead(400)
          res.end()
        }
      })
    })
    server.listen(port, () => {
      const addr = server.address()
      resolve({ server, url: `http://127.0.0.1:${addr.port}/mcp`, counters })
    })
  })
}

// ─── (a) Healthy daemon round-trip + adapter status "ready" / unlocked ───

test('Healthy mock daemon: JSON-RPC 2.0 round-trip and unlocked pre-flight', async () => {
  const { server, url } = await createMockDaemonServer()
  try {
    const client = new NeuroStrataMCPClient({
      endpoint: url,
      token: 'mock-token',
      timeoutMs: 2000
    })

    // Snapshot
    const snapshotText = await client.callTool('neurostrata_get_snapshot', {})
    const snapshot = JSON.parse(snapshotText)
    assert.equal(snapshot.status, 'ready')
    assert.equal(snapshot.preflight_unlocked, true)

    // Append log
    const logText = await client.callTool('neurostrata_append_log', {
      tags: ['test']
    })
    const log = JSON.parse(logText)
    assert.equal(log.status, 'ready')
    assert.equal(log.preflight_unlocked, true)
    assert.equal(log.logged, true)

    // Search memory
    const searchText = await client.callTool('neurostrata_search_memory', {
      query: 'preflight'
    })
    const search = JSON.parse(searchText)
    assert.equal(search.status, 'ready')
    assert.equal(search.unlocked_preflight, true)

    // Adapter status via initialize on a healthy endpoint should report ready
    const ctxHealthy = {
      config: {
        namespace: 'healthy-ns',
        endpoint: url,
        bearerToken: 'mock-token',
        strictMode: false,
        requestTimeoutMs: 500
      },
      tool: { hook: async () => {} }
    }
    await plugin.setup(ctxHealthy)
    const status = adapterStatus()
    assert.equal(
      status.state,
      'ready',
      'adapter should be ready with healthy daemon'
    )
    assert.equal(status.endpoint, url)
  } finally {
    server.close()
  }
})

// ─── (b) Unreachable daemon fail-open fallback (degraded / unavailable) ───

test('Unreachable daemon fail-open fallback keeps degraded endpoint visible', async () => {
  // Intentionally use unreachable endpoint (127.0.0.1:1)
  const ctxUnreachable = {
    config: {
      namespace: 'fail-open',
      endpoint: 'http://127.0.0.1:1/mcp',
      bearerToken: null,
      strictMode: true,
      requestTimeoutMs: 100
    },
    tool: {
      hook: async (name, cb) => {
        // Mutating tool should throw because guard is unreachable
        if (name === 'execute.before') {
          await assert.rejects(
            () =>
              cb({
                tool: 'write',
                input: { path: 'x.txt', content: 'y' },
                sessionID: 's1'
              }),
            /Guard validation unavailable/
          )
        }
      }
    }
  }
  await plugin.setup(ctxUnreachable)
  const status = adapterStatus()
  assert.equal(
    status.endpoint,
    'http://127.0.0.1:1/mcp',
    'degraded endpoint preserved'
  )
  assert.equal(
    status.state,
    'unavailable',
    'adapter should be unavailable when daemon unreachable'
  )
})

// ─── (c) onTurnEnd + fetchContextPlan ───

test('onTurnEnd resolves without throwing', async () => {
  await onTurnEnd({ role: 'user', content: 'TODO: track this work' })
  await onTurnEnd({ role: 'assistant', content: 'no intents here' })
})

test('fetchContextPlan calls neurostrata_context_plan and returns text', async () => {
  const { server, url } = await createMockDaemonServer()
  try {
    const ctx = {
      config: {
        namespace: 'ctx-ns',
        endpoint: url,
        bearerToken: 'mock-token',
        strictMode: false,
        requestTimeoutMs: 500
      },
      tool: { hook: async () => {} }
    }
    await plugin.setup(ctx)
    const text = await fetchContextPlan({
      namespace: 'ctx-ns',
      query: 'foo',
      max_items: 2
    })
    assert.equal(typeof text, 'string')
    assert.ok(text.includes('schema_version') || text.includes('items'))
  } finally {
    server.close()
  }
})

test('fetchContextPlan throws when MCP client not initialized', async () => {
  // Drop the cached client so the module is back to "not initialized".
  resetClientForTesting()
  await assert.rejects(
    () => fetchContextPlan({ namespace: 'ctx-ns' }),
    /NeuroStrata MCP client not initialized/
  )
})

// ─── (d) File-touch prefetch (design §4.5) ───

test('parseFileMemoryHits reads hits and memories arrays', () => {
  const asHits = parseFileMemoryHits(
    JSON.stringify({
      hits: [{ id: 'm1', valid_from: 't0', memory_type: 'rule', content: 'x' }]
    })
  )
  assert.equal(asHits.length, 1)
  assert.equal(asHits[0].id, 'm1')

  const asMemories = parseFileMemoryHits(
    JSON.stringify({
      memories: [
        { id: 'm2', valid_from: 't1', memory_type: 'fact', content: 'y' }
      ]
    })
  )
  assert.equal(asMemories.length, 1)
  assert.equal(asMemories[0].id, 'm2')

  // A hit without an id can never be deduped, so it is never surfaced.
  const noId = parseFileMemoryHits(
    JSON.stringify({
      hits: [
        { valid_from: 't2', content: 'z' },
        { id: 'm3', content: 'w' }
      ]
    })
  )
  assert.equal(noId.length, 1)
  assert.equal(noId[0].id, 'm3')
})

test('prefetchMemoriesForFile: one file_touch call; stateless without a session', async () => {
  const { server, url, counters } = await createMockDaemonServer()
  try {
    await plugin.setup({
      config: {
        namespace: 'prefetch-ns',
        endpoint: url,
        bearerToken: 'mock-token',
        strictMode: false,
        requestTimeoutMs: 500
      },
      tool: { hook: async () => {} }
    })
    counters.memoriesForFile = 0
    const first = await prefetchMemoriesForFile('prefetch-ns', 'src/foo.rs')
    assert.equal(first.length, 2)
    assert.ok(first[0].startsWith('[NeuroStrata rule mem-rule-1'))
    assert.ok(first[1].startsWith('[NeuroStrata fact mem-fact-2'))
    assert.equal(counters.memoriesForFile, 1)
    assert.equal(counters.fileTouchArgs.trigger, 'file_touch')
    assert.deepEqual(counters.fileTouchArgs.files, ['src/foo.rs'])
    assert.equal(counters.fileTouchArgs.session_id, undefined, 'stateless')
    assert.deepEqual(await prefetchMemoriesForFile('prefetch-ns', '   '), [])
    assert.equal(counters.memoriesForFile, 1, 'a blank path sends nothing')
  } finally {
    server.close()
  }
})

test('injectSubagentPrompt prepends context header once and is idempotent', () => {
  const target = { prompt: 'Original prompt text' }
  const namespace = 'test-ns'
  const taskId = 'task-123'

  // First call should inject
  const first = injectSubagentPrompt(target, namespace, taskId)
  assert.equal(first, true, 'first call returns true')
  assert.ok(target.prompt.includes(SUBAGENT_CONTEXT_MARKER))
  assert.ok(
    target.prompt.startsWith(
      `### NeuroStrata Task & Graph Context (AUTO-INJECTED BY NEUROSTRATA PLUGIN)`
    )
  )
  assert.ok(target.prompt.includes(`Namespace: \`${namespace}\``))
  assert.ok(target.prompt.includes(`Active Task ID: \`${taskId}\``))
  assert.ok(target.prompt.endsWith('Original prompt text'))

  // Second call should be idempotent (no double-injection)
  const second = injectSubagentPrompt(target, namespace, taskId)
  assert.equal(second, false, 'second call returns false')
  // Header embeds the marker twice (title line + body reference); assert count
  // stability across repeated injection rather than an exact count of 1.
  const afterFirst = (
    target.prompt.match(/### NeuroStrata Task & Graph Context/g) || []
  ).length
  assert.ok(afterFirst >= 1, 'header injected at least once')
  assert.equal(
    injectSubagentPrompt(target, namespace, taskId),
    false,
    'third call is also a no-op'
  )
  assert.equal(
    (target.prompt.match(/### NeuroStrata Task & Graph Context/g) || []).length,
    afterFirst,
    'idempotent: no additional markers injected'
  )

  // Missing prompt property returns false
  const noPrompt = { other: 'data' }
  assert.equal(injectSubagentPrompt(noPrompt, namespace, taskId), false)

  // null prompt property returns false
  const nullPrompt = { prompt: null }
  assert.equal(injectSubagentPrompt(nullPrompt, namespace, taskId), false)
})

test('buildSubagentContextHeader includes required fields', () => {
  const header = buildSubagentContextHeader('my-ns', 'task-abc')
  assert.ok(header.includes('### NeuroStrata Task & Graph Context'))
  assert.ok(header.includes('AUTO-INJECTED BY NEUROSTRATA PLUGIN'))
  assert.ok(header.includes('Namespace: \`my-ns\`'))
  assert.ok(header.includes('Active Task ID: \`task-abc\`'))
  assert.ok(header.includes('Graph-First Lookup Rule'))
  assert.ok(header.includes('neurostrata_memories_for_file'))
  assert.ok(header.includes('neurostrata_search_memory'))

  // With null taskId
  const headerNull = buildSubagentContextHeader('other-ns', null)
  assert.ok(
    headerNull.includes('Active Task ID: \`unclaimed (claim a task first)\`')
  )
})

// ─── Thin-wrapper regression: opencode adapter is a re-export of core ───

test('opencode thin wrapper re-exports core surface and builds its own plugin', () => {
  const plugin2 = createHarnessPlugin('opencode', 'OpenCode')
  assert.equal(plugin2.id, 'opencode')
  assert.equal(plugin2.name, 'OpenCode')
  assert.equal(typeof plugin2.setup, 'function')
  assert.equal(typeof plugin2.handleHookEvent, 'function')
  assert.equal(typeof plugin2.handleClaudeHookEvent, 'function')
  assert.equal(typeof plugin2.onTurnEnd, 'function')
  assert.equal(typeof plugin2.fetchContextPlan, 'function')

  assert.equal(plugin.id, 'neurostrata')
  assert.equal(plugin.name, 'OpenCode')
  assert.equal(plugin.handleHookEvent, plugin.handleClaudeHookEvent)
})

test('opencode default export handleHookEvent and handleClaudeHookEvent are aliased', async () => {
  // No daemon: a subagent launch has no Golden Rules, so both aliases fail
  // closed instead of shipping the generic header.
  const target = { prompt: 'refactor this file' }
  const out = await plugin.handleHookEvent({
    hook_event_name: 'PreToolUse',
    tool_name: 'subagent',
    tool_input: target
  })
  assert.equal(out.continue, undefined) // #368 F3: no continue on PreToolUse
  assert.equal(out.hookSpecificOutput.permissionDecision, 'deny')
  assert.equal(
    target.prompt.includes('### NeuroStrata Task & Graph Context'),
    false
  )

  const target2 = { prompt: 'refactor this file too' }
  const out2 = await plugin.handleClaudeHookEvent({
    hook_event_name: 'PreToolUse',
    tool_name: 'subagent',
    tool_input: target2
  })
  assert.equal(out2.continue, undefined) // #368 F3: no continue on PreToolUse
  assert.equal(out2.hookSpecificOutput.permissionDecision, 'deny')
  assert.equal(
    target2.prompt.includes('### NeuroStrata Task & Graph Context'),
    false
  )
})

test('OpenCode V2 execute.after mutates event.result.content and registers session.hook context/compaction', async () => {
  const tmpDir = mkdtempSync(join(tmpdir(), 'ns-oc2-v226-'))
  const nsDir = join(tmpDir, '.NeuroStrata')
  mkdirSync(nsDir, { recursive: true })
  writeFileSync(
    join(nsDir, 'active_session.json'),
    JSON.stringify({
      namespace: 'NeuroStrata',
      task_id: 'neurostrata-a1si',
      status: 'in_progress',
      session_id: 'ses_v226',
      updated_at: new Date().toISOString()
    })
  )
  writeFileSync(
    join(nsDir, 'PluginConfig.json'),
    JSON.stringify({
      guardMode: 'warn',
      enableSubagentContextPropagation: true,
      daemonUrl: 'http://127.0.0.1:59999'
    })
  )

  const sessionHooks = new Map()
  const toolHooks = new Map()
  const ctx = {
    location: {
      directory: tmpDir,
      project: { root: tmpDir, canonical: tmpDir }
    },
    session: {
      hook(name, fn) {
        sessionHooks.set(name, fn)
      }
    },
    tool: {
      hook(name, fn) {
        toolHooks.set(name, fn)
      }
    }
  }

  await plugin.initialize(ctx)
  assert.equal(typeof sessionHooks.get('context'), 'function')
  assert.equal(typeof sessionHooks.get('compaction'), 'function')
  assert.equal(typeof toolHooks.get('execute.after'), 'function')

  const afterEvent = {
    name: 'write',
    callID: 'call_1',
    args: { path: 'src/server.rs' },
    status: 'completed',
    result: {
      content: 'TODO: wire task candidate provenance in server.rs',
      output: 'TODO: wire task candidate provenance in server.rs'
    }
  }
  await toolHooks.get('execute.after')(afterEvent)
  assert.match(afterEvent.result.content, /TASK INTENT DETECTED/)
  assert.match(afterEvent.result.output, /TASK INTENT DETECTED/)

  const ctxEvent1 = { sessionID: 'ses_v226', messages: [] }
  await sessionHooks.get('context')(ctxEvent1)
  assert.equal(typeof ctxEvent1.additionalContext, 'string')
  assert.match(ctxEvent1.additionalContext, /neurostrata-a1si/)

  const ctxEvent2 = { sessionID: 'ses_v226', messages: [] }
  await sessionHooks.get('context')(ctxEvent2)
  assert.equal(ctxEvent2.additionalContext, undefined)

  await sessionHooks.get('compaction')({ sessionID: 'ses_v226' })
  const ctxEvent3 = { sessionID: 'ses_v226', messages: [] }
  await sessionHooks.get('context')(ctxEvent3)
  assert.match(ctxEvent3.additionalContext, /neurostrata-a1si/)
})

test('OpenCode V2 execute.after preserves array content[0].text and appends TASK INTENT DETECTED', async () => {
  const tmpDir = mkdtempSync(join(tmpdir(), 'ns-oc2-array-'))
  const nsDir = join(tmpDir, '.NeuroStrata')
  mkdirSync(nsDir, { recursive: true })
  writeFileSync(
    join(nsDir, 'active_session.json'),
    JSON.stringify({
      namespace: 'NeuroStrata',
      task_id: 'neurostrata-a1si',
      status: 'in_progress',
      session_id: 'ses_array',
      updated_at: new Date().toISOString()
    })
  )

  const toolHooks = new Map()
  const ctx = {
    location: {
      directory: tmpDir,
      project: { root: tmpDir, canonical: tmpDir }
    },
    session: {
      hook() {}
    },
    tool: {
      hook(name, fn) {
        toolHooks.set(name, fn)
      }
    }
  }

  await plugin.initialize(ctx)
  assert.equal(typeof toolHooks.get('execute.after'), 'function')

  const afterEvent = {
    name: 'write',
    callID: 'call_array_1',
    args: { path: 'src/server.rs' },
    status: 'completed',
    result: {
      content: [
        { type: 'text', text: 'Read file src/server.rs\nTODO: wire candidate' }
      ],
      output: 'Read file src/server.rs\nTODO: wire candidate'
    }
  }
  await toolHooks.get('execute.after')(afterEvent)
  assert.ok(
    Array.isArray(afterEvent.result.content),
    'result.content stays an array'
  )
  assert.equal(afterEvent.result.content[0].type, 'text', 'text item preserved')
  assert.match(
    afterEvent.result.content[0].text,
    /Read file src\/server\.rs/,
    'original text kept'
  )
  assert.match(
    afterEvent.result.content[0].text,
    /TASK INTENT DETECTED/,
    'nudge appended to text'
  )
  assert.match(
    afterEvent.result.output,
    /TASK INTENT DETECTED/,
    'result.output also mutated'
  )
})

async function registerWorkingSetHooks(root) {
  resetClientForTesting()
  const sessionHooks = new Map()
  const toolHooks = new Map()
  await plugin.initialize({
    location: { directory: root, project: { root, canonical: root } },
    session: { hook: (name, fn) => sessionHooks.set(name, fn) },
    tool: { hook: (name, fn) => toolHooks.set(name, fn) },
    config: {
      namespace: 'gc-opencode',
      endpoint: 'http://127.0.0.1:1/mcp',
      requestTimeoutMs: 50,
      intentDetection: { enabled: false, injectReminder: false }
    }
  })
  return { sessionHooks, toolHooks }
}

function writeOpenCodeWorkingSetParent(
  root,
  goldenRule = 'always claim first'
) {
  writeMarker(root, 'gc-opencode')
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({
      namespace: 'gc-opencode',
      session_id: 'ses-gc',
      task_id: 'task-gc',
      status: 'in_progress',
      golden_rules: [goldenRule]
    })
  )
}

test('working-set GC leaves execute.after text whole, repeats included', async () => {
  const root = canonicalTempDir('ns-opencode-ws-after-')
  try {
    writeOpenCodeWorkingSetParent(root)
    const { sessionHooks, toolHooks } = await registerWorkingSetHooks(root)
    const after = toolHooks.get('execute.after')
    const raw = `HEAD${'x'.repeat(4000)}TAIL`
    const event = {
      name: 'read',
      callID: 'call-gc',
      sessionID: 'ses-gc',
      args: { path: 'src/a.ts' },
      result: { content: raw, output: raw }
    }
    await after(event)
    assert.equal(event.result.content, raw)
    assert.equal(event.result.output, raw)

    const duplicate = {
      ...event,
      result: { content: raw, output: raw }
    }
    await after(duplicate)
    assert.equal(duplicate.result.content, raw)
    assert.equal(duplicate.result.output, raw)

    const image = { type: 'image', url: 'https://example.invalid/image.png' }
    const mixed = {
      name: 'read',
      callID: 'call-mixed',
      sessionID: 'ses-gc',
      args: { path: 'src/mixed.ts' },
      result: { content: [image, { type: 'text', text: 'z'.repeat(4000) }] }
    }
    await after(mixed)
    assert.deepEqual(mixed.result.content, [
      image,
      { type: 'text', text: 'z'.repeat(4000) }
    ])

    const state = JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).working_set
    assert.equal(state.tool_output_digests.length, 1)
    assert.equal(state.tool_output_digests[0].read_count, 1)

    let call = 0
    const readsWhole = async (args, text, sessionID = 'ses-gc') => {
      const result = { content: text, output: text }
      const callID = `call-again-${++call}`
      await after({ name: 'read', callID, sessionID, args, result })
      assert.deepEqual(result, { content: text, output: text }, callID)
    }
    const file = { path: 'src/a.ts' }
    await readsWhole(file, raw)
    await readsWhole(file, raw)
    await readsWhole({ ...file, offset: 100, limit: 41 }, 'lines 100-140')
    await readsWhole(file, `${raw} changed`)
    await readsWhole(file, raw, 'ses-child')
    await sessionHooks.get('compaction')({ sessionID: 'ses-gc' })
    await readsWhole(file, raw)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC upserts mutable context without duplicate additionalContext', async () => {
  const root = canonicalTempDir('ns-opencode-ws-context-')
  try {
    writeOpenCodeWorkingSetParent(root)
    const { sessionHooks } = await registerWorkingSetHooks(root)
    const context = sessionHooks.get('context')
    const stale = `${WORKING_SET_FRAME_OPEN} stale\n${WORKING_SET_FRAME_CLOSE}\n`
    const event = { sessionID: 'ses-gc', context: ['host', stale] }
    await context(event)
    assert.equal(event.context.length, 2)
    assert.equal(event.context[0], 'host')
    assert.match(event.context[1], /task:task-gc/)
    assert.equal(event.additionalContext, undefined)
    const first = event.context[1]

    writeOpenCodeWorkingSetParent(root, 'changed golden rule')
    await context(event)
    assert.equal(event.context.length, 2)
    assert.notEqual(event.context[1], first)
    assert.equal(
      event.context.filter((value) =>
        String(value).includes(WORKING_SET_FRAME_OPEN)
      ).length,
      1
    )
    assert.equal(event.additionalContext, undefined)

    writeOpenCodeWorkingSetParent(root, 'changed again')
    const appendOnly = { sessionID: 'ses-gc', additionalContext: first }
    await context(appendOnly)
    assert.equal(
      appendOnly.additionalContext.split(WORKING_SET_FRAME_OPEN).length - 1,
      1
    )
    assert.match(appendOnly.additionalContext, /changed again/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// ── PR #400: event-specific hook failure replies ────────────────────────
test('hook runner replies in the shape of the failing event (#400)', async () => {
  const { spawnSync } = await import('node:child_process')
  const { mkdirSync, rmSync } = await import('node:fs')
  const { dirname } = await import('node:path')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const base = mkdtempSync(join(tmpdir(), 'ns-400-oc-runner-'))
  try {
    const config = join(base, '.opencode', 'neurostrata-plugin.json')
    mkdirSync(dirname(config), { recursive: true })
    writeFileSync(config, '{ broken json')
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.CLAUDE_PROJECT_DIR
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = (event) =>
      spawnSync(process.execPath, [runner], {
        input: JSON.stringify(event),
        cwd: base,
        env,
        encoding: 'utf8',
        timeout: 30000
      })
    const stop = run({
      hook_event_name: 'Stop',
      cwd: base,
      session_id: 'failing'
    })
    assert.equal(
      stop.status,
      2,
      `Stop must exit 2; stderr=${stop.stderr.slice(0, 200)}`
    )
    assert.equal(stop.stdout.trim(), '{}')
    const pre = run({
      hook_event_name: 'PreToolUse',
      cwd: base,
      tool_name: 'Write',
      tool_input: {}
    })
    assert.equal(pre.status, 0)
    const reply = JSON.parse(pre.stdout)
    assert.equal(reply.hookSpecificOutput.hookEventName, 'PreToolUse')
    assert.equal(reply.hookSpecificOutput.permissionDecision, 'deny')
    // An event without a permission decision answers {}, whether the bundle
    // lacks its handler or the hook failed.
    for (const name of [
      'SessionStart',
      'SessionEnd',
      'PreCompact',
      'PostToolUse'
    ]) {
      const quiet = run({
        hook_event_name: name,
        cwd: base,
        session_id: 'failing'
      })
      assert.equal(quiet.status, 0, name)
      assert.deepEqual(JSON.parse(quiet.stdout), {}, name)
    }
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

test('hook runner injects the working-set context at SessionStart', async () => {
  const { spawnSync } = await import('node:child_process')
  const { mkdirSync, rmSync } = await import('node:fs')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const root = canonicalTempDir('ns-oc-cli-start-')
  try {
    writeMarker(root, 'gc-opencode')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'gc-opencode',
        session_id: 'ses-oc-cli',
        task_id: 'task-oc-cli',
        status: 'in_progress',
        golden_rules: ['cli golden rule']
      })
    )
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = spawnSync(process.execPath, [runner], {
      input: JSON.stringify({
        hook_event_name: 'SessionStart',
        session_id: 'ses-oc-cli',
        cwd: root
      }),
      cwd: root,
      env,
      encoding: 'utf8',
      timeout: 30000
    })
    assert.equal(run.status, 0, run.stderr)
    const reply = JSON.parse(run.stdout)
    assert.equal(reply.hookSpecificOutput.hookEventName, 'SessionStart')
    assert.match(reply.hookSpecificOutput.additionalContext, /cli golden rule/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('hook runner sends Golden Rules once per session start, not on every tool call', async () => {
  const { spawnSync } = await import('node:child_process')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const root = canonicalTempDir('ns-oc-gr-once-')
  try {
    writeOpenCodeWorkingSetParent(root, 'claim before editing')
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = (event) => {
      const r = spawnSync(process.execPath, [runner], {
        input: JSON.stringify({ session_id: 'ses-gc', cwd: root, ...event }),
        cwd: root,
        env,
        encoding: 'utf8',
        timeout: 30000
      })
      assert.equal(r.status, 0, r.stderr)
      return JSON.parse(r.stdout).hookSpecificOutput?.additionalContext ?? ''
    }
    const start = () => run({ hook_event_name: 'SessionStart' })
    const touch = (id, file) =>
      run({
        hook_event_name: 'PostToolUse',
        tool_name: 'Read',
        tool_use_id: id,
        tool_input: { file_path: file },
        tool_response: 'ok'
      })
    assert.match(start(), /claim before editing/)
    assert.ok(!touch('t1', 'src/a.ts').includes('claim before editing'))
    assert.ok(!touch('t2', 'src/b.ts').includes('claim before editing'))
    assert.match(start(), /claim before editing/)
    writeOpenCodeWorkingSetParent(root, 'changed opencode rule')
    assert.match(touch('t3', 'src/c.ts'), /changed opencode rule/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('a subagent PostToolUse does not consume the parent working-set frame', async () => {
  const { spawnSync } = await import('node:child_process')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const root = canonicalTempDir('ns-oc-subagent-mark-')
  try {
    writeOpenCodeWorkingSetParent(root, 'claim before editing')
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = (event) => {
      const r = spawnSync(process.execPath, [runner], {
        input: JSON.stringify({ session_id: 'ses-gc', cwd: root, ...event }),
        cwd: root,
        env,
        encoding: 'utf8',
        timeout: 30000
      })
      assert.equal(r.status, 0, r.stderr)
      return JSON.parse(r.stdout).hookSpecificOutput?.additionalContext ?? ''
    }
    run({ hook_event_name: 'SessionStart' })
    // A subagent shares the parent's session file. Its tool cycle must forward
    // the subagent flag, or it records the frame as injected and the parent's
    // next call is silenced although only the child ever saw the frame.
    run({
      hook_event_name: 'PostToolUse',
      tool_name: 'Read',
      tool_use_id: 'sub-1',
      tool_input: { file_path: 'src/sub.ts' },
      tool_response: 'ok',
      agent_id: 'agent-1'
    })
    const parent = run({
      hook_event_name: 'PostToolUse',
      tool_name: 'Bash',
      tool_use_id: 'parent-1',
      tool_input: { command: 'true' },
      tool_response: 'ok'
    })
    assert.match(parent, /src\/sub\.ts/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('hook runner rotates the deferred Golden Rules window on PostToolUse', async () => {
  const { spawnSync } = await import('node:child_process')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const root = canonicalTempDir('ns-oc-cli-tool-')
  try {
    writeMarker(root, 'gc-opencode')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    const projectId = __workingSetTest.projectId(root)
    const mkRule = (i) => {
      const id = `rule:deferred-${i}-${'x'.repeat(900)}`
      const summary = 's'.repeat(512)
      const expand = 'neurostrata_get_snapshot'
      const node = {
        id,
        kind: 'golden_rule',
        label: `r${i}`,
        summary,
        governing_ids: [],
        byte_cost: 0,
        last_touched_turn: 0,
        expand_tool: expand
      }
      node.byte_cost = Buffer.byteLength(
        `[Root] ${id} | ${summary} | expand:${expand}\n`
      )
      return node
    }
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'gc-opencode',
        session_id: 'ses-oc-cli',
        task_id: 'task-oc-cli',
        status: 'in_progress',
        working_set: {
          version: 1,
          project_id: projectId,
          namespace: 'gc-opencode',
          session_id: 'ses-oc-cli',
          epoch: 0,
          turn_seq: 0,
          rule_window_seq: 0,
          active_turn_id: null,
          recent_event_ids: [],
          max_frame_bytes: 4096,
          max_idle_turns: 3,
          used_frame_bytes: 0,
          frame_fingerprint: '0'.repeat(64),
          last_injected_fingerprint: '0'.repeat(64),
          roots: Array.from({ length: 5 }, (_, i) => mkRule(i)),
          young_gen: [],
          evicted_stubs: [],
          edges: [],
          tool_output_stubs: [],
          tool_output_digests: []
        }
      })
    )
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = (toolUseId) => {
      const call = spawnSync(process.execPath, [runner], {
        input: JSON.stringify({
          hook_event_name: 'PostToolUse',
          session_id: 'ses-oc-cli',
          cwd: root,
          tool_name: 'Bash',
          tool_input: { command: 'true' },
          tool_response: 'ok\n',
          tool_use_id: toolUseId
        }),
        cwd: root,
        env,
        encoding: 'utf8',
        timeout: 30000
      })
      assert.equal(call.status, 0, call.stderr)
      return JSON.parse(call.stdout).hookSpecificOutput.additionalContext
    }
    const first = run('call-1')
    const second = run('call-2')
    assert.match(first, /\[NeuroStrata Golden Rule Manifest\]/)
    assert.match(second, /\[NeuroStrata Golden Rule Manifest\]/)
    const deferred = (frame) =>
      frame.split('\n').find((line) => line.startsWith('  - rule:'))
    assert.notEqual(
      deferred(first),
      deferred(second),
      'consecutive tool calls must show the next deferred rule'
    )
    const saved = JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    )
    assert.equal(saved.working_set.rule_window_seq, 2)
    assert.equal(saved.working_set.turn_seq, 0)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

// ── Task 5: OpenCode V2 3-tier projection, prompt activation, compaction ──
test('OpenCode V2 context projects tier 0 into system and tier 2 into message tail', async () => {
  const root = canonicalTempDir('ns-opencode-v2-tier-')
  try {
    writeMarker(root, 'gc-opencode-v2')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'gc-opencode-v2',
        session_id: 'ses-v2-tier',
        task_id: 'task-v2-tier',
        status: 'in_progress',
        golden_rules: ['always claim first']
      })
    )
    resetClientForTesting()
    const sessionHooks = new Map()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        namespace: 'gc-opencode-v2',
        endpoint: 'http://127.0.0.1:1/mcp',
        requestTimeoutMs: 50,
        intentDetection: { enabled: false, injectReminder: false }
      }
    })
    assert.equal(typeof sessionHooks.get('prompt'), 'function')

    const event = {
      sessionID: 'ses-v2-tier',
      system: [],
      messages: [{ role: 'user', content: 'hello' }]
    }
    await sessionHooks.get('context')(event)
    assert.equal(event.system.length, 1)
    assert.match(
      event.system[0].text,
      /\[NeuroStrata Golden Rules — IMMORTAL PREFIX\]/
    )
    assert.ok(!/Turn:/u.test(event.system[0].text))
    assert.ok(!/Epoch:/u.test(event.system[0].text))
    assert.equal(event.messages[0].content, 'hello')
    assert.equal(event.messages.length, 2)
    assert.match(event.messages[1].content, /\[NeuroStrata Active Context\]/)
    assert.match(event.messages[1].content, /task-v2-tier/)
    assert.equal(event.additionalContext, undefined)

    await sessionHooks.get('prompt')({
      sessionID: 'ses-v2-tier',
      prompt: 'inspect file:src/a.ts'
    })

    const compaction = { sessionID: 'ses-v2-tier' }
    await sessionHooks.get('compaction')(compaction)
    assert.equal(typeof compaction.result.summary, 'string')
    assert.match(compaction.result.summary, /always claim first/)
    assert.match(compaction.result.summary, /task-v2-tier/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('OpenCode host lookup maps a child that started before the stream', async () => {
  const root = canonicalTempDir('ns-opencode-host-parent-')
  try {
    writeMarker(root, 'gc-opencode-host-parent')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    const path = join(root, '.NeuroStrata', 'active_session.json')
    writeFileSync(
      path,
      JSON.stringify({
        namespace: 'HostLookupNs',
        session_id: 'ses-parent',
        task_id: 'task-parent',
        status: 'in_progress',
        golden_rules: ['always claim first']
      })
    )
    resetClientForTesting()
    const asked = []
    const sessionHooks = new Map()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: {
        hook: (name, fn) => sessionHooks.set(name, fn),
        get: async ({ sessionID }) => {
          asked.push(sessionID)
          return sessionID === 'ses-child'
            ? { id: sessionID, parentID: 'ses-parent' }
            : { id: sessionID }
        }
      },
      tool: { hook() {} },
      config: {
        namespace: 'HostLookupNs',
        endpoint: 'http://127.0.0.1:1/mcp',
        requestTimeoutMs: 50,
        intentDetection: { enabled: false, injectReminder: false }
      }
    })
    const event = {
      sessionID: 'ses-child',
      system: [],
      messages: [{ role: 'user', content: 'hello' }]
    }
    await sessionHooks.get('context')(event)
    const saved = JSON.parse(readFileSync(path, 'utf8'))
    assert.equal(saved.session_parents['ses-child'], 'ses-parent')
    assert.equal(saved.working_set, undefined)
    assert.equal(saved.child_working_sets['ses-child'].session_id, 'ses-child')
    assert.ok(asked.includes('ses-child'), asked.join(','))
    assert.ok(asked.includes('ses-parent'), asked.join(','))
    assert.match(event.system[0].text, /always claim first/)
    assert.match(event.messages[1].content, /task-parent/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// ── Session lifecycle reports (session ownership plan 4) ────────────────
async function lifecycleDaemon() {
  const reports = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      if (req.url === '/session/event') reports.push(JSON.parse(body))
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        req.url === '/session/event'
          ? JSON.stringify({ ok: true, did: [], skipped: null })
          : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  return {
    reports,
    endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
    close: () => server.close()
  }
}

/** An event stream like OpenCode's `ctx.event.subscribe()`: an async
 *  iterable that yields the given events, then ends. */
function stream(events) {
  return {
    async *[Symbol.asyncIterator]() {
      for (const e of events) yield e
    }
  }
}

async function settle(reports, count) {
  for (let i = 0; i < 100 && reports.length < count; i++)
    await new Promise((r) => setTimeout(r, 20))
}

test('opencode subscribes in initialize and maps end and compaction', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-lifecycle-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            {
              type: 'session.created',
              location: here,
              data: { sessionID: 'ses_a', location: here }
            },
            // Another folder's session and a subagent's child are not ours.
            {
              type: 'session.created',
              data: { sessionID: 'ses_x', location: { directory: tmpdir() } }
            },
            {
              type: 'session.created',
              data: { sessionID: 'ses_c', parentID: 'ses_a', location: here }
            },
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_a', reason: 'manual', location: here }
            },
            { type: 'session.deleted', data: { sessionID: 'ses_x' } },
            { type: 'session.deleted', data: { sessionID: 'ses_a' } }
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.reason]),
      [
        ['start', 'ses_a', undefined],
        ['compact', 'ses_a', 'manual'],
        ['end', 'ses_a', 'deleted']
      ]
    )
    assert.ok(daemon.reports.every((r) => r.folder === root))
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: the first context of a session waits for its start report', async () => {
  // The daemon rewrites the session file's Golden Rules while it takes a
  // start, so the first context must not be built before that answer.
  let answered = false
  const starts = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const reply = () => {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          req.url === '/session/event'
            ? JSON.stringify({ ok: true, did: [], skipped: null })
            : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
        )
      }
      if (req.url !== '/session/event') return reply()
      starts.push(JSON.parse(body))
      setTimeout(() => {
        answered = true
        reply()
      }, 300)
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-start-wait-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    const hooks = {}
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: { hook: (name, fn) => (hooks[name] = fn) },
      event: {
        subscribe: () =>
          stream([
            {
              type: 'session.created',
              location: here,
              data: { sessionID: 'ses_w', location: here }
            }
          ])
      }
    })
    for (let i = 0; i < 100 && starts.length === 0; i++)
      await new Promise((r) => setTimeout(r, 10))
    assert.equal(typeof hooks.context, 'function')
    assert.deepEqual(
      starts.map((r) => [r.kind, r.session_id]),
      [['start', 'ses_w']],
      'the stream sent the start before the first context'
    )
    assert.equal(answered, false, 'the report is still in flight')
    await hooks.context({ sessionID: 'ses_w', system: [], messages: [] })
    assert.equal(answered, true, 'the context waited for the start report')
    // Once answered, later contexts do not wait again.
    const t0 = Date.now()
    await hooks.context({ sessionID: 'ses_w', system: [], messages: [] })
    assert.ok(Date.now() - t0 < 250)
    // The stream's start is the only one: the context does not send another.
    assert.deepEqual(
      starts.map((r) => [r.kind, r.session_id]),
      [['start', 'ses_w']]
    )
  } finally {
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: without session.created, the first context reports the start', async () => {
  // OpenCode 2.6 sends no session.created: the first context reports the
  // session's start itself and waits for it; a later context sends nothing.
  const starts = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const reply = () => {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          req.url === '/session/event'
            ? JSON.stringify({ ok: true, did: [], skipped: null })
            : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
        )
      }
      if (req.url !== '/session/event') return reply()
      setTimeout(() => {
        starts.push(JSON.parse(body))
        reply()
      }, 200)
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-start-from-context-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const hooks = {}
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: { hook: (name, fn) => (hooks[name] = fn) },
      event: { subscribe: () => stream([]) }
    })
    await hooks.context({ sessionID: 'ses_n', system: [], messages: [] })
    assert.deepEqual(
      starts.map((r) => [r.kind, r.session_id, r.folder]),
      [['start', 'ses_n', root]],
      'the first context reported the start and waited for its answer'
    )
    await hooks.context({ sessionID: 'ses_n', system: [], messages: [] })
    await new Promise((r) => setTimeout(r, 300))
    assert.equal(starts.length, 1, 'a later context sends no second start')
  } finally {
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

/** A daemon that records each session report and answers it after
 *  `delayMs` (a number, or a function of the report's kind); a start's reply
 *  names one handoff note. */
async function recordingDaemon(delayMs, onReport = () => {}) {
  const delayFor = (report) =>
    typeof delayMs === 'function' ? delayMs(report.kind, report) : delayMs
  const reports = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      if (req.url !== '/session/event') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
        )
        return
      }
      const report = JSON.parse(body)
      reports.push(report)
      onReport(report)
      setTimeout(() => {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            ok: true,
            did: [],
            skipped: null,
            handoffs:
              report.kind === 'start'
                ? [{ task_id: 'task-h', note: 'stale start note' }]
                : []
          })
        )
      }, delayFor(report))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  return {
    reports,
    endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
    close: () => server.close()
  }
}

test('opencode: a subagent session found by the host lookup reports no start', async () => {
  // OpenCode 2.6 sends no session.created, so a child's parent is known only
  // from the host's session lookup; it must answer before any start goes out.
  const daemon = await recordingDaemon(10)
  const root = canonicalTempDir('ns-opencode-child-lookup-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const hooks = {}
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: {
        hook: (name, fn) => (hooks[name] = fn),
        get: async ({ sessionID }) =>
          sessionID === 'ses_kid'
            ? { id: sessionID, parentID: 'ses_top' }
            : { id: sessionID }
      },
      event: { subscribe: () => stream([]) }
    })
    await hooks.context({ sessionID: 'ses_kid', system: [], messages: [] })
    await new Promise((r) => setTimeout(r, 50))
    assert.deepEqual(daemon.reports, [], 'the child reported no start')
    await hooks.context({ sessionID: 'ses_top', system: [], messages: [] })
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [['start', 'ses_top']]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a subagent session with a recorded parent reports no start', async () => {
  // No host lookup and no session.created: the parent an earlier load kept
  // in the session file still marks the session as a child.
  const daemon = await recordingDaemon(10)
  const root = canonicalTempDir('ns-opencode-child-kept-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({ session_parents: { ses_kid: 'ses_top' } })
  )
  try {
    const hooks = {}
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: { hook: (name, fn) => (hooks[name] = fn) },
      event: { subscribe: () => stream([]) }
    })
    await hooks.context({ sessionID: 'ses_kid', system: [], messages: [] })
    await new Promise((r) => setTimeout(r, 50))
    assert.deepEqual(daemon.reports, [], 'the child reported no start')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a compaction that comes while the first context start is out is sent after it', async () => {
  // The first context's start and the stream's reports share one order, so
  // the start's late answer cannot bring back handoffs the end cleared.
  // The start is answered slowly and the compaction at once, so sent side by
  // side the compaction would be answered first.
  const daemon = await recordingDaemon((kind) => (kind === 'start' ? 300 : 5))
  const root = canonicalTempDir('ns-opencode-start-then-end-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let release
  const released = new Promise((r) => (release = r))
  try {
    const here = { directory: root }
    const hooks = {}
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: { hook: (name, fn) => (hooks[name] = fn) },
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            await released
            yield {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_n', location: here }
            }
          }
        })
      }
    })
    const first = hooks.context({
      sessionID: 'ses_n',
      system: [],
      messages: []
    })
    await new Promise((r) => setTimeout(r, 30))
    release()
    await first
    await settle(daemon.reports, 2)
    await new Promise((r) => setTimeout(r, 300))
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [
        ['start', 'ses_n'],
        ['compact', 'ses_n']
      ]
    )
    const later = { sessionID: 'ses_n', system: [], messages: [] }
    await hooks.context(later)
    assert.ok(
      !JSON.stringify(later.system).includes('stale start note'),
      'the compaction cleared the start handoffs'
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

/** The plugin set up against `daemon` in a fresh folder; `extra` adds to
 *  the host context (`session`, `event`). */
async function setupOpenCode(daemon, prefix, extra = {}) {
  const root = canonicalTempDir(prefix)
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const hooks = {}
  const { session = {}, ...rest } = extra
  await plugin.setup({
    directory: root,
    config: {
      endpoint: daemon.endpoint,
      namespace: 'LifecycleNs',
      bearerToken: 't'
    },
    session: { hook: (name, fn) => (hooks[name] = fn), ...session },
    ...rest
  })
  return { root, hooks }
}

const ctxFor = (sessionID) => ({ sessionID, system: [], messages: [] })

test('opencode: without an event stream, a compaction clears the start handoffs', async () => {
  const daemon = await recordingDaemon(10)
  const { root, hooks } = await setupOpenCode(daemon, 'ns-opencode-nostream-')
  try {
    const first = ctxFor('ses_q')
    await hooks.context(first)
    assert.ok(JSON.stringify(first.system).includes('stale start note'))
    await hooks.compaction({ sessionID: 'ses_q' })
    const later = ctxFor('ses_q')
    await hooks.context(later)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [
        ['start', 'ses_q'],
        ['compact', 'ses_q']
      ]
    )
    assert.ok(!JSON.stringify(later.system).includes('stale start note'))
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a session created again after its deletion reports a start again', async () => {
  const daemon = await recordingDaemon(5)
  const root = canonicalTempDir('ns-opencode-recreated-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    const created = {
      type: 'session.created',
      location: here,
      data: { sessionID: 'ses_r', location: here }
    }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: { hook() {} },
      event: {
        subscribe: () =>
          stream([
            created,
            {
              type: 'session.deleted',
              data: { sessionID: 'ses_r', location: here }
            },
            created
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [
        ['start', 'ses_r'],
        ['end', 'ses_r'],
        ['start', 'ses_r']
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a failed parent lookup is asked again before the start', async () => {
  const daemon = await recordingDaemon(5)
  let asked = 0
  const { root, hooks } = await setupOpenCode(daemon, 'ns-opencode-retry-', {
    session: {
      get: async ({ sessionID }) => {
        asked++
        if (asked === 1) throw new Error('host busy')
        return { id: sessionID }
      }
    },
    event: { subscribe: () => stream([]) }
  })
  try {
    await hooks.context(ctxFor('ses_t'))
    assert.deepEqual(daemon.reports, [], 'no start while the host cannot say')
    await hooks.context(ctxFor('ses_t'))
    await hooks.context(ctxFor('ses_t'))
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [['start', 'ses_t']]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a parent lookup that never answers does not hold the first context', async () => {
  const daemon = await recordingDaemon(5)
  const { root, hooks } = await setupOpenCode(daemon, 'ns-opencode-hung-', {
    session: { get: () => new Promise(() => {}) },
    event: { subscribe: () => stream([]) }
  })
  try {
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'LifecycleNs',
        golden_rules: ['[rule] r1: Run the parser tests before a push.']
      })
    )
    const t0 = Date.now()
    await hooks.context(ctxFor('ses_h'))
    assert.ok(Date.now() - t0 < 2500, 'the context went on without the host')
    for (let i = 0; i < 3; i++) {
      const t = Date.now()
      await hooks.context(ctxFor('ses_h'))
      assert.ok(Date.now() - t < 500, 'a later context does not wait again')
    }
    assert.deepEqual(daemon.reports, [], 'an unplaced session reports no start')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a session the stream placed in another folder reports no start from its context', async () => {
  const daemon = await recordingDaemon(5)
  const other = canonicalTempDir('ns-opencode-other-')
  const { root, hooks } = await setupOpenCode(daemon, 'ns-opencode-away-', {
    event: {
      subscribe: () =>
        stream([
          {
            type: 'session.created',
            data: { sessionID: 'ses_o', location: { directory: other } }
          }
        ])
    }
  })
  try {
    await new Promise((r) => setTimeout(r, 30))
    await hooks.context(ctxFor('ses_o'))
    await new Promise((r) => setTimeout(r, 30))
    assert.deepEqual(daemon.reports, [])
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
    rmSync(other, { recursive: true, force: true })
  }
})

test('opencode: a first context places a session the stream had not, so its end is reported', async () => {
  const daemon = await recordingDaemon(5)
  let release
  const released = new Promise((r) => (release = r))
  const { root, hooks } = await setupOpenCode(daemon, 'ns-opencode-placed-', {
    event: {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          // A location-less compaction before the session's first context.
          yield {
            type: 'session.compaction.ended',
            data: { sessionID: 'ses_p' }
          }
          await released
          yield { type: 'session.deleted', data: { sessionID: 'ses_p' } }
        }
      })
    }
  })
  try {
    await settle(daemon.reports, 1)
    await hooks.context(ctxFor('ses_p'))
    release()
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.recall_only]),
      [
        ['compact', 'ses_p', true],
        ['start', 'ses_p', undefined],
        ['end', 'ses_p', undefined]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

for (const [label, answer] of [
  ['no answer', null],
  ['an error', { error: { message: 'not found' } }],
  ['another session', { id: 'ses_other' }],
  ['an empty object', {}],
  ['a null data field', { data: null }]
]) {
  test(`opencode: a host lookup that returns ${label} starts nothing`, async () => {
    const daemon = await recordingDaemon(5)
    const { root, hooks } = await setupOpenCode(
      daemon,
      'ns-opencode-bad-answer-',
      {
        session: { get: async () => answer },
        event: { subscribe: () => stream([]) }
      }
    )
    try {
      await hooks.context(ctxFor('ses_b'))
      await new Promise((r) => setTimeout(r, 30))
      assert.deepEqual(daemon.reports, [])
    } finally {
      daemon.close()
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
    }
  })
}

test('opencode: a parent whose lookup fails is not taken as a root', async () => {
  const daemon = await recordingDaemon(5)
  const { root, hooks } = await setupOpenCode(
    daemon,
    'ns-opencode-bad-parent-',
    {
      session: {
        get: async ({ sessionID }) =>
          sessionID === 'ses_kid2'
            ? { id: sessionID, parentID: 'ses_par2' }
            : { error: { message: 'not found' } }
      },
      event: { subscribe: () => stream([]) }
    }
  )
  try {
    await hooks.context(ctxFor('ses_kid2'))
    await hooks.context(ctxFor('ses_par2'))
    await new Promise((r) => setTimeout(r, 30))
    assert.deepEqual(daemon.reports, [], 'neither the child nor the parent')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a location-less creation keeps the root the host confirmed', async () => {
  const daemon = await recordingDaemon(5)
  let release
  const released = new Promise((r) => (release = r))
  let delivered
  const deliveredP = new Promise((r) => (delivered = r))
  let hostDown = false
  const { root, hooks } = await setupOpenCode(
    daemon,
    'ns-opencode-keep-root-',
    {
      session: {
        get: async ({ sessionID }) => {
          if (hostDown) throw new Error('host gone')
          return { id: sessionID }
        }
      },
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            await released
            yield { type: 'session.created', data: { sessionID: 'ses_kr' } }
            delivered()
            await new Promise(() => {})
          }
        })
      }
    }
  )
  try {
    const path = join(root, '.NeuroStrata', 'active_session.json')
    writeFileSync(
      path,
      JSON.stringify({
        namespace: 'LifecycleNs',
        golden_rules: ['[rule] r1: Run the parser tests before a push.']
      })
    )
    await hooks.context(ctxFor('ses_kr'))
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [['start', 'ses_kr']]
    )
    release()
    await deliveredP
    await new Promise((r) => setTimeout(r, 30))
    hostDown = true
    await hooks.context({
      sessionID: 'ses_kr',
      system: [],
      messages: [{ role: 'user', content: 'next turn' }]
    })
    const saved = JSON.parse(readFileSync(path, 'utf8'))
    assert.equal(saved.working_set?.session_id, 'ses_kr')
    assert.equal(saved.child_working_sets?.ses_kr, undefined)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a deleted session that is created again gets a fresh host lookup', async () => {
  const daemon = await recordingDaemon(5)
  let release
  const released = new Promise((r) => (release = r))
  let delivered
  const deliveredP = new Promise((r) => (delivered = r))
  let asked = 0
  const { root, hooks } = await setupOpenCode(daemon, 'ns-opencode-relookup-', {
    session: {
      get: ({ sessionID }) => {
        asked++
        return asked === 1
          ? new Promise(() => {})
          : Promise.resolve({ id: sessionID })
      }
    },
    event: {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          await released
          yield { type: 'session.deleted', data: { sessionID: 'ses_rl' } }
          yield { type: 'session.created', data: { sessionID: 'ses_rl' } }
          delivered()
          await new Promise(() => {})
        }
      })
    }
  })
  try {
    await hooks.context(ctxFor('ses_rl'))
    assert.equal(asked, 1)
    release()
    await deliveredP
    await new Promise((r) => setTimeout(r, 30))
    await hooks.context(ctxFor('ses_rl'))
    assert.equal(asked, 2, 'the re-created session is asked about again')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a host lookup that answers under data places the session', async () => {
  const daemon = await recordingDaemon(5)
  const { root, hooks } = await setupOpenCode(
    daemon,
    'ns-opencode-data-answer-',
    {
      session: {
        get: async ({ sessionID }) =>
          sessionID === 'ses_kid'
            ? { data: { id: sessionID, parentID: 'ses_top' } }
            : { data: { id: sessionID } }
      },
      event: { subscribe: () => stream([]) }
    }
  )
  try {
    await hooks.context(ctxFor('ses_kid'))
    await hooks.context(ctxFor('ses_top'))
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [['start', 'ses_top']]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a later creation event with no location keeps a started session placed', async () => {
  const daemon = await recordingDaemon(5)
  let release
  const released = new Promise((r) => (release = r))
  const { root, hooks } = await setupOpenCode(
    daemon,
    'ns-opencode-late-created-',
    {
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            await released
            yield { type: 'session.created', data: { sessionID: 'ses_l' } }
            yield { type: 'session.deleted', data: { sessionID: 'ses_l' } }
          }
        })
      }
    }
  )
  try {
    await hooks.context(ctxFor('ses_l'))
    release()
    await settle(daemon.reports, 2)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [
        ['start', 'ses_l'],
        ['end', 'ses_l']
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: the first model call after a correction carries the new rule, not the old', async () => {
  // The daemon rewrites the session file's Golden Rules while it takes the
  // start; the first context is built from the rewritten file.
  const oldRule = '[rule] r1: Run the parser tests before a push.'
  const newRule = '[rule] r2: Run the parser and store tests before a push.'
  let folder = ''
  const daemon = await recordingDaemon(150, (report) => {
    if (report.kind !== 'start') return
    writeFileSync(
      join(folder, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({ namespace: 'LifecycleNs', golden_rules: [newRule] })
    )
  })
  const { root, hooks } = await setupOpenCode(
    daemon,
    'ns-opencode-corrected-',
    {
      event: { subscribe: () => stream([]) }
    }
  )
  folder = root
  try {
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({ namespace: 'LifecycleNs', golden_rules: [oldRule] })
    )
    const first = ctxFor('ses_c')
    await hooks.context(first)
    const seen = JSON.stringify(first.system)
    assert.ok(seen.includes('Run the parser and store tests'), seen)
    assert.ok(!seen.includes('Run the parser tests before'), seen)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode /new reports a start that replaces nothing', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-new-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            {
              type: 'session.created',
              data: { sessionID: 'ses_a', location: here }
            },
            {
              type: 'session.created',
              data: { sessionID: 'ses_b', location: here }
            }
          ])
      }
    })
    await settle(daemon.reports, 2)
    assert.equal(daemon.reports.length, 2)
    for (const r of daemon.reports) {
      assert.equal(r.kind, 'start')
      assert.equal(r.replaces, undefined)
    }
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('an opencode session sees the handoffs its start reply names', async () => {
  const note = 'handoff (end, 2026-12-08T10:00:00Z): status in_progress.'
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      // Like the daemon, each start's reply names that session's handoffs
      // only: ses_o's first context reports its own start and gets none.
      const report = req.url === '/session/event' ? JSON.parse(body) : {}
      const start = report.kind === 'start' && report.session_id === 'ses_h'
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        req.url === '/session/event'
          ? JSON.stringify({
              ok: true,
              did: [],
              skipped: null,
              handoffs: start ? [{ task_id: 'task-h', note }] : []
            })
          : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const endpoint = `http://127.0.0.1:${server.address().port}/mcp`
  const root = canonicalTempDir('ns-opencode-handoffs-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    const sessionHooks = new Map()
    let started = false
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: { endpoint, namespace: 'LifecycleNs', bearerToken: 't' },
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            yield {
              type: 'session.created',
              data: { sessionID: 'ses_h', location: here }
            }
            started = true
          }
        })
      }
    })
    // The watcher does not wait on a report, so the handoffs land once the
    // start's answer is in, after the stream moved on.
    let system = '[]'
    for (let i = 0; i < 100; i++) {
      const event = { sessionID: 'ses_h', system: [], messages: [] }
      await sessionHooks.get('context')(event)
      system = JSON.stringify(event.system)
      if (started && system.includes('task-h')) break
      await new Promise((r) => setTimeout(r, 20))
    }
    assert.match(system, /\[NeuroStrata Handoffs\]/)
    assert.ok(system.includes('task-h') && system.includes(note), system)
    // Another session's context carries none of them.
    const other = { sessionID: 'ses_o', system: [], messages: [] }
    await sessionHooks.get('context')(other)
    assert.ok(!JSON.stringify(other.system).includes('task-h'))
  } finally {
    server.closeAllConnections?.()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode reports compaction and deletion of a session it did not see start', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-resumed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        // A session resumed after the plugin subscribed: no session.created.
        subscribe: () =>
          stream([
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_r', reason: 'auto', location: here }
            },
            // Another folder's session is still not ours: only its recall
            // epoch starts over.
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_x', location: { directory: tmpdir() } }
            },
            { type: 'session.deleted', data: { sessionID: 'ses_r' } }
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [
        r.kind,
        r.session_id,
        r.reason,
        r.recall_only
      ]),
      [
        ['compact', 'ses_r', 'auto', undefined],
        ['compact', 'ses_x', undefined, true],
        ['end', 'ses_r', 'deleted', undefined]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// P2-15: a location-less compaction/deletion for a session never seen in
// this folder is not reported under it (compaction still resets its
// recall epoch); a session seen here keeps reporting location-less ends.
test('opencode location-less ends for never-seen sessions stay unreported here', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-lifecycle-unseen-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            { type: 'session.deleted', data: { sessionID: 'ses_stranger' } },
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_stranger', reason: 'auto' }
            },
            {
              type: 'session.created',
              location: here,
              data: { sessionID: 'ses_ours', location: here }
            },
            { type: 'session.deleted', data: { sessionID: 'ses_ours' } }
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.recall_only]),
      [
        ['compact', 'ses_stranger', true],
        ['start', 'ses_ours', undefined],
        ['end', 'ses_ours', undefined]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test("an OpenCode subagent's task calls carry its top session as session_id and its own id as agent_id", async () => {
  const calls = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const rpc = body ? JSON.parse(body) : {}
      if (rpc.method === 'tools/call') calls.push(rpc.params)
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        req.url === '/session/event'
          ? JSON.stringify({ ok: true, did: [], skipped: null })
          : JSON.stringify({
              jsonrpc: '2.0',
              id: rpc.id ?? 1,
              result: {
                tools: [
                  { name: 'neurostrata_guard_validate' },
                  { name: 'neurostrata_task_create' }
                ],
                content: [{ type: 'text', text: '{"verdict":"allow"}' }]
              }
            })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-subagent-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const here = { directory: root }
  const created = (sessionID, parentID, location = here) => ({
    type: 'session.created',
    location,
    data: { sessionID, ...(parentID ? { parentID } : {}), location }
  })
  const events = drainedStream([
    created('ses_top'),
    created('ses_child', 'ses_top'),
    created('ses_grandchild', 'ses_child'),
    // A child in another folder the same OpenCode server serves.
    created('ses_foreign', 'ses_top', { directory: tmpdir() })
  ])
  try {
    let before
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'SubagentNs',
        bearerToken: 't',
        strictMode: true,
        requestTimeoutMs: 2000
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => events }
    })
    await events.drained
    const cases = [
      [
        'neurostrata_neurostrata_task_update',
        'ses_child',
        'ses_top',
        'ses_child'
      ],
      [
        'neurostrata_task_complete',
        'ses_grandchild',
        'ses_top',
        'ses_grandchild'
      ],
      ['neurostrata_task_update', 'ses_top', 'ses_top', undefined],
      ['neurostrata_task_update', 'ses_foreign', 'ses_foreign', undefined]
    ]
    for (const [tool, sessionID, top, agent] of cases) {
      // The agent's own label and a made-up agent id are both replaced.
      const args = {
        id: 'task-parent',
        namespace: 'SubagentNs',
        status: 'blocked',
        session_id: 'label',
        agent_id: 'made-up'
      }
      await before({ tool, args, sessionID })
      assert.equal(args.session_id, top, `${tool} from ${sessionID}`)
      assert.equal(args.agent_id, agent, `${tool} from ${sessionID}`)
    }
    // The edit guard checks the child's edit as its top session's.
    await before({
      tool: 'bash',
      args: { command: 'cargo build' },
      sessionID: 'ses_grandchild'
    })
    const guard = calls
      .filter((c) => c.name === 'neurostrata_guard_validate')
      .at(-1)?.arguments
    assert.equal(guard?.session_id, 'ses_top')
    assert.equal(guard?.agent_id, 'ses_grandchild')
  } finally {
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test("a subagent's guard and task calls wait for a slow parent lookup", async () => {
  // A host lookup slower than the first context's 1.5 s wait must not leave
  // the child to be sent as a top-level session.
  const calls = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const rpc = body ? JSON.parse(body) : {}
      if (rpc.method === 'tools/call') calls.push(rpc.params)
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        req.url === '/session/event'
          ? JSON.stringify({ ok: true, did: [], skipped: null })
          : JSON.stringify({
              jsonrpc: '2.0',
              id: rpc.id ?? 1,
              result: {
                tools: [
                  { name: 'neurostrata_guard_validate' },
                  { name: 'neurostrata_task_create' }
                ],
                content: [{ type: 'text', text: '{"verdict":"allow"}' }]
              }
            })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-slow-parent-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    let before
    const hooks = {}
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'SlowParentNs',
        bearerToken: 't',
        strictMode: true,
        requestTimeoutMs: 5000
      },
      session: {
        hook: (name, fn) => (hooks[name] = fn),
        get: ({ sessionID }) =>
          new Promise((r) =>
            setTimeout(
              () =>
                r(
                  sessionID.startsWith('ses_kid')
                    ? { id: sessionID, parentID: 'ses_top' }
                    : { id: sessionID }
                ),
              1900
            )
          )
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => stream([]) }
    })
    // The first context stops waiting at 1.5 s; the guard still waits.
    await hooks.context(ctxFor('ses_kid1'))
    await before({
      tool: 'bash',
      args: { command: 'cargo build' },
      sessionID: 'ses_kid1'
    })
    const guard = calls
      .filter((c) => c.name === 'neurostrata_guard_validate')
      .at(-1)?.arguments
    assert.equal(guard?.session_id, 'ses_top')
    assert.equal(guard?.agent_id, 'ses_kid1')
    // A task call from a child the plugin has not seen yet.
    const args = {
      id: 'task-parent',
      namespace: 'SlowParentNs',
      status: 'blocked'
    }
    await before({
      tool: 'neurostrata_task_update',
      args,
      sessionID: 'ses_kid2'
    })
    assert.equal(args.session_id, 'ses_top')
    assert.equal(args.agent_id, 'ses_kid2')
  } finally {
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

/** A daemon that allows every guard call and records each tools/call;
 *  `hold(name)` may return a promise the reply to that tool waits for. */
async function allowingDaemon({ hold } = {}) {
  const calls = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const rpc = body ? JSON.parse(body) : {}
      if (rpc.method === 'tools/call') {
        calls.push(rpc.params)
        await hold?.(rpc.params?.name)
      }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        req.url === '/session/event'
          ? JSON.stringify({ ok: true, did: [], skipped: null })
          : JSON.stringify({
              jsonrpc: '2.0',
              id: rpc.id ?? 1,
              result: {
                tools: [
                  { name: 'neurostrata_guard_validate' },
                  { name: 'neurostrata_task_update' }
                ],
                content: [{ type: 'text', text: '{"verdict":"allow"}' }]
              }
            })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  return {
    calls,
    endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
    close: () => server.close()
  }
}

/** The plugin set up in strict mode with a short per-call limit, its
 *  execute.before and execute.after handlers and its session hooks; `state`
 *  seeds the folder's active_session.json. */
async function setupIdentityPlugin(
  daemon,
  prefix,
  session,
  event,
  state,
  ctxHooks
) {
  const root = canonicalTempDir(prefix)
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  if (state)
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify(state)
    )
  let before
  let after
  const hooks = {}
  await plugin.setup({
    directory: root,
    config: {
      endpoint: daemon.endpoint,
      namespace: 'IdentityNs',
      bearerToken: 't',
      strictMode: true,
      requestTimeoutMs: 300
    },
    ...(ctxHooks ? { hooks: ctxHooks } : {}),
    session: { hook: (name, fn) => (hooks[name] = fn), ...session },
    tool: {
      hook: async (name, cb) => {
        if (name === 'execute.before') before = cb
        if (name === 'execute.after') after = cb
      }
    },
    event: event ?? { subscribe: () => stream([]) }
  })
  return {
    root,
    hooks,
    before: (input) => before(input),
    after: (input) => after(input)
  }
}

test('a task call or guard whose host never places the session is refused, not sent as a root', async () => {
  const daemon = await allowingDaemon()
  let asked = 0
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-unplaced-',
    {
      get: () => {
        asked++
        return new Promise(() => {})
      }
    }
  )
  try {
    const args = { id: 'task-x', namespace: 'IdentityNs', status: 'blocked' }
    const t0 = Date.now()
    await assert.rejects(
      before({ tool: 'neurostrata_task_update', args, sessionID: 'ses_hung' }),
      /did not say within 300 ms whether session ses_hung is a subagent/
    )
    assert.ok(Date.now() - t0 < 1500, 'the call is refused at the limit')
    assert.equal(args.session_id, undefined, 'no guessed session is stamped')
    const firstAsks = asked
    await assert.rejects(
      before({
        tool: 'bash',
        args: { command: 'cargo build' },
        sessionID: 'ses_hung'
      }),
      /did not say within 300 ms/
    )
    assert.ok(asked > firstAsks, 'the next identity call asks the host again')
    assert.equal(
      daemon.calls.filter((c) => c.name === 'neurostrata_guard_validate')
        .length,
      0,
      'the guard is never asked under a guessed session'
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a task call or guard whose host lookup fails is refused, not sent under its own id', async () => {
  const daemon = await allowingDaemon()
  const asked = { ses_err: 0, ses_bad: 0 }
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-failed-lookup-',
    {
      get: async ({ sessionID }) => {
        asked[sessionID] = (asked[sessionID] ?? 0) + 1
        if (sessionID === 'ses_err') throw new Error('host error')
        return { id: sessionID, parentID: 42 }
      }
    }
  )
  try {
    for (const sessionID of ['ses_err', 'ses_bad']) {
      const args = { id: 'task-f', namespace: 'IdentityNs', status: 'blocked' }
      await assert.rejects(
        before({ tool: 'neurostrata_task_update', args, sessionID }),
        new RegExp(`lookup of session ${sessionID} failed`)
      )
      assert.equal(args.session_id, undefined, 'no session id is stamped')
      const firstAsks = asked[sessionID]
      await assert.rejects(
        before({
          tool: 'bash',
          args: { command: 'cargo build' },
          sessionID
        }),
        /failed, so whether it is a subagent is unknown/
      )
      assert.ok(
        asked[sessionID] > firstAsks,
        'the next identity call asks the host again'
      )
    }
    assert.equal(
      daemon.calls.filter((c) => c.name === 'neurostrata_guard_validate')
        .length,
      0,
      'the guard is never asked under a guessed session'
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test("a subagent's task call waits for its known parent's own lookup", async () => {
  const daemon = await allowingDaemon()
  const events = drainedStream([
    {
      type: 'session.created',
      data: {
        sessionID: 'ses_c3',
        parentID: 'ses_p3'
      }
    }
  ])
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-nested-',
    {
      get: ({ sessionID }) =>
        new Promise((r) =>
          setTimeout(
            () =>
              r(
                sessionID === 'ses_p3'
                  ? { id: sessionID, parentID: 'ses_r3' }
                  : { id: sessionID }
              ),
            60
          )
        )
    },
    { subscribe: () => events }
  )
  try {
    await events.drained
    await new Promise((r) => setTimeout(r, 20))
    const args = { id: 'task-n', namespace: 'IdentityNs', status: 'blocked' }
    await before({ tool: 'neurostrata_task_update', args, sessionID: 'ses_c3' })
    assert.equal(
      args.session_id,
      'ses_r3',
      'the top of the chain, not the parent'
    )
    assert.equal(args.agent_id, 'ses_c3')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a late host answer about a deleted session does not place its new life', async () => {
  const daemon = await allowingDaemon()
  let releaseOld
  let asked = 0
  let streamGo
  const go = new Promise((r) => (streamGo = r))
  let streamDone
  const streamed = new Promise((r) => (streamDone = r))
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-late-answer-',
    {
      get: ({ sessionID }) => {
        asked++
        if (asked === 1)
          return new Promise(
            (r) =>
              (releaseOld = () => r({ id: sessionID, parentID: 'ses_old' }))
          )
        return Promise.resolve({ id: sessionID })
      }
    },
    {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          await go
          yield { type: 'session.deleted', data: { sessionID: 'ses_lf' } }
          yield { type: 'session.created', data: { sessionID: 'ses_lf' } }
          streamDone()
          await new Promise(() => {})
        }
      })
    }
  )
  try {
    const call = () => {
      const args = { id: 'task-l', namespace: 'IdentityNs', status: 'blocked' }
      return before({
        tool: 'neurostrata_task_update',
        args,
        sessionID: 'ses_lf'
      }).then(() => args)
    }
    await assert.rejects(call(), /did not say within/)
    streamGo()
    await streamed
    await new Promise((r) => setTimeout(r, 20))
    assert.equal((await call()).session_id, 'ses_lf')
    releaseOld()
    await new Promise((r) => setTimeout(r, 20))
    const later = await call()
    assert.equal(later.session_id, 'ses_lf', 'the old answer wrote nothing')
    assert.equal(later.agent_id, undefined)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test("a deleted session's pending task call does not take its new life's parent", async () => {
  const daemon = await allowingDaemon()
  let releaseOld
  let streamGo
  const go = new Promise((r) => (streamGo = r))
  let streamDone
  const streamed = new Promise((r) => (streamDone = r))
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-pending-recreated-',
    {
      get: ({ sessionID }) => {
        if (sessionID === 'ses_pc')
          return new Promise((r) => (releaseOld = () => r({ id: sessionID })))
        return Promise.resolve({ id: sessionID })
      }
    },
    {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          await go
          yield { type: 'session.deleted', data: { sessionID: 'ses_pc' } }
          yield {
            type: 'session.created',
            data: { sessionID: 'ses_pc', parentID: 'ses_newp' }
          }
          streamDone()
          await new Promise(() => {})
        }
      })
    }
  )
  try {
    const args = { id: 'task-p', namespace: 'IdentityNs', status: 'blocked' }
    const pending = before({
      tool: 'neurostrata_task_update',
      args,
      sessionID: 'ses_pc'
    })
    await new Promise((r) => setTimeout(r, 20))
    streamGo()
    await streamed
    releaseOld()
    await assert.rejects(pending, /was not sent under a guessed session/)
    assert.equal(args.session_id, undefined, 'no identity of the new life')
    assert.equal(args.agent_id, undefined)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a cycle in the kept or host-given parents places no session', async () => {
  const daemon = await allowingDaemon()
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-cycle-',
    {
      get: async ({ sessionID }) => {
        if (sessionID === 'ses_cb') return { id: sessionID, parentID: 'ses_ca' }
        if (sessionID === 'ses_hx') return { id: sessionID, parentID: 'ses_hy' }
        if (sessionID === 'ses_hy') return { id: sessionID, parentID: 'ses_hx' }
        return { id: sessionID }
      }
    },
    undefined,
    { session_parents: { ses_ca: 'ses_cb', ses_cb: 'ses_ca' } }
  )
  try {
    for (const sessionID of ['ses_ca', 'ses_hx']) {
      const args = { id: 'task-c', namespace: 'IdentityNs', status: 'blocked' }
      await assert.rejects(
        before({ tool: 'neurostrata_task_update', args, sessionID }),
        /was not sent under a guessed session/
      )
      assert.equal(args.session_id, undefined, `${sessionID}: nothing stamped`)
    }
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a host that never answers costs one wait per tool call, not one per step', async () => {
  const daemon = await allowingDaemon()
  let asked = 0
  const { root, hooks, before, after } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-one-wait-',
    {
      get: () => {
        asked++
        return new Promise(() => {})
      }
    }
  )
  try {
    const filePath = join(root, 'a.txt')
    writeFileSync(filePath, 'old\n')
    const call = {
      tool: 'edit',
      args: { filePath, oldString: 'old', newString: 'new' },
      sessionID: 'ses_slow',
      callID: 'call-1'
    }
    let t0 = Date.now()
    await assert.rejects(before(call), /did not say within 300 ms/)
    const beforeMs = Date.now() - t0
    assert.ok(beforeMs < 500, `the edit waits one limit, took ${beforeMs} ms`)
    assert.equal(asked, 1, 'recall and guard share one host lookup')
    t0 = Date.now()
    await after({ ...call, output: 'ok', result: { output: 'ok' } })
    const afterMs = Date.now() - t0
    assert.ok(afterMs < 200, `the same call's after waits again: ${afterMs} ms`)
    t0 = Date.now()
    await hooks.context(ctxFor('ses_slow'))
    const contextMs = Date.now() - t0
    assert.ok(contextMs < 1000, `a context waits again: ${contextMs} ms`)
    assert.equal(asked, 1, 'no step of the same call asks the host again')
    await assert.rejects(
      before({ ...call, callID: 'call-2' }),
      /did not say within 300 ms/
    )
    assert.equal(asked, 2, 'the next tool call asks the host again')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a late answer from before a deletion stays void after many other deletions', async () => {
  const daemon = await allowingDaemon()
  let releaseOld
  let asked = 0
  let streamGo
  const go = new Promise((r) => (streamGo = r))
  let streamDone
  const streamed = new Promise((r) => (streamDone = r))
  const { root, before } = await setupIdentityPlugin(
    daemon,
    'ns-opencode-evicted-life-',
    {
      get: ({ sessionID }) => {
        asked++
        if (asked === 1)
          return new Promise(
            (r) =>
              (releaseOld = () => r({ id: sessionID, parentID: 'ses_stale' }))
          )
        return Promise.resolve({ id: sessionID })
      }
    },
    {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          await go
          yield { type: 'session.deleted', data: { sessionID: 'ses_ev' } }
          yield { type: 'session.created', data: { sessionID: 'ses_ev' } }
          for (let i = 0; i < 600; i++)
            yield { type: 'session.deleted', data: { sessionID: `ses_o${i}` } }
          streamDone()
          await new Promise(() => {})
        }
      })
    }
  )
  try {
    const call = () => {
      const args = { id: 'task-e', namespace: 'IdentityNs', status: 'blocked' }
      return before({
        tool: 'neurostrata_task_update',
        args,
        sessionID: 'ses_ev'
      }).then(() => args)
    }
    await assert.rejects(call(), /did not say within/)
    streamGo()
    await streamed
    releaseOld()
    await new Promise((r) => setTimeout(r, 20))
    const later = await call()
    assert.equal(later.session_id, 'ses_ev', 'the old answer wrote nothing')
    assert.equal(later.agent_id, undefined)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a malformed or self parent field places no session, also for an ancestor', async () => {
  const daemon = await recordingDaemon(5)
  const { root, hooks } = await setupOpenCode(
    daemon,
    'ns-opencode-bad-parent-field-',
    {
      session: {
        get: async ({ sessionID }) => {
          if (sessionID === 'ses_num') return { id: sessionID, parentID: 42 }
          if (sessionID === 'ses_self')
            return { id: sessionID, parentID: sessionID }
          if (sessionID === 'ses_kidm')
            return { id: sessionID, parentID: 'ses_anc' }
          return { id: sessionID, parentID: 7 }
        }
      },
      event: { subscribe: () => stream([]) }
    }
  )
  try {
    await hooks.context(ctxFor('ses_num'))
    await hooks.context(ctxFor('ses_self'))
    await hooks.context(ctxFor('ses_kidm'))
    await hooks.context(ctxFor('ses_anc'))
    await new Promise((r) => setTimeout(r, 30))
    assert.deepEqual(daemon.reports, [], 'none of them counts as a root')
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

/** Like [stream]; `drained` resolves once the watcher has taken every event. */
/** A controllable event stream: `first` is yielded at once, `later` once
 *  `go()` is called; `firstDone` and `laterDone` resolve after each part. */
function stagedStream(first, later = []) {
  let go
  const started = new Promise((r) => (go = r))
  let firstDone
  const firstDrained = new Promise((r) => (firstDone = r))
  let laterDone
  const laterDrained = new Promise((r) => (laterDone = r))
  return {
    go: () => go(),
    firstDrained,
    laterDrained,
    event: {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          for (const e of first) yield e
          firstDone()
          await started
          for (const e of later) yield e
          laterDone()
          await new Promise(() => {})
        }
      })
    }
  }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const taskArgs = () => ({
  id: 'task-i',
  namespace: 'IdentityNs',
  status: 'blocked'
})

// The identity invariants, one row each: a session's identity is sent only
// when its whole chain up to a host-confirmed root was placed within the
// current life of every session on it; each lookup has one deadline; a
// deletion of X voids only waits that depend on X; kept parents are checked
// up the chain as host answers are; read-only lookups of an unplaced
// session go out with no session, identity calls are refused.
const identityInvariants = [
  {
    name: 'a kept parent is checked up to a confirmed root',
    host: {
      ses_kc: { parentID: 'ses_kp' },
      ses_kp: { parentID: 'ses_kr' },
      ses_kr: {}
    },
    state: { session_parents: { ses_kc: 'ses_kp' } },
    // No event stream: the kept map is read lazily by the first call.
    event: () => ({ event: {} }),
    async run({ before }) {
      const args = taskArgs()
      await before({
        tool: 'neurostrata_task_update',
        args,
        sessionID: 'ses_kc'
      })
      assert.equal(
        args.session_id,
        'ses_kr',
        'the confirmed root, not the kept parent'
      )
      assert.equal(args.agent_id, 'ses_kc')
    }
  },
  {
    name: 'deleting unrelated sessions leaves a live lookup valid',
    host: { ses_live: { hold: true } },
    event: () =>
      stagedStream(
        [],
        Array.from({ length: 600 }, (_, i) => ({
          type: 'session.deleted',
          data: { sessionID: `ses_u${i}` }
        }))
      ),
    async run({ before, staged, release }) {
      const args = taskArgs()
      const call = before({
        tool: 'neurostrata_task_update',
        args,
        sessionID: 'ses_live'
      })
      await sleep(20)
      staged.go()
      await staged.laterDrained
      release('ses_live')
      await call
      assert.equal(args.session_id, 'ses_live')
      assert.equal(args.agent_id, undefined)
    }
  },
  {
    name: 'a session deleted and re-created during recall is not guarded as its new life',
    host: { ses_dp: {}, ses_dq: {} },
    holdRecall: true,
    event: () =>
      stagedStream(
        [
          {
            type: 'session.created',
            data: { sessionID: 'ses_dc', parentID: 'ses_dp' }
          }
        ],
        [
          { type: 'session.deleted', data: { sessionID: 'ses_dc' } },
          {
            type: 'session.created',
            data: { sessionID: 'ses_dc', parentID: 'ses_dq' }
          }
        ]
      ),
    async run({ root, before, staged, daemon, recallHeld, releaseRecall }) {
      await staged.firstDrained
      await sleep(20)
      const filePath = join(root, 'd.txt')
      writeFileSync(filePath, 'old\n')
      const call = before({
        tool: 'edit',
        args: { filePath, oldString: 'old', newString: 'new' },
        sessionID: 'ses_dc'
      })
      await recallHeld
      staged.go()
      await staged.laterDrained
      await sleep(20)
      releaseRecall()
      await assert.rejects(
        call,
        /ses_dc, or its parent, ended while this call waited/
      )
      assert.equal(
        daemon.calls.filter((c) => c.name === 'neurostrata_guard_validate')
          .length,
        0,
        'no guard under the new life'
      )
    }
  },
  {
    name: "an ancestor's hung lookup costs one wait per tool call",
    host: { ses_ac: { parentID: 'ses_ap' }, ses_ap: { hang: true } },
    async run({ root, before, after, asked, daemon }) {
      const filePath = join(root, 'a.txt')
      writeFileSync(filePath, 'text\n')
      const call = {
        tool: 'read',
        args: { filePath },
        sessionID: 'ses_ac',
        callID: 'c1'
      }
      let t0 = Date.now()
      await before(call)
      assert.ok(Date.now() - t0 < 600, 'before waits one limit')
      t0 = Date.now()
      await after({ ...call, output: 'text', result: { output: 'text' } })
      const afterMs = Date.now() - t0
      assert.ok(
        afterMs < 150,
        `after does not wait a second limit: ${afterMs} ms`
      )
      assert.equal(asked.ses_ap, 1, 'the ancestor is asked once')
      const recalls = daemon.calls.filter(
        (c) => c.name === 'neurostrata_context_plan'
      )
      assert.ok(recalls.length > 0, 'the file is still recalled')
      for (const r of recalls) {
        assert.equal(r.arguments.session_id, undefined, 'stateless recall')
        assert.equal(r.arguments.agent_id, undefined)
      }
    }
  },
  {
    name: 'a stream link that would close a cycle is not kept',
    host: {},
    state: { session_parents: { ses_ya: 'ses_yb' } },
    event: () =>
      stagedStream([
        {
          type: 'session.created',
          data: { sessionID: 'ses_yb', parentID: 'ses_ya' }
        }
      ]),
    async run({ root, staged }) {
      await staged.firstDrained
      await sleep(30)
      const kept = JSON.parse(
        readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
      ).session_parents
      assert.deepEqual(kept, { ses_ya: 'ses_yb' })
    }
  },
  {
    name: 'an unplaced session reads with no session; its task calls are refused',
    host: { ses_ro: { hang: true } },
    async run({ before, daemon }) {
      const args = {
        query: 'rules',
        namespace: 'IdentityNs',
        session_id: 'ses_ro'
      }
      await before({
        tool: 'neurostrata_search_memory',
        args,
        sessionID: 'ses_ro'
      })
      assert.equal(args.session_id, undefined, 'sent with no session')
      assert.equal(args.agent_id, undefined)
      const write = taskArgs()
      await assert.rejects(
        before({
          tool: 'neurostrata_task_update',
          args: write,
          sessionID: 'ses_ro'
        }),
        /was not sent under a guessed session/
      )
      assert.equal(write.session_id, undefined)
    }
  },
  {
    name: "the PreToolUse hook denies an unplaced session's call",
    host: { ses_hh: { hang: true } },
    preToolUse: true,
    async run({ preToolUse }) {
      const reply = await preToolUse({
        hook_event_name: 'PreToolUse',
        tool_name: 'neurostrata_task_update',
        tool_input: taskArgs(),
        session_id: 'ses_hh'
      })
      assert.equal(reply.hookSpecificOutput?.permissionDecision, 'deny')
      assert.match(
        reply.hookSpecificOutput.permissionDecisionReason,
        /did not say within 300 ms whether session ses_hh/
      )
    }
  }
]

for (const row of identityInvariants) {
  test(`identity invariant: ${row.name}`, async () => {
    let recallGate
    const recallOpen = new Promise((r) => (recallGate = r))
    let recallSeen
    const recallHeld = new Promise((r) => (recallSeen = r))
    const daemon = await allowingDaemon({
      hold: (name) => {
        if (!row.holdRecall || name !== 'neurostrata_context_plan') return
        recallSeen()
        return recallOpen
      }
    })
    const asked = {}
    const releases = {}
    const get = ({ sessionID }) => {
      asked[sessionID] = (asked[sessionID] ?? 0) + 1
      const known = row.host[sessionID]
      if (!known) return Promise.resolve({ id: sessionID })
      if (known.hang) return new Promise(() => {})
      const answer = { id: sessionID }
      if (known.parentID) answer.parentID = known.parentID
      if (known.hold)
        return new Promise((r) => (releases[sessionID] = () => r(answer)))
      return Promise.resolve(answer)
    }
    const staged = row.event?.()
    let preToolUse
    const { root, before, after } = await setupIdentityPlugin(
      daemon,
      'ns-opencode-invariant-',
      { get },
      staged?.event,
      row.state,
      row.preToolUse
        ? { PreToolUse: async (fn) => (preToolUse = fn) }
        : undefined
    )
    try {
      await row.run({
        root,
        before,
        after,
        daemon,
        asked,
        staged,
        recallHeld,
        releaseRecall: () => recallGate(),
        release: (id) => releases[id](),
        preToolUse: (e) => preToolUse(e)
      })
    } finally {
      recallGate()
      daemon.close()
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
    }
  })
}

function drainedStream(events) {
  let done
  const drained = new Promise((r) => (done = r))
  return {
    drained,
    async *[Symbol.asyncIterator]() {
      for (const e of events) yield e
      done()
    }
  }
}

test('a subagent is mapped while the daemon has not answered an earlier session report', async () => {
  const held = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      // The start report of the top session waits; nothing else does.
      if (req.url === '/session/event') return held.push(res)
      const rpc = body ? JSON.parse(body) : {}
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        JSON.stringify({
          jsonrpc: '2.0',
          id: rpc.id ?? 1,
          result: { tools: [] }
        })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-slow-report-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const here = { directory: root }
  const events = drainedStream([
    { type: 'session.created', data: { sessionID: 'ses_top', location: here } },
    {
      type: 'session.created',
      data: { sessionID: 'ses_child', parentID: 'ses_top', location: here }
    }
  ])
  try {
    let before
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'SlowReportNs',
        bearerToken: 't',
        requestTimeoutMs: 5000
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => events }
    })
    const taken = await Promise.race([
      events.drained.then(() => true),
      new Promise((r) => setTimeout(() => r(false), 1000))
    ])
    assert.ok(taken, 'the watcher waited on the start report')
    const args = {
      id: 'task-parent',
      namespace: 'SlowReportNs',
      status: 'blocked'
    }
    await before({
      tool: 'neurostrata_task_update',
      args,
      sessionID: 'ses_child'
    })
    assert.equal(args.session_id, 'ses_top')
    assert.equal(args.agent_id, 'ses_child')
  } finally {
    for (const res of held)
      res.end(JSON.stringify({ ok: true, did: [], skipped: null }))
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a reloaded plugin still maps a subagent that was already running', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-reload-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const here = { directory: root }
  const load = async (events) => {
    let before
    const subscribed = drainedStream(events)
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'ReloadNs',
        bearerToken: 't'
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => subscribed }
    })
    await subscribed.drained
    return before
  }
  const stamp = async (before, sessionID) => {
    const args = { id: 'task-parent', namespace: 'ReloadNs', status: 'blocked' }
    await before({ tool: 'neurostrata_task_update', args, sessionID })
    return [args.session_id, args.agent_id]
  }
  const kept = () =>
    JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).session_parents
  try {
    await load([
      {
        type: 'session.created',
        data: { sessionID: 'ses_top', location: here }
      },
      {
        type: 'session.created',
        data: { sessionID: 'ses_child', parentID: 'ses_top', location: here }
      }
    ])
    // OpenCode reloads the plugin; the running child sends no new
    // session.created.
    resetModuleState()
    let before = await load([])
    assert.deepEqual(await stamp(before, 'ses_child'), ['ses_top', 'ses_child'])

    // A deleted child is forgotten, in memory and in the file.
    before = await load([
      {
        type: 'session.deleted',
        data: { sessionID: 'ses_child', location: here }
      }
    ])
    assert.deepEqual(await stamp(before, 'ses_child'), ['ses_child', undefined])
    assert.deepEqual(kept(), {})
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('cli-hook truncation caps byte length including marker (F0222)', async () => {
  const { fileURLToPath } = await import('node:url')
  const { readFileSync } = await import('node:fs')
  const src = readFileSync(
    fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
    'utf8'
  )
  // Extract the truncation function for a pure unit check (no hook main()).
  const start = src.indexOf('const MAX_HOOK_TOOL_OUTPUT_BYTES')
  const end = src.indexOf('function canonicalEventId')
  assert.ok(start > 0 && end > start, 'truncateHookOutput block not found')
  const fn = new Function(
    src.slice(start, end) + '; return truncateHookOutput;'
  )()
  const marker = '\n[truncated by NeuroStrata hook]'
  const bigAstral = '🙂'.repeat(5000)
  const out = fn(bigAstral)
  assert.ok(
    Buffer.byteLength(out) <= 16384,
    `byte length ${Buffer.byteLength(out)} > 16384`
  )
  assert.ok(out.endsWith(marker), 'missing truncation marker')
  // No broken code point.
  assert.equal(JSON.parse(JSON.stringify(out)), out)
  // Maximality: one more astral char would exceed budget.
  const withoutMarker = out.slice(0, -marker.length)
  assert.ok(Buffer.byteLength(withoutMarker + '🙂' + marker) > 16384)
  // F0229: the cut falls on grapheme clusters. A family emoji (four code
  // points joined by ZWJ) placed so the old code-point loop would keep only
  // its first member plus the trailing ZWJ must be dropped whole.
  const family = '👨\u200d👩\u200d👧\u200d👦'
  const budget = 16384 - Buffer.byteLength(marker)
  const filler = 'a'.repeat(budget - 7)
  const split = fn(filler + family + 'b'.repeat(100))
  assert.ok(split.endsWith(marker), 'missing truncation marker')
  const kept = split.slice(0, -marker.length)
  assert.equal(kept, filler, 'a cut must not split a grapheme cluster')
  assert.ok(!kept.endsWith('\u200d'), 'trailing ZWJ would join the marker')
  // Maximality is now per cluster: the whole family fits no longer.
  assert.ok(Buffer.byteLength(kept + family + marker) > 16384)
  // A combining mark never survives without its base.
  const combining = 'e\u0301'.repeat(20)
  const base = 'a'.repeat(budget - 1)
  const marked = fn(base + combining)
  const keptMarks = marked.slice(0, -marker.length)
  assert.equal(keptMarks, base)
  assert.ok(!/[\u0300-\u036f]/.test(keptMarks), 'lone combining mark kept')
})
