import { expect, test } from 'claude-code/testing'

// The hooks module against a mocked engine and a mocked binary: what it reports, when it stands
// aside, and what it never does (speak as the person, compact twice, keep a record it cannot honour).

const MiB = 1024 * 1024
const KICK = 'Continue the work from where you left off'

type Run = { argv: string[]; stdin: any; timeoutMs?: number }
type Bin = { exitCode: number; stdout?: string } | 'reject'

function world(on: any, opts: { interactive?: boolean; engineAuto?: boolean; version?: string } = {}) {
  const w = {
    id: 'S1',
    status: 'idle' as 'idle' | 'busy',
    version: opts.version ?? '2.1.341',
    engineAuto: opts.engineAuto ?? false,
    runs: [] as Run[],
    writes: [] as { path: string; size: number }[],
    removes: [] as string[],
    submits: [] as any[],
    engineCompacts: [] as any[],
    files: new Map<string, string>(),
    // What the binary answers, by hook name or `inproc-twin`.
    bin: {} as Record<string, (input: any, argv: string[]) => Bin>,
    // What Claude Code's own compaction does with the module's `$.session.compact`.
    compact: (_e: any): any => ({ skip: 'engine' }),
    hooks(name: string) {
      return w.runs.filter(r => r.argv[1] === 'hook' && r.argv[2] === name)
    },
  }
  on('env.get', (_: any, e: any) => ({ value: ({ HOME: '/h', RECOMPACT_HOME: '/rh' } as any)[e.name] }))
  on('ui.log', () => ({ value: undefined }))
  on('process.hookEnv', () => ({ value: { CLAUDE_PID: '777' } }))
  on('process.run', (_: any, e: any) => {
    const argv = [...e.argv]
    const stdin = e.init?.stdin === undefined ? undefined : JSON.parse(e.init.stdin)
    w.runs.push({ argv, stdin, timeoutMs: e.init?.timeoutMs })
    const name = argv[1] === 'hook' ? argv[2] : argv[1]
    const answer = w.bin[name]?.(stdin, argv) ?? { exitCode: 1 }
    if (answer === 'reject') throw new Error(`cannot start ${argv[0]}`)
    return { value: { exitCode: answer.exitCode, stdout: answer.stdout ?? '', stderr: '' } }
  })
  on('session.id', () => ({ value: w.id }))
  on('session.info', () => ({ value: { transcriptPath: '/p/t.jsonl', state: { status: w.status } } }))
  on('session.version', () => ({ value: { version: w.version } }))
  on('session.usage', () => ({
    value: {
      context: {
        window: 200_000,
        tokens: 1000,
        breakdown: { isAutoCompactEnabled: w.engineAuto, autoCompactThreshold: 160_000 },
      },
    },
  }))
  on('session.start', () => ({ cwd: '/p' }))
  on('session.compact', (_: any, e: any) => {
    w.engineCompacts.push(e)
    return w.compact(e)
  })
  on('turn.complete', () => ({ text: 'done' }))
  on('session.state', (_: any, e: any) => ({ status: e.status }))
  on('fs.write', (_: any, e: any) => {
    if (e.text.length > 4 * MiB) throw new Error('EFBIG: one write holds 4 MiB at most')
    w.writes.push({ path: e.path, size: e.text.length })
    w.files.set(e.path, e.text)
    return { value: undefined }
  })
  on('fs.remove', (_: any, e: any) => {
    w.removes.push(e.path)
    return { value: undefined }
  })
  on('fs.stat', (_: any, e: any) => {
    const f = w.files.get(e.path)
    if (f === undefined) throw new Error(`stat failed: ENOENT`)
    return { value: { kind: 'file', size: f.length, mtimeMs: 0, isLink: false, version: 1 } }
  })
  on('fs.read', (_: any, e: any) => {
    const f = w.files.get(e.path) ?? ''
    return { value: f.slice(e.offset ?? 0, (e.offset ?? 0) + (e.length ?? f.length)) }
  })
  on('prompt.submit', (_: any, e: any) => {
    w.submits.push(e)
    return { text: e.text }
  })
  w.bin['inproc-start'] = input => ({
    exitCode: 0,
    stdout: JSON.stringify({ active: input.disabled === undefined, why: input.disabled ?? '', pid: 4242 }),
  })
  return w
}

async function start($: any, interactive = true) {
  await $.session.start({ cwd: '/p', isInteractive: interactive, surface: interactive ? 'terminal' : null })
}

async function endTurn($: any) {
  await $.turn.complete({ answer: 'done', durationMs: 1, isAborted: false, turnId: 't', reason: 'end_turn' })
  await $.session.state({ status: 'idle' })
}

