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
// RECOMPACT_INPROC_AT=<tokens>   compact when a turn ends at or past this size (the hook then
//                                answers its own `plugin` compaction)
// RECOMPACT_INPROC_ARGS="..."    extra arguments for `recompact inproc-twin`
//                                (for example `--summarize-with haiku --target 150000`)

const READ_CHUNK = 3 * 1024 * 1024

type Row = { role: string; handle?: string; toolResults?: unknown[] }

export const register: Register = on => {
  let seq = 0
  let isCompacting = false

  on('session.compact', async ($, e, next) => {
    if ((await $.env.get('RECOMPACT_INPROC')) !== '1') return next(e)
    // A subagent's own transcript is not the file recompact reads.
    if (e.agentId !== undefined) return next(e)
    // Ahead of time nothing is installed, and a twin file per attempt would pile up.
    if (e.trigger === 'precompute' && (await $.env.get('RECOMPACT_INPROC_PRECOMPUTE')) !== '1') {
      return next(e)
    }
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
      $.ui.log(`recompact: ${answer.skip ?? 'no twin'}; Claude Code compacts this one itself`, { to: 'debug' })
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
    return { messages: messages as never }
  }).catch(($, e, next) => next(e))

  on('turn.complete', async ($, e, next) => {
    const done = await next(e)
    if (e.agentId !== undefined || isCompacting) return done
    if ((await $.env.get('RECOMPACT_INPROC')) !== '1') return done
    const at = Number((await $.env.get('RECOMPACT_INPROC_AT')) ?? '')
    if (!(at > 0)) return done
    const { context } = await $.session.usage()
    if ((context.tokens ?? 0) < at) return done
    isCompacting = true
    // Between turns: this turn has to finish first.
    $.clock.after(50, async () => {
      try {
        await $.session.compact({})
      } catch (err) {
        $.ui.log(`recompact: compaction did not start: ${String(err)}`, { to: 'debug' })
      } finally {
        isCompacting = false
      }
    })
    return done
  })
}
