import type { Register } from 'claude-code'

// The switch in place, recompact's default wherever Claude Code loads this module.
//
// Claude Code raises `session.compact` before it compacts (`/compact`, its own threshold or a
// prompt too long, a plugin's call). This module answers with recompact's twin of the session, and
// Claude Code installs it in the running process: the session keeps its id, its background shells,
// monitors, subagents and crons. Nothing restarts.
//
// At session start the module tells the binary (`recompact hook inproc-start`) that this claude
// switches in place. The binary's own hooks read that record and stand aside for the session: no
// launcher handoff, no PreCompact block, no gateway marker. Where the module is not loaded (a Claude
// Code without hooks modules, or one that refuses this module) nothing is recorded, and the launcher
// path runs exactly as before.
//
// Triggers:
//   - `/recompact` typed: compacted here, between turns, with no model turn;
//   - `/compact` (`manual`) and Claude Code's own `auto` (its threshold, and the overflow at the
//     window's end): answered with the twin. At the window's end it must be fast, so it takes the
//     summaries the prewarm wrote and masks the rest; elsewhere what the cache lacks is summarized;
//   - recompact's own mark (`/recompact on 600k`, RECOMPACT_AT, the default size): judged by the
//     binary when the session goes idle after a turn (`recompact hook inproc-due`), so it works
//     with Claude Code's auto-compaction off. A long autonomous turn is asked to checkpoint (the
//     PostToolUse hook), compacted when it ends, and told to continue.
//
// RECOMPACT_INPROC=0       off: every compaction passes through, the launcher path runs.
// RECOMPACT_INPROC_ARGS    extra arguments for `recompact inproc-twin` (`--summarize-with mask`).
// RECOMPACT_INPROC_KEEP=1  keep the files the hook exchanges with the binary (debugging).
//
// Only events every build with hooks modules knows are hooked by name: one name a build does not
// know refuses the whole module (2.1.300 refused it over `session.state`). Newer events are heard
// through globs and picked by `next.event`.

const READ_CHUNK = 3 * 1024 * 1024
const TYPED = ['/recompact', '/segment-recompact:recompact']

type Row = { role: string; handle?: string; toolResults?: unknown[] }
type Answer = { messages?: unknown[]; skip?: string; defer?: boolean; twin?: string; generation?: number }

// Within the last 15% of the window (Claude Code's overflow, or its threshold that close): a
// compaction there is never declined. The binary's `at_window_end` is the same rule.
async function atWindowEnd($: any): Promise<boolean> {
  const { context } = await $.session.usage()
  return (context.tokens ?? 0) * 100 >= context.window * 85
}

async function home($: any): Promise<string> {
  return (await $.env.get('RECOMPACT_HOME')) ?? `${(await $.env.get('HOME')) ?? ''}/.claude/recompact`
}

// One of the binary's hooks: JSON in on standard input, one JSON line out.
async function callBinary($: any, hook: string, input: object): Promise<any> {
  const ran = await $.process.run([`${$.plugin.root}/bin/recompact`, 'hook', hook], {
    stdin: JSON.stringify(input),
    timeoutMs: 30_000,
  })
  const line = ran.stdout.trim().split('\n').pop() ?? ''
  if (ran.exitCode !== 0 || line === '') return undefined
  try {
    return JSON.parse(line)
  } catch {
    return undefined
  }
}

// Claude Code's own auto-compaction: whether it is on and its threshold. Counted locally.
async function engineAuto($: any): Promise<object> {
  try {
    const u = await $.session.usage({ breakdown: 'summary' })
    const b = u.context.breakdown
    if (b === undefined) return {}
    return { engine_auto: b.isAutoCompactEnabled, engine_auto_at: b.autoCompactThreshold ?? null }
  } catch {
    return {}
  }
}

// Tell the binary which session this claude runs and whether it switches in place.
async function report($: any, interactive: boolean, disabled?: string): Promise<boolean> {
  const id = await $.session.id()
  const { transcriptPath } = await $.session.info()
  const { version } = await $.session.version()
  const { context } = await $.session.usage()
  const answer = await callBinary($, 'inproc-start', {
    session_id: id,
    transcript_path: transcriptPath,
    version,
    interactive,
    disabled,
    window: context.window,
    ...(await engineAuto($)),
  })
  return answer?.active === true
}

