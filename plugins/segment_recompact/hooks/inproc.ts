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
// path runs exactly as before. The record says in place only while this module can act: below
// the floor version, headless with Claude Code's auto-compaction off, after the engine refused a
// call the switch needs, or when the binary did not answer, it says off or is removed, and the
// old path runs again.
//
// Triggers:
//   - `/recompact` typed: compacted here, between turns, with no model turn;
//   - `/compact` (`manual`) and Claude Code's own `auto` (its threshold, and the overflow at the
//     window's end): answered with the twin. At the window's end it must be fast, so it takes the
//     summaries the prewarm wrote and masks the rest; elsewhere what the cache lacks is summarized;
//   - recompact's own mark (`/recompact on 600k`, RECOMPACT_AT, the default size): judged by the
//     binary when the session goes idle after a turn (`recompact hook inproc-due`), so it works
//     with Claude Code's auto-compaction off. A long autonomous turn is asked to checkpoint (the
//     PostToolUse hook), compacted when it ends, and told to continue, in a message from the
//     plugin, never as the person's words.
//
// RECOMPACT_INPROC=0       off: every compaction passes through, the launcher path runs.
// RECOMPACT_INPROC_ARGS    extra arguments for `recompact inproc-twin` (`--summarize-with mask`).
// RECOMPACT_INPROC_KEEP=1  keep the files the hook exchanges with the binary (debugging).
//
// Only events every build with hooks modules knows are hooked by name: one name a build does not
// know refuses the whole module (2.1.300 refused it over `session.state`). Newer events are heard
// through globs and picked by `next.event`. `$` goes only to functions declared at the top of
// this file (the module compiler's rule), so the module's state is an object they are handed.

// One `$.fs.read` or `$.fs.write` moves 4 MiB at most.
const IO_CHUNK = 3 * 1024 * 1024
const LOG_MAX = 256 * 1024
// The first Claude Code seen with every call this module makes (docs/INPROC.md, "Shipping").
const FLOOR = [2, 1, 335]
// How long a compaction waits for its twin; the binary stops summarizing before this
// (`inproc-twin --budget-secs`, 90 by default) and masks what is left.
const BUILD_TIMEOUT_MS = 120_000
const TYPED = ['/recompact', '/segment-recompact:recompact']

type Row = { role: string; handle?: string; toolResults?: unknown[] }
type Answer = { messages?: unknown[]; skip?: string; defer?: boolean; twin?: string; generation?: number }

// What the module knows of this claude, and what is under way.
type State = {
  active: boolean
  interactive?: boolean
  // The session id the last report named.
  reportedId: string
  // No report stands for this session yet: the module was loaded mid-session
  // (`/reload-plugins`), or the last report got no answer. The next hook reports first.
  needsReport: boolean
  // Why the switch is off for this whole claude, whatever the session (survives /clear).
  off?: string
  // This claude's pid, as the binary recorded it: its record is `inproc/pids/<pid>.json`.
  pid?: string
  // recompact's own headless summarizer and prewarm runs load plugins too; they never switch.
  internal?: boolean
  seq: number
  isCompacting: boolean
  turnEnded: boolean
  // A `/recompact` typed while a turn ran: compact when the session next goes idle.
  pending: boolean
}

