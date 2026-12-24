#!/usr/bin/env node
// Harness pages: one page per harness and mode saying what reaches the
// model, built offline from one smoke run's logs (run.json, capture.jsonl
// and the request bodies). How to run it: docs/features-api/ops/smoke-test.md
import fs from 'node:fs'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { fileURLToPath } from 'node:url'

const MAX_LINE = 5 * 1024 * 1024
const MAX_FILE = 250 * 1024 * 1024
const MAX_RUN = 1024 * 1024 * 1024

class Refused extends Error {}

/** Reads a JSON-lines file one line at a time, within the limits. */
async function readLines(file, where, budget) {
  const size = fs.statSync(file).size
  if (size > MAX_FILE)
    throw new Refused(`${where}: ${path.basename(file)} is over 250 MB`)
  budget.used += size
  if (budget.used > MAX_RUN) throw new Refused(`${where}: the run is over 1 GB`)
  const out = []
  let n = 0
  const input = fs.createReadStream(file, { encoding: 'utf8' })
  for await (const line of createInterface({ input, crlfDelay: Infinity })) {
    n++
    if (!line) continue
    if (Buffer.byteLength(line) > MAX_LINE)
      throw new Refused(
        `${where}: ${path.basename(file)} line ${n} is over 5 MB`
      )
    try {
      out.push(JSON.parse(line))
    } catch {
      throw new Refused(
        `${where}: ${path.basename(file)} line ${n} is malformed or cut off`
      )
    }
  }
  return out
}

/** Loads the run in `dir` (the folder holding run.json, or one whose logs/
 *  holds it). Refuses a run that is not whole unless `partial`. */
export async function loadRun(dir, { partial = false } = {}) {
  const at = [dir, path.join(dir, 'logs')].find((d) =>
    fs.existsSync(path.join(d, 'run.json'))
  )
  if (!at) throw new Refused(`${dir}: no run.json, so this is not a smoke run`)
  const budget = { used: 0 }
  let manifest
  try {
    const text = fs.readFileSync(path.join(at, 'run.json'), 'utf8')
    if (Buffer.byteLength(text) > MAX_LINE)
      throw new Refused(`${dir}: run.json is over 5 MB`)
    manifest = JSON.parse(text)
  } catch (e) {
    if (e instanceof Refused) throw e
    throw new Refused(`${dir}: run.json is malformed`)
  }
  if (manifest.log_schema !== 1)
    throw new Refused(
      `${dir}: log_schema ${manifest.log_schema} is not the version this script reads (1)`
    )
  const planned = manifest.planned ?? []
  const outcomes = manifest.outcomes ?? {}
  const skipped = manifest.options?.skip ?? []
  const missing = planned.map((p) => p.key).filter((k) => outcomes[k] !== 'ran')
  const problems = []
  if (manifest.state !== 'complete')
    problems.push(`the run was ${manifest.state}`)
  const failed = planned.filter((p) => outcomes[p.key] === 'failed to run')
  if (failed.length)
    problems.push(`${failed.map((p) => p.key).join(', ')} failed to run`)
  if (manifest.capture_incomplete) problems.push('its capture is incomplete')
  if (skipped.length)
    problems.push(`it was started with --skip ${skipped.join(',')}`)
  if (problems.length && !partial)
    throw new Refused(
      `${dir}: ${problems.join('; ')}. Pages come only from a whole run; pass --partial to make pages that say what is missing`
    )

  const capture = fs.existsSync(path.join(at, 'capture.jsonl'))
    ? await readLines(path.join(at, 'capture.jsonl'), dir, budget)
    : []
  if (!capture.length && !partial)
    throw new Refused(`${dir}: capture.jsonl is missing or empty`)

  const scenarios = new Map(
    planned.map((p) => [
      p.key,
      { ...p, requests: [], calls: [], results: [], events: [] }
    ])
  )
  const scenarioOf = new Map()
  const bucket = (key) => {
    if (!key) return null
    if (!scenarios.has(key))
      scenarios.set(key, {
        key,
        requests: [],
        calls: [],
        results: [],
        events: []
      })
    return scenarios.get(key)
  }
  const bodies = new Map()
  const bodyOf = async (model, line) => {
    if (!bodies.has(model)) {
      const file = path.join(at, `${model}-requests.jsonl`)
      bodies.set(
        model,
        fs.existsSync(file) ? await readLines(file, dir, budget) : []
      )
    }
    return bodies.get(model)[line]
  }
  for (const line of capture) {
    if (line.t === 'request') {
      scenarioOf.set(line.model, line.scenario)
      const request = { ...line }
      if (line.line !== undefined) {
        const stored = await bodyOf(line.model, line.line)
        if (!stored && !partial)
          throw new Refused(
            `${dir}: request ${line.id} has no body in ${line.model}-requests.jsonl`
          )
        request.body = stored?.body
      }
      bucket(line.scenario)?.requests.push(request)
    } else if (line.t === 'event') {
      bucket(line.scenario ?? scenarioOf.get(line.model))?.events.push(line)
    } else if (line.t === 'call') {
      bucket(scenarioOf.get(line.model))?.calls.push(line)
    } else if (line.t === 'result') {
      bucket(scenarioOf.get(line.model))?.results.push(line)
    }
  }
  return { dir, manifest, scenarios, missing, skipped }
}

async function main() {
  console.error(
    'usage: node scripts/harness-pages.mjs --run DIR --out DIR [--partial]'
  )
  process.exit(2)
}

if (
  process.argv[1] &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)
)
  main().catch((e) => {
    console.error(e.message)
    process.exit(1)
  })