// Build the twin in the binary and read its answer (one `$.fs.read` returns 4 MiB at most; the
// file is ASCII, so a range never cuts a character).
async function buildTwin($: any, e: any, stem: string): Promise<Answer | undefined> {
  const { transcriptPath } = await $.session.info()
  if (transcriptPath === '') return undefined
  const rows = (e.messages as readonly Row[]).map(m => ({
    role: m.role,
    handle: m.handle,
    hasToolResults: (m.toolResults?.length ?? 0) > 0,
  }))
  await $.fs.write(`${stem}.handles.json`, JSON.stringify(rows))
  const extra = ((await $.env.get('RECOMPACT_INPROC_ARGS')) ?? '').split(' ').filter(Boolean)
  // The window and the size the engine last reported: at the end of the window the binary builds
  // the twin from the prewarmed summaries alone, so the overflow is answered at once.
  const { context } = await $.session.usage()
  const sizes = ['--window', String(context.window), '--context-tokens', String(context.tokens ?? 0)]
  const started = Date.now()
  const ran = await $.process.run(
    [
      `${$.plugin.root}/bin/recompact`,
      'inproc-twin',
      transcriptPath,
      '--handles',
      `${stem}.handles.json`,
      '--out',
      `${stem}.out.json`,
      '--trigger',
      e.trigger,
      ...sizes,
      ...extra,
    ],
    { timeoutMs: 600_000 },
  )
  await $.fs.write(`${stem}.log`, `trigger ${e.trigger} exit ${ran.exitCode} ms ${Date.now() - started}\n${ran.stderr}`)
  if (ran.exitCode !== 0) return undefined
  const { size } = await $.fs.stat(`${stem}.out.json`)
  let body = ''
  for (let offset = 0; offset < size; offset += READ_CHUNK) {
    body += await $.fs.read(`${stem}.out.json`, { offset, length: Math.min(READ_CHUNK, size - offset) })
  }
  if ((await $.env.get('RECOMPACT_INPROC_KEEP')) !== '1') {
    await $.fs.remove(`${stem}.handles.json`)
    await $.fs.remove(`${stem}.out.json`)
  }
  return JSON.parse(body) as Answer
}

