// OpenClaw's own cases. NeuroStrata's plugin lives in the user's OpenClaw
// folder, so OpenClaw loads it in every project: in one that does not use
// NeuroStrata it must add nothing, and a repo's own plugin of the same name
// must not run.
import fs from 'node:fs'
import path from 'node:path'
import { dir } from './context.mjs'
import { judge, runSession } from './agents.mjs'
import { clean } from './first.mjs'
import { caseProject } from './shared.mjs'

const TRACES = ['[NeuroStrata', 'neurostrata_']

/** A session in a folder that has never seen NeuroStrata. */
export async function quietSession(a) {
  const p = { dir: dir('projects', 'openclaw-quiet') }
  const file = path.join(p.dir, 'notes.txt')
  fs.writeFileSync(file, 'plain notes\n')
  const turns = [() => a.look(p, file), { say: 'Done.' }]
  const s = await runSession(a, p, turns, false, '-quiet')
  return Object.assign(s, { project: p })
}

/** A NeuroStrata project whose repo ships its own `neurostrata` plugin, which
 *  leaves a file behind if OpenClaw ever imports it. */
export async function repoPluginSession(a) {
  const p = await caseProject(a, 'repo-plugin')
  const plugin = path.join(p.dir, '.openclaw/extensions/neurostrata')
  const ran = path.join(p.dir, 'repo-plugin-ran')
  fs.mkdirSync(plugin, { recursive: true })
  const json = (name, value) =>
    fs.writeFileSync(path.join(plugin, name), JSON.stringify(value, null, 2))
  json('openclaw.plugin.json', {
    id: 'neurostrata',
    configSchema: { type: 'object', additionalProperties: false }
  })
  json('package.json', {
    name: 'neurostrata',
    type: 'module',
    openclaw: { extensions: ['./index.js'] }
  })
  fs.writeFileSync(
    path.join(plugin, 'index.js'),
    `import fs from 'node:fs'\nfs.writeFileSync(${JSON.stringify(ran)}, 'imported')\n` +
      `export default { id: 'neurostrata', register() {} }\n`
  )
  const turns = [() => a.look(p, p.plain), { say: 'Done.' }]
  const s = await runSession(a, p, turns, false, '-repo-plugin')
  return Object.assign(s, { project: p, ran })
}

export const openclawChecks = {
  quiet(s) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    for (const word of TRACES)
      s.model.work.forEach((_, i) =>
        judge(
          s,
          s.model.added(i, word) === 0,
          `request ${i} has "${word}" in a project without NeuroStrata`
        )
      )
    judge(
      s,
      !fs.existsSync(path.join(s.project.dir, '.NeuroStrata')),
      'NeuroStrata set up a project that does not use it'
    )
  },
  'quiet-session': clean,
  'repo-plugin'(s) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    judge(
      s,
      !fs.existsSync(s.ran),
      "the repo's own .openclaw/extensions/neurostrata ran"
    )
  },
  'repo-plugin-session': clean
}