const rows = (n: number) =>
  Array.from({ length: n }, (_, i) => ({ role: i % 2 ? 'assistant' : 'user', handle: `h-${String(i).padStart(32, '0')}`, text: 'x', toolUses: [] }))

test('a headless session with Claude Code auto-compaction off is reported as such and passes every compaction on', async ($, on) => {
  const w = world(on, { engineAuto: false })
  // The binary decides from what it is told (tests/inproc_safety.rs); here it says off.
  w.bin['inproc-start'] = input => ({
    exitCode: 0,
    stdout: JSON.stringify({ active: !(input.interactive === false && input.engine_auto !== true), pid: 4242 }),
  })
  await start($, false)
  expect(w.hooks('inproc-start')[0].stdin).toMatchObject({ interactive: false, engine_auto: false })
  await $.session.compact({ trigger: 'manual', messages: rows(4) } as never)
  expect(w.engineCompacts.length).toBe(1)
  expect(w.runs.some(r => r[1 as never] === 'inproc-twin' || r.argv[1] === 'inproc-twin')).toBe(false)
})

test('a $.session.compact the engine refuses turns the switch off and the old path runs', async ($, on) => {
  const w = world(on)
  w.bin['inproc-due'] = () => ({ exitCode: 0, stdout: JSON.stringify({ compact: true, kick: false }) })
  w.compact = () => {
    throw new Error('$.session.compact: not available in a headless (-p / SDK) session yet')
  }
  await start($)
  expect(w.hooks('inproc-start')[0].stdin.disabled).toBeUndefined()
  await endTurn($)
  const reports = w.hooks('inproc-start')
  expect(reports.length).toBe(2)
  expect(String(reports[1].stdin.disabled)).toContain('refused $.session.compact')
  // From now on Claude Code compacts by itself, and a typed /recompact reaches the binary's hook.
  w.compact = () => ({ skip: 'engine' })
  await $.session.compact({ trigger: 'manual', messages: rows(4) } as never)
  expect(w.runs.some(r => r.argv[1] === 'inproc-twin')).toBe(false)
  const typed = await $.prompt.submit({ text: '/recompact', wait: true, origin: { kind: 'person' } } as never)
  expect((typed as any).drop).toBeUndefined()
  // After /clear the new session is reported off too.
  w.id = 'S2'
  await $.session.compact({ trigger: 'manual', messages: rows(4) } as never)
  expect(String(w.hooks('inproc-start')[2].stdin.disabled)).toContain('refused $.session.compact')
})

test('a refusal while a turn runs (the person typed) is retried at the next idle, without a continue prompt', async ($, on) => {
  const w = world(on)
  let n = 0
  w.bin['inproc-due'] = input => ({ exitCode: 0, stdout: JSON.stringify({ compact: true, kick: n++ === 0, prompt: KICK, pending: input.pending }) })
  w.compact = () => {
    w.status = 'busy'
    throw new Error('rejects while a turn runs')
  }
  await start($)
  await endTurn($)
  expect(w.hooks('inproc-start').length).toBe(1)
  expect(w.submits.length).toBe(0)
  w.status = 'idle'
  w.compact = () => ({ skip: 'engine' })
  await $.session.state({ status: 'idle' } as never)
  expect(w.hooks('inproc-due')[1].stdin.pending).toBe(true)
})

test('a second report that gets no answer removes the record and is made again at the next idle', async ($, on) => {
  const w = world(on)
  await start($)
  // /clear, and the binary does not answer (an update whose binary is not fetched yet).
  w.id = 'S2'
  w.bin['inproc-start'] = () => ({ exitCode: 0, stdout: '' })
  await $.session.compact({ trigger: 'manual', messages: rows(4) } as never)
  expect(w.removes).toContain('/rh/inproc/pids/4242.json')
  expect(w.engineCompacts.length).toBe(1)
  // A typed /recompact is not promised in place: it reaches the binary's own hook.
  const typed = await $.prompt.submit({ text: '/recompact', wait: true, origin: { kind: 'person' } } as never)
  expect((typed as any).drop).toBeUndefined()
  // The binary is back: the next idle reports again, and the switch is on.
  w.bin['inproc-start'] = () => ({ exitCode: 0, stdout: JSON.stringify({ active: true, pid: 4242 }) })
  const before = w.hooks('inproc-start').length
  await $.session.state({ status: 'idle' } as never)
  expect(w.hooks('inproc-start').length).toBe(before + 1)
  const again = await $.prompt.submit({ text: '/recompact', wait: true, origin: { kind: 'person' } } as never)
  expect((again as any).drop).toBeDefined()
})

test('loaded mid-session (/reload-plugins) with no binary: the old record goes, nothing is promised', async ($, on) => {
  const w = world(on)
  w.bin['inproc-start'] = () => ({ exitCode: 0, stdout: '' })
  const typed = await $.prompt.submit({ text: '/recompact', wait: true, origin: { kind: 'person' } } as never)
  expect((typed as any).drop).toBeUndefined()
  expect(w.removes).toContain('/rh/inproc/pids/777.json')
})

