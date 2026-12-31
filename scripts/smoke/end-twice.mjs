// A session with a claim ends, is resumed, makes a NeuroStrata lookup and ends
// again: the second end must end the claim again and leave a newer note.
import { poll, state } from './context.mjs'
import { readTask } from './daemon.mjs'
import { judge, runSession } from './agents.mjs'
import { clean } from './first.mjs'
import { caseProject, claimTurn } from './shared.mjs'

export async function endTwiceSession(a) {
  const p = await caseProject(a, 'end-twice')
  const read = async () => {
    const t = await readTask(state.client, state.HOME, p)
    return { ended: t.ended, live: t.live, notes: t.handoffs.length }
  }
  const look = () => a.look(p, p.plain)
  const snapshot = () =>
    a.memory('get_snapshot', { namespace: p.ns, project_root: p.dir })
  const first = await runSession(
    a,
    p,
    [snapshot, claimTurn(a, p), look, { say: 'First.' }],
    false,
    '-end-twice'
  )
  clean(first)
  const afterFirst = await poll(async () => {
    const now = await read()
    return now.ended && now
  }, 20_000)
  const lookup = () =>
    a.memory('memories_for_file', {
      namespace: p.ns,
      file_path: p.plain,
      project_root: p.dir
    })
  const s = await runSession(
    a,
    p,
    [look, lookup, look, { say: 'Second.' }],
    false,
    '-end-twice-resumed',
    { resume: { id: first.id } }
  )
  const afterSecond = await poll(async () => {
    const now = await read()
    return now.ended && afterFirst && now.notes > afterFirst.notes && now
  }, 20_000)
  return Object.assign(s, { project: p, first, afterFirst, afterSecond })
}

export const endTwiceChecks = {
  'end-twice'(s) {
    judge(s, s.afterFirst, 'the first end did not end the claim')
    judge(
      s,
      s.afterSecond,
      'the second end did not end the claim again with a newer note'
    )
  },
  'end-twice-session': clean
}
