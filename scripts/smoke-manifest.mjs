// The smoke run's manifest, run.json: which scenarios were planned and which
// ran, for scripts/harness-pages.mjs, and the names of the checks that failed.
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const KINDS = [
  ['liverule', 'rule'],
  ['newrule', 'rule'],
  ['rule', 'rule'],
  ['fact', 'fact'],
  ['look', 'file'],
  ['note', 'handoff'],
  ['label', 'task'],
  ['edit', 'edit']
]

/** The kind of a marker, from its prefix, or null. */
export function markerKind(value) {
  const found = KINDS.find(([prefix]) =>
    new RegExp(`^${prefix}[0-9a-f]{12}$`).test(value)
  )
  return found ? found[1] : null
}

/** One harness in run.json. `checks` is the prefix of its check lines
 *  (`opencode-code rules`), which the page script reads to name failures. */
export function harnessRecord(agent) {
  const at = agent.pkg.lastIndexOf('@')
  return {
    name: (agent.sameInstallAs ?? agent).name,
    package: agent.pkg.slice(0, at),
    version: agent.pkg.slice(at + 1),
    mode: agent.sameInstallAs ? 'code' : 'plain',
    checks: agent.name
  }
}

/** `${harness}/${mode}/${scenario}`: the scenario is a session label without
 *  its leading dash, or `first` when the label is empty. */
export function scenarioKey(harness, code, label) {
  return `${harness}/${code ? 'code' : 'plain'}/${label.replace(/^-/, '') || 'first'}`
}

const versionOf = (v) =>
  v?.ok && /^neurostrata-mcp (\d+\.\d+\.\d+\S*)\s*$/m.exec(v.text)?.[1]
    ? /^neurostrata-mcp (\d+\.\d+\.\d+\S*)\s*$/m.exec(v.text)[1]
    : 'unavailable'
const sha = (s) => createHash('sha256').update(String(s)).digest('hex')

/** The names of the checks marked FAIL so far, from a name -> result map. */
export function failedChecks(results) {
  return [...results].filter(([, r]) => r === 'FAIL').map(([name]) => name)
}

/**
 * Ends the run with its state, the capture line count and the checks that
 * have failed by then, read when the run ends, however it ends.
 */
export function finisher(manifest, capture, results) {
  return (state) =>
    manifest.end(state, {
      captureIncomplete: capture.incomplete,
      captureLines: capture.lines,
      failedChecks: failedChecks(results)
    })
}

/**
 * Ends an interrupted run around stopping its harnesses: recorded before,
 * so a check the stop cuts off does not count as failed, and again after,
 * which keeps those failed checks and brings the capture count up to date.
 */
export async function stopRun(finish, stop) {
  finish('interrupted')
  try {
    await stop()
  } finally {
    finish('interrupted')
  }
}

export class RunManifest {
  constructor(dir) {
    this.file = path.join(dir, 'run.json')
    this.data = null
  }
  start({ newVersion, oldVersion, harnesses, planned, privateNames, options }) {
    const names = [...new Set(privateNames.filter(Boolean))]
    this.data = {
      log_schema: 1,
      started_at: new Date().toISOString(),
      versions: { new: versionOf(newVersion), old: versionOf(oldVersion) },
      harnesses,
      planned,
      options: options ?? { skip: [] },
      outcomes: {},
      markers: [],
      private_names_sha256: names.map(sha),
      // Lets the pages check hash only text as long as a name.
      private_name_lengths: [...new Set(names.map((n) => n.length))].sort(
        (a, b) => a - b
      ),
      capture_incomplete: false,
      state: 'running'
    }
    this.save()
  }
  ran(key, outcome) {
    if (!this.data) return
    this.data.outcomes[key] = outcome
    this.save()
  }
  marker(kind, value) {
    if (!this.data) return
    this.data.markers.push({ kind, value })
    this.save()
  }
  end(state, { captureIncomplete = false, captureLines, failedChecks } = {}) {
    if (!this.data) return
    // An interruption stands even if the normal finish runs after it, and
    // so do the checks that had failed by then.
    const interrupted = this.data.state === 'interrupted'
    if (!interrupted) this.data.state = state
    this.data.capture_incomplete ||= captureIncomplete
    if (captureLines !== undefined) this.data.capture_lines = captureLines
    if (failedChecks && !interrupted) this.data.failed_checks = failedChecks
    this.save()
  }
  /** Through a temporary file and a rename, so a reader never sees half. */
  save() {
    try {
      const tmp = `${this.file}.tmp-${process.pid}`
      fs.writeFileSync(tmp, JSON.stringify(this.data, null, 2) + '\n')
      fs.renameSync(tmp, this.file)
    } catch {
      // The manifest never stops a run; a missing one makes pages refuse it.
    }
  }
}