test('below the floor version the module reports itself off', async ($, on) => {
  const w = world(on, { version: '2.1.334' })
  await start($)
  expect(String(w.hooks('inproc-start')[0].stdin.disabled)).toContain('older than 2.1.335')
  await $.session.compact({ trigger: 'manual', messages: rows(4) } as never)
  expect(w.engineCompacts.length).toBe(1)
})

test('the floor version and newer builds are on', async ($, on) => {
  const w = world(on, { version: '2.1.335-dev.20261201.t101500.sha1a2b3c4' })
  await start($)
  expect(w.hooks('inproc-start')[0].stdin.disabled).toBeUndefined()
})

test('the build waits two minutes at most; a call refused at once turns the switch off', async ($, on) => {
  const w = world(on)
  w.bin['inproc-twin'] = () => 'reject'
  await start($)
  await $.session.compact({ trigger: 'manual', messages: rows(4) } as never)
  const build = w.runs.find(r => r.argv[1] === 'inproc-twin')!
  expect(build.timeoutMs).toBe(120_000)
  expect(w.engineCompacts.length).toBe(1)
  expect(String(w.hooks('inproc-start')[1].stdin.disabled)).toContain('refused')
})

test('the continue prompt comes from the plugin, never as the person, and only when the binary asks for it', async ($, on) => {
  const w = world(on)
  let kick = false
  w.bin['inproc-due'] = () => ({ exitCode: 0, stdout: JSON.stringify({ compact: true, kick, prompt: kick ? KICK : null }) })
  w.compact = () => ({ messages: [{ role: 'user', text: 'twin', toolUses: [] }] })
  await start($)
  await endTurn($)
  expect(w.submits.length).toBe(0)
  kick = true
  await endTurn($)
  await $.session.state({ status: 'idle' } as never)
  expect(w.submits.length).toBe(1)
  expect(w.submits[0].text).toBe(KICK)
  expect(w.submits[0].origin?.asUser).toBeUndefined()
})

test('a request already answered by Claude Code compaction is not compacted again; an agent that asked is still told to continue', async ($, on) => {
  const w = world(on)
  w.bin['inproc-due'] = () => ({ exitCode: 0, stdout: JSON.stringify({ compact: false, kick: true, prompt: KICK }) })
  await start($)
  await endTurn($)
  expect(w.engineCompacts.length).toBe(0)
  expect(w.submits.map(s => s.text)).toEqual([KICK])
})

test('a /recompact typed in a turn that Claude Code compacted in place is not compacted again at idle', async ($, on) => {
  const w = world(on)
  w.status = 'busy'
  w.bin['inproc-twin'] = (_input, argv) => {
    const out = argv[argv.indexOf('--out') + 1]
    w.files.set(out, JSON.stringify({ messages: [{ role: 'user', text: 'twin', toolUses: [] }] }))
    return { exitCode: 0 }
  }
  w.bin['inproc-due'] = input => ({ exitCode: 0, stdout: JSON.stringify({ compact: input.pending === true }) })
  await start($)
  const typed = await $.prompt.submit({ text: '/recompact', wait: true, origin: { kind: 'person' } } as never)
  expect((typed as any).drop).toContain('when this turn ends')
  const r = await $.session.compact({ trigger: 'auto', messages: rows(4) } as never)
  expect((r as any).messages.length).toBe(1)
  w.status = 'idle'
  await endTurn($)
  expect(w.hooks('inproc-due')[0].stdin.pending).toBe(false)
})

test('the engine rows of a long session go to the binary in parts no write refuses', async ($, on) => {
  const w = world(on)
  w.bin['inproc-twin'] = () => ({ exitCode: 1 })
  await start($)
  await $.session.compact({ trigger: 'manual', messages: rows(80_000) } as never)
  const build = w.runs.find(r => r.argv[1] === 'inproc-twin')!
  expect(build).toBeDefined()
  const parts = Number(build.argv[build.argv.indexOf('--handles-parts') + 1])
  expect(parts).toBeGreaterThan(1)
  const written = w.writes.filter(x => x.path.includes('.handles.json.'))
  expect(written.length).toBe(parts)
  expect(Math.max(...written.map(x => x.size))).toBeLessThanOrEqual(3 * MiB)
  const whole = Array.from({ length: parts }, (_, i) => w.files.get(written[i].path)).join('')
  expect(JSON.parse(whole).length).toBe(80_000)
  // The engine compacted this one itself (the binary made no twin), and the session is still on.
  expect(w.engineCompacts.length).toBe(1)
  expect(w.hooks('inproc-start').length).toBe(1)
})