function debug($: any, text: string): void {
  void Promise.resolve()
    .then(() => $.ui.log(`recompact: ${text}`, { to: 'debug' }))
    .catch(() => undefined)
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

function belowFloor(version: string): boolean {
  const m = /^(\d+)\.(\d+)\.(\d+)/.exec(version)
  if (m === null) return false
  for (let i = 0; i < 3; i++) {
    const v = Number(m[i + 1])
    if (v !== FLOOR[i]) return v < FLOOR[i]
  }
  return false
}

// Write `text` to `path`, or to `path.0`, `path.1`, … when one write cannot hold it; answers how
// many parts (0: one file at `path`). The text is ASCII, so a cut never splits a character.
async function writeParts($: any, path: string, text: string): Promise<number> {
  if (text.length <= IO_CHUNK) {
    await $.fs.write(path, text)
    return 0
  }
  let n = 0
  for (let at = 0; at < text.length; at += IO_CHUNK) {
    await $.fs.write(`${path}.${n++}`, text.slice(at, at + IO_CHUNK))
  }
  return n
}

async function removeQuietly($: any, path: string): Promise<void> {
  await $.fs.remove(path).catch(() => undefined)
}

// Build the twin in the binary and read its answer. Rejects when a call the switch needs is
// refused (or the build outlasts its wait); answers undefined when the binary made no twin.
async function buildTwin($: any, e: any, stem: string): Promise<Answer | undefined> {
  const { transcriptPath } = await $.session.info()
  if (transcriptPath === '') return undefined
  const rows = (e.messages as readonly Row[]).map(m => ({
    role: m.role,
    handle: m.handle,
    hasToolResults: (m.toolResults?.length ?? 0) > 0,
  }))
  const ascii = JSON.stringify(rows).replace(/[^\x00-\x7f]/g, c => `\\u${c.charCodeAt(0).toString(16).padStart(4, '0')}`)
  const parts = await writeParts($, `${stem}.handles.json`, ascii)
  const extra = ((await $.env.get('RECOMPACT_INPROC_ARGS')) ?? '').split(' ').filter(Boolean)
  // The window and the size the engine last reported: at the end of the window the binary builds
  // the twin from the prewarmed summaries alone, so the overflow is answered at once.
  const { context } = await $.session.usage()
  const sizes = ['--window', String(context.window), '--context-tokens', String(context.tokens ?? 0)]
  const started = Date.now()
  const keep = (await $.env.get('RECOMPACT_INPROC_KEEP')) === '1'
  try {
    const ran = await $.process.run(
      [
        `${$.plugin.root}/bin/recompact`,
        'inproc-twin',
        transcriptPath,
        '--handles',
        `${stem}.handles.json`,
        ...(parts > 0 ? ['--handles-parts', String(parts)] : []),
        '--out',
        `${stem}.out.json`,
        '--trigger',
        e.trigger,
        ...sizes,
        ...extra,
      ],
      { timeoutMs: BUILD_TIMEOUT_MS },
    )
    // The log is for debugging only: it must never fail a twin the binary already recorded.
    const log = `trigger ${e.trigger} exit ${ran.exitCode} ms ${Date.now() - started}\n${String(ran.stderr).slice(-LOG_MAX)}`
    await $.fs.write(`${stem}.log`, log).catch(() => undefined)
    if (ran.exitCode !== 0) return undefined
    const { size } = await $.fs.stat(`${stem}.out.json`)
    let body = ''
    for (let offset = 0; offset < size; offset += IO_CHUNK) {
      body += await $.fs.read(`${stem}.out.json`, { offset, length: Math.min(IO_CHUNK, size - offset) })
    }
    try {
      return JSON.parse(body) as Answer
    } catch {
      return undefined
    }
  } finally {
    if (!keep) {
      const inputs = parts > 0 ? Array.from({ length: parts }, (_, i) => `${stem}.handles.json.${i}`) : [`${stem}.handles.json`]
      for (const p of inputs) await removeQuietly($, p)
      await removeQuietly($, `${stem}.out.json`)
    }
  }
}

async function isInternal(s: State, $: any): Promise<boolean> {
  s.internal ??= (await $.env.get('RECOMPACT_INTERNAL')) !== undefined
  return s.internal
}

// A record says in place while this module cannot act: remove it, so the binary's own hooks
// take the old path again (a session's record counts only while its claude's record stands).
async function dropRecord(s: State, $: any): Promise<void> {
  try {
    const pid = s.pid ?? (await $.process.hookEnv()).CLAUDE_PID
    if (pid !== undefined && pid !== '') await removeQuietly($, `${await home($)}/inproc/pids/${pid}.json`)
  } catch {
    // No pid to name: nothing was recorded for it either.
  }
}

// Tell the binary which session this claude runs and whether it switches in place.
async function report(s: State, $: any, why?: string): Promise<void> {
  let answer: any
  try {
    const id = await $.session.id()
    s.reportedId = id
    const { transcriptPath } = await $.session.info()
    const { version } = await $.session.version()
    const { context } = await $.session.usage()
    if (why === undefined && belowFloor(version)) {
      why = `Claude Code ${version} is older than ${FLOOR.join('.')}, the first build seen with every call the switch in place makes`
    }
    answer = await callBinary($, 'inproc-start', {
      session_id: id,
      transcript_path: transcriptPath,
      version,
      interactive: s.interactive,
      disabled: why,
      window: context.window,
      ...(await engineAuto($)),
    })
  } catch (err) {
    debug($, `the report to the binary failed: ${String(err)}`)
    answer = undefined
  }
  if (answer === undefined) {
    s.active = false
    s.needsReport = true
    await dropRecord(s, $)
    return
  }
  if (answer.pid !== undefined && answer.pid !== null) s.pid = String(answer.pid)
  s.active = answer.active === true
  s.needsReport = false
}

// The engine refused a call the switch needs: off for this claude, and the old path runs.
async function disable(s: State, $: any, why: string): Promise<void> {
  s.off = why
  s.active = false
  debug($, `the switch in place is off here: ${why}`)
  await report(s, $, why)
}

// Report again when the session changed (/clear, /resume) or no report stands yet.
async function ensureReported(s: State, $: any): Promise<string> {
  const id = await $.session.id()
  if (await isInternal(s, $)) {
    s.active = false
    return id
  }
  if (s.needsReport || id !== s.reportedId) await report(s, $, s.off)
  return id
}

// The message that tells a session cut off at a checkpoint or at the window's end to go on. It
// comes from the plugin, framed as its message: recompact never speaks as the person.
function carryOn($: any, prompt: unknown): void {
  if (typeof prompt === 'string') void $.prompt.submit({ text: prompt }).catch(() => undefined)
}

async function onIdle(s: State, $: any): Promise<void> {
  if (!(s.turnEnded || s.pending || s.needsReport)) return
  const ended = s.turnEnded
  s.turnEnded = false
  const id = await ensureReported(s, $)
  if (!s.active || !(ended || s.pending)) return
  const { context } = await $.session.usage()
  const { transcriptPath } = await $.session.info()
  const due = await callBinary($, 'inproc-due', {
    session_id: id,
    transcript_path: transcriptPath,
    tokens: context.tokens,
    window: context.window,
    pending: s.pending,
    ...(await engineAuto($)),
  })
  if (due === undefined) return
  s.pending = false
  if (due.compact !== true) {
    // Claude Code's own compaction already answered a queued request in this turn: only an
    // agent that asked to be told to continue is.
    if (due.kick === true) carryOn($, due.prompt)
    return
  }
  s.isCompacting = true
  try {
    const r = await $.session.compact({})
    if (r.skip !== undefined) {
      debug($, `compaction skipped: ${r.skip}`)
    } else if (due.kick === true) {
      carryOn($, due.prompt)
    }
  } catch (err) {
    // A turn that started meanwhile (the person typed) is no refusal of the call: compact at the
    // next idle, without telling anyone to continue. Any other refusal means this claude does
    // not grant the call (a headless session): the old path runs from now on.
    const info = await $.session.info().catch(() => undefined)
    if (info?.state?.status === 'busy') {
      s.pending = true
      debug($, `compaction did not start (a turn is running); it goes at the next idle: ${String(err)}`)
    } else {
      await disable(s, $, `Claude Code refused $.session.compact: ${String(err)}`)
    }
  } finally {
    s.isCompacting = false
  }
}

export const register: Register = on => {
  const s: State = {
    active: false,
    reportedId: '',
    needsReport: true,
    seq: 0,
    isCompacting: false,
    turnEnded: false,
    pending: false,
  }

  on('session.start', async ($, e, next) => {
    const result = await next(e)
    try {
      if (await isInternal(s, $)) return result
      s.interactive = e.isInteractive
      s.off = (await $.env.get('RECOMPACT_INPROC')) === '0' ? 'RECOMPACT_INPROC=0' : undefined
      await report(s, $, s.off)
    } catch (err) {
      s.active = false
      debug($, `the switch in place is off here: ${String(err)}`)
    }
    return result
  }).catch(($, e, next) => next(e))

  on('session.compact', async ($, e, next) => {
    // A subagent's own transcript is not the file recompact reads; with no rows from the
    // engine there is nothing to answer by handle.
    if (e.agentId !== undefined || !Array.isArray(e.messages)) return next(e)
    // After /clear or /resume the session id changed: the binary's records follow it.
    const id = await ensureReported(s, $)
    if (!s.active) return next(e)
    // Ahead of time nothing is installed: the engine's own summary would cost a model request,
    // and the compaction that comes is answered here anyway.
    if (e.trigger === 'precompute') return { skip: 'recompact makes its twin when the compaction comes' }
    const stem = `${await home($)}/inproc/work/${id}-${Date.now()}-${s.seq++}`
    const started = Date.now()
    let answer: Answer | undefined
    try {
      answer = await buildTwin($, e, stem)
    } catch (err) {
      // Out of time: Claude Code compacts this one. Any other refusal is a call this claude
      // does not grant the switch: the old path runs from now on.
      if (Date.now() - started < BUILD_TIMEOUT_MS - 2_000) {
        await disable(s, $, `a call the switch needs was refused: ${String(err)}`)
      } else {
        debug($, `no twin within ${BUILD_TIMEOUT_MS / 1000} s; Claude Code compacts this one itself`)
      }
      return next(e)
    }
    if (answer?.defer === true && e.trigger === 'auto') {
      // Inside a turn no twin got far enough under the threshold without hiding the turn's
      // recent output; installed, Claude Code would compact again a step later. The next turn
      // boundary compacts instead (Claude Code's threshold fires again before its first request).
      // The binary remembers the decline and repeats it without building, except at the
      // window's end, which only it can see (the output that overflowed is in no usage).
      return { skip: answer.skip ?? 'recompact: compacts at the next turn boundary' }
    }
    if (answer?.messages === undefined) {
      const why = answer?.skip ?? 'no twin'
      // recompact's own call (the mark, /recompact) is not worth a summary by the engine;
      // anything else is a compaction the person or the window asked for, so the engine makes it.
      if (e.trigger === 'plugin') return { skip: `recompact: ${why}` }
      debug($, `${why}; Claude Code compacts this one itself`)
      return next(e)
    }
    // A `/recompact` typed in this turn is answered by this compaction.
    if (e.trigger !== 'plugin') s.pending = false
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
  // runs none of this plugin's hooks on it (re-entry), so it would summarize instead. Where the
  // module cannot act, the prompt goes on to the binary's own hook, which answers by the record.
  on('prompt.*', { text: TYPED } as never, async ($, e, next) => {
    if (next.event !== 'prompt.submit') return next(e)
    if (s.needsReport) await ensureReported(s, $)
    if (!s.active) return next(e)
    if (s.isCompacting) return { drop: 'recompact · already compacting' } as never
    s.pending = true
    const { state } = await $.session.info()
    return {
      drop: state?.status === 'busy' ? 'recompact · compacts in place when this turn ends' : 'recompact · compacting in place',
    } as never
  }).catch(($, e, next) => next(e))

  on('turn.complete', async ($, e, next) => {
    if (e.agentId === undefined) {
      s.turnEnded = true
    }
    return next(e)
  })

  // The mark, judged when the session goes idle after a turn of the main conversation
  // (`session.state`, heard through the glob). The binary decides from the session's settings
  // and the size; it also starts the prewarm from halfway. A report that got no answer is made
  // again here.
  on('session.*', { status: 'idle' } as never, async ($, e, next) => {
    const state = await next(e)
    if (next.event !== 'session.state' || s.isCompacting) return state
    try {
      await onIdle(s, $)
    } catch (err) {
      debug($, `the idle check failed: ${String(err)}`)
    }
    return state
  }).catch(($, e, next) => next(e))
}
