import type { Register } from 'claude-code'

// The switch in place. Claude Code raises `session.compact` before it compacts (`/compact`, its
// threshold, a plugin's call); this hook answers with recompact's twin of the session, and Claude
// Code installs it in the running process. Nothing restarts, so the session keeps its id, its
// background shells, monitors, subagents and crons.
//
// Off unless RECOMPACT_INPROC=1: without it every compaction passes through untouched, and the
// launcher path (recompact shell) works as before. On a Claude Code that has no hooks modules
// this file is never loaded.
//
// RECOMPACT_INPROC_AT=<tokens>   compact when the session goes idle at or past this size (interactive; the
//                                hook then answers its own `plugin` compaction)
// RECOMPACT_INPROC_ARGS="..."    extra arguments for `recompact inproc-twin`
//                                (for example `--summarize-with haiku --target 150000`)

const READ_CHUNK = 3 * 1024 * 1024

type Row = { role: string; handle?: string; toolResults?: unknown[] }

export const register: Register = on => {
  let seq = 0
  let isCompacting = false
  let floor: number | undefined = 0
  let turnEnded = false

  on('session.compact', async ($, e, next) => {
    if ((await $.env.get('RECOMPACT_INPROC')) !== '1') return next(e)
    // A subagent's own transcript is not the file recompact reads.
    if (e.agentId !== undefined) return next(e)
    // Ahead of time nothing is installed: the engine's own summary would cost a model request,
    // and the compaction that comes is answered here anyway.
    if (e.trigger === 'precompute') return { skip: 'recompact makes its twin when the compaction comes' }
    const { transcriptPath } = await $.session.info()
    if (transcriptPath === '') return next(e)

    const home = (await $.env.get('RECOMPACT_HOME')) ?? `${(await $.env.get('HOME')) ?? ''}/.claude/recompact`
    const stem = `${home}/inproc/${await $.session.id()}-${Date.now()}-${seq++}`
    const rows = (e.messages as readonly Row[]).map(m => ({
      role: m.role,
      handle: m.handle,
      hasToolResults: (m.toolResults?.length ?? 0) > 0,
    }))
    await $.fs.write(`${stem}.handles.json`, JSON.stringify(rows))
    const extra = ((await $.env.get('RECOMPACT_INPROC_ARGS')) ?? '').split(' ').filter(Boolean)
    const ran = await $.process.run(
      [`${$.plugin.root}/bin/recompact`, 'inproc-twin', transcriptPath, '--handles', `${stem}.handles.json`, '--out', `${stem}.out.json`, ...extra],
      { timeoutMs: 600_000 },
    )
    await $.fs.write(`${stem}.log`, `trigger ${e.trigger} exit ${ran.exitCode}\n${ran.stderr}`)
    if (ran.exitCode !== 0) return next(e)

    // One read answers 4 MiB at most; the file is ASCII, so a range never cuts a character.
    const { size } = await $.fs.stat(`${stem}.out.json`)
    let body = ''
    for (let offset = 0; offset < size; offset += READ_CHUNK) {
      body += await $.fs.read(`${stem}.out.json`, { offset, length: Math.min(READ_CHUNK, size - offset) })
    }
    const answer = JSON.parse(body) as { messages?: unknown[]; skip?: string; twin?: string }
    if (answer.messages === undefined) {
      const why = answer.skip ?? 'no twin'
      // Recompact's own call (the mark) is not worth a summary by the engine; anything else is
      // a compaction the person or the window asked for, so the engine makes it.
      if (e.trigger === 'plugin') return { skip: `recompact: ${why}` }
      $.ui.log(`recompact: ${why}; Claude Code compacts this one itself`, { to: 'debug' })
      return next(e)
    }
    if ((await $.env.get('RECOMPACT_INPROC_KEEP')) !== '1') {
      await $.fs.remove(`${stem}.handles.json`)
      await $.fs.remove(`${stem}.out.json`)
    }
    // A row kept by handle goes back as the engine handed it: one whose text differs is read as
    // an edit, and an empty text then reaches the model as "(no content)".
    const engine = new Map((e.messages as readonly Row[]).map(m => [m.handle, m]))
    const messages = (answer.messages as Row[]).map(m => (m.handle !== undefined && engine.get(m.handle)) || m)
    floor = undefined
    return { messages: messages as never }
  }).catch(($, e, next) => next(e))

  // The mark, judged when a turn of the main conversation ends. Only events every build with
  // hooks modules knows are hooked here: one name a build does not know refuses the whole module
  // (2.1.300 refused it over `session.state`), and the switch in place with it.
  //
  // The mark is judged when the session goes idle (`session.state`, which 2.1.300 does not
  // know, so it is heard through the `session.*` glob and picked by `next.event`). The call must
  // come from inside a hook: a `$.session.compact` made from a timer is the plugin's own code, and
  // the engine then runs none of this plugin's hooks on it (re-entry), so the engine summarized.
  // `$.session.compact` rejects while a turn runs, and in a headless (-p, SDK) session it is not
  // available; there the engine's own threshold (`autoCompactWindow`, trigger `auto`) is the
  // trigger.
  on('turn.complete', async ($, e, next) => {
    if (e.agentId === undefined) turnEnded = true
    return next(e)
  })

  on('session.*', { status: 'idle' }, async ($, e, next) => {
    const state = await next(e)
    if (next.event !== 'session.state' || !turnEnded || isCompacting) return state
    turnEnded = false
    if ((await $.env.get('RECOMPACT_INPROC')) !== '1') return state
    const at = Number((await $.env.get('RECOMPACT_INPROC_AT')) ?? '')
    if (!(at > 0)) return state
    const { context } = await $.session.usage()
    const tokens = context.tokens ?? 0
    // The first size read after a compaction is its floor (the twin, the system prompt, one
    // turn). Where that floor is at or over the mark, compacting at every turn would gain
    // nothing, so the session must first grow by a tenth of the mark.
    if (floor === undefined) floor = tokens
    if (tokens < Math.max(at, floor + at / 10)) return state
    isCompacting = true
    floor = undefined
    try {
      const r = await $.session.compact({})
      if (r.skip !== undefined) $.ui.log(`recompact: compaction skipped: ${r.skip}`, { to: 'debug' })
    } catch (err) {
      $.ui.log(`recompact: compaction did not start: ${String(err)}`, { to: 'debug' })
    } finally {
      isCompacting = false
    }
    return state
  }).catch(($, e, next) => next(e))
}