export const register: Register = on => {
  // Whether this claude switches in place, for which session id, and what is under way.
  let active = false
  let interactive = false
  let reportedId = ''
  let off: string | undefined
  let seq = 0
  let isCompacting = false
  let turnEnded = false
  // A `/recompact` typed while a turn ran: compact when the session next goes idle.
  let pending = false
  // Why this turn's `auto` compaction was declined (see `defer` in src/inproc.rs).
  let deferred: string | undefined

  on('session.start', async ($, e, next) => {
    const result = await next(e)
    try {
      // recompact's own headless summarizer and prewarm runs load plugins too.
      if ((await $.env.get('RECOMPACT_INTERNAL')) !== undefined) return result
      interactive = e.isInteractive
      off = (await $.env.get('RECOMPACT_INPROC')) === '0' ? 'RECOMPACT_INPROC=0' : undefined
      reportedId = await $.session.id()
      active = await report($, interactive, off)
    } catch (err) {
      active = false
      $.ui.log(`recompact: the switch in place is off here: ${String(err)}`, { to: 'debug' })
    }
    return result
  }).catch(($, e, next) => next(e))

  on('session.compact', async ($, e, next) => {
    if (!active) return next(e)
    // A subagent's own transcript is not the file recompact reads.
    if (e.agentId !== undefined) return next(e)
    // Ahead of time nothing is installed: the engine's own summary would cost a model request,
    // and the compaction that comes is answered here anyway.
    if (e.trigger === 'precompute') return { skip: 'recompact makes its twin when the compaction comes' }
    // After /clear or /resume the session id changed: the binary's records follow it.
    const id = await $.session.id()
    if (id !== reportedId) {
      reportedId = id
      active = await report($, interactive, off)
      if (!active) return next(e)
    }
    // Declined once inside this turn: decline again without building, until the turn ends.
    if (e.trigger === 'auto' && deferred !== undefined && !(await atWindowEnd($))) return { skip: deferred }
    const stem = `${await home($)}/inproc/work/${id}-${Date.now()}-${seq++}`
    const answer = await buildTwin($, e, stem)
    if (answer?.defer === true && e.trigger === 'auto') {
      // Inside a turn no twin got far enough under the threshold without hiding the turn's
      // recent output; installed, Claude Code would compact again a step later. The next turn
      // boundary compacts instead (Claude Code's threshold fires again before its first request).
      deferred = answer.skip ?? 'recompact: compacts at the next turn boundary'
      return { skip: deferred }
    }
    if (answer?.messages === undefined) {
      const why = answer?.skip ?? 'no twin'
      // recompact's own call (the mark, /recompact) is not worth a summary by the engine;
      // anything else is a compaction the person or the window asked for, so the engine makes it.
      if (e.trigger === 'plugin') return { skip: `recompact: ${why}` }
      $.ui.log(`recompact: ${why}; Claude Code compacts this one itself`, { to: 'debug' })
      return next(e)
    }
    // A row kept by handle goes back as the engine handed it: one whose text differs is read as
    // an edit, and an empty text then reaches the model as "(no content)".
    const engine = new Map((e.messages as readonly Row[]).map(m => [m.handle, m]))
    const messages = (answer.messages as Row[]).map(m => (m.handle !== undefined && engine.get(m.handle)) || m)
    return { messages: messages as never }
  }).catch(($, e, next) => next(e))

  // A typed `/recompact`: dropped here, so no model turn runs, and compacted when the session
  // goes idle, which is at once unless a turn is running. It cannot compact from this hook: the
  // engine refuses a `$.session.compact` from `prompt.submit` ("it would compact under the turn
  // this hook is holding"). Nor from a timer: that call is the plugin's own code, and the engine
  // runs none of this plugin's hooks on it (re-entry), so it would summarize instead.
  on('prompt.*', { text: TYPED } as never, async ($, e, next) => {
    if (next.event !== 'prompt.submit' || !active) return next(e)
    if (isCompacting) return { drop: 'recompact · already compacting' } as never
    pending = true
    const { state } = await $.session.info()
    return {
      drop: state?.status === 'busy' ? 'recompact · compacts in place when this turn ends' : 'recompact · compacting in place',
    } as never
  }).catch(($, e, next) => next(e))

  on('turn.complete', async ($, e, next) => {
    if (e.agentId === undefined) {
      turnEnded = true
      deferred = undefined
    }
    return next(e)
  })

  // The mark, judged when the session goes idle after a turn of the main conversation
  // (`session.state`, heard through the glob). The binary decides from the session's settings
  // and the size; it also starts the prewarm from halfway. `$.session.compact` rejects while a
  // turn runs and in a headless (-p, SDK) session; there the engine's own threshold (`auto`) is
  // the trigger.
  on('session.*', { status: 'idle' } as never, async ($, e, next) => {
    const state = await next(e)
    if (next.event !== 'session.state' || isCompacting || !(turnEnded || pending)) return state
    turnEnded = false
    if (!active) return state
    const id = await $.session.id()
    if (id !== reportedId) {
      reportedId = id
      active = await report($, interactive, off)
      if (!active) return state
    }
    const { context } = await $.session.usage()
    const { transcriptPath } = await $.session.info()
    const due = await callBinary($, 'inproc-due', {
      session_id: id,
      transcript_path: transcriptPath,
      tokens: context.tokens,
      window: context.window,
      pending,
      ...(await engineAuto($)),
    })
    pending = false
    if (due?.compact !== true) return state
    isCompacting = true
    try {
      const r = await $.session.compact({})
      if (r.skip !== undefined) {
        $.ui.log(`recompact: compaction skipped: ${r.skip}`, { to: 'debug' })
      } else if (typeof due.prompt === 'string') {
        // The session ended its turn at a checkpoint to be compacted: tell it to carry on.
        void $.prompt.submit({ text: due.prompt, asUser: true }).catch(() => undefined)
      }
    } catch (err) {
      $.ui.log(`recompact: compaction did not start: ${String(err)}`, { to: 'debug' })
    } finally {
      isCompacting = false
    }
    return state
  }).catch(($, e, next) => next(e))
}
