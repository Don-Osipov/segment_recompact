# segment_recompact

Offline, segment-wise, **structure-preserving** compaction of Claude Code session transcripts.

Claude Code's built-in compaction summarizes the whole conversation into one prose blob at a token
threshold. `segment_recompact` takes a different tack — a retrospective, offline pass over a
session `.jsonl` that:

- **operates on the active path only** (abandoned retry branches and pre-auto-compaction history
  are unreachable on resume, so they are dropped, never resurrected),
- **segments the session by genuine user turn**,
- **keeps every user turn verbatim** (never compressed),
- **collapses each segment's agent turns + tool results into one summary** that Claude writes,
- keeps the most recent *K* turns verbatim for clean resume,
- emits a **shorter, resume-compatible** `.jsonl` — a normal (just smaller) session in a new file.

This fork extends the original tool; the direction (reversible compaction, mechanical-first
compression, an evaluation harness) is laid out in [`docs/ROADMAP.md`](./docs/ROADMAP.md).

A small Rust helper does the deterministic surgery (parsing, segmenting, re-chaining); **Claude is
the summarizer.** It's an ad-hoc, human-in-the-loop procedure, not a turnkey one-command tool — the
value is a disciplined process plus correct structural surgery.

## Install

One line, on macOS or Linux with zsh or bash and Claude Code installed. There is nothing else to
set up, and running it again updates everything:

```bash
curl -fsSL https://raw.githubusercontent.com/Don-Osipov/segment_recompact/main/install.sh | sh
```

It installs the plugin with auto-update on, fetches the prebuilt binary for your platform
(checksum-verified; no Rust needed), and adds a small `claude` function to `~/.zshrc` or `~/.bashrc` that runs claude
through recompact. Aliases like `alias c='claude --model opus'` go through it too. Open a new
terminal and use claude as always:

- Type `/recompact` to compact the current session. It compacts in the background while you
  keep working, then the same claude switches to the compacted copy at the next pause.
- Sessions you expect to run long: type `/recompact on` in them (or start them with
  `claude --auto`). When a turn ends past 500k tokens (140k on Haiku 4.5), that session compacts in
  place and carries on, through as many handoffs as it takes; long autonomous turns are asked to
  reach a checkpoint first. Everything else stays untouched: automatic compaction is off by
  default. Set `RECOMPACT_WINDOW=200k` if your Opus or Sonnet plan has a 200k window.
  In a session with auto-compaction on, Claude Code's own compaction (including the one it runs
  after about an hour idle) yields to recompact. A typed `/compact` still runs Claude Code's.
- On Claude Code 2.1.335 or later, the switch happens inside the running claude: the plugin's
  hooks module answers Claude Code's own compaction (`/compact`, `/recompact`, its threshold, the
  window's end) with recompact's compacted copy, in well under a second with summaries prepared
  ahead. The session keeps its id. `RECOMPACT_INPROC=0` turns this off; older versions use the
  path below, unchanged.
- Background shells, monitors, agents, and scheduled prompts (`/loop`) keep running: claude is
  not restarted, so nothing stops, and their notices arrive in the compacted session.
- Every original transcript a compacted session points at is kept in `~/.claude/recompact/archive`,
  safe from Claude Code's 30-day cleanup, so `recall` reads it back word for word. Where
  claude must be restarted instead (no terminal, or `RECOMPACT_PTY=0`), compaction records them
  and the resumed session starts them again.
- Background jobs (`claude --bg`, agent view) compact in place too, with no setup. Claude Code's
  daemon starts them, not your shell, so recompact opens the job with `claude attach` only for
  the moment of the switch. The job keeps its short id, and its background work keeps running.
  If the switch does not take, the compacted session starts as a new background job with the
  same name, and the old job is stopped.
  An app that shows background jobs in its own terminal, such as Session Board, can do what a
  typed `/recompact` does with `recompact job-compact <job id>`: it compacts now, without a model
  turn, and the job switches to the compacted copy at the next pause.
- Experimental, off by default: with `RECOMPACT_JOBS=1` (in one terminal, or exported in your
  shell startup file), `claude` starts every session as a background job and attaches your
  terminal to it, so switches follow Claude Code's own record of when a turn runs. Your
  terminal's exported variables (direnv's included) reach the session through a settings file
  only you can read. Claude Code tells background sessions never to merge and to open draft
  pull requests; recompact appends a line so your own git rules apply instead. The session
  outlives the terminal: Ctrl+Z returns to your shell, `/exit`
  opens the session list, and `claude stop <id>` ends it (an idle session holds ~430 MB).
  A session picker (`claude --resume` with no id), `--settings`, and `--tmux` run in the
  terminal as before.
- While a session compacts, a progress bar runs under your Claude Code status line, then the
  result for a few seconds. `recompact install` and `recompact update` add it to the status line
  you already have; `recompact uninstall` takes it out.
- `/recompact off` turns it off for that session, `/recompact on 600k` changes its size,
  `/recompact status` shows where it stands, and `/recompact default on` makes it the default for
  new sessions. They answer instantly, without a model turn.

### The switch in place (Claude Code with hooks modules)

Where Claude Code loads plugin hooks modules (2.1.335 and later; seen working on 2.1.335 to 2.1.341),
every compaction recompact makes goes into the running Claude Code process. The plugin's module
(`hooks/inproc.ts`) answers Claude Code's own `session.compact` with recompact's twin. Nothing
restarts: the session keeps its id, and its background shells, monitors, subagents and crons keep
running; a helper started before the compaction still answers SendMessage after it.

- `/recompact` typed: compacts at once, with no model turn (or when the running turn ends).
- `/compact`, and Claude Code's own auto-compaction (its threshold, and the overflow at the end of
  the window): answered with the twin. Inside a turn the twin keeps the turn's newest tool output
  readable and lands at about 45% of the size that triggered it, so Claude Code does not compact
  again a step later; when that cannot be done under 60%, recompact declines until the turn ends.
  At the end of the window it takes the summaries the prewarm already wrote and masks the rest, in
  well under a second; elsewhere it summarizes what the cache lacks.
- The size mark (`/recompact on 600k`, `RECOMPACT_AT`, else 500k; 140k on Haiku 4.5): checked each time
  the session goes idle after a turn, also with Claude Code's `autoCompactEnabled` off. A long
  autonomous turn is asked to reach a checkpoint, is compacted when it ends, and is told to continue.
- From halfway to the mark (or to Claude Code's own threshold, when its auto-compaction is on), the
  summaries are written ahead in the background (the prewarm), so a compaction finds them ready.
- The launcher's handoff, its typed `/recompact`, the PreCompact block and the gateway stand aside for
  such a session. `/recompact status` and `recompact doctor` say which path a session takes and why.
- A compaction record (the twin) is kept in `~/.claude/recompact/twins/`, not in the project folder,
  so `/resume` does not list it. Recall reads it, and the originals stay in the session's own file.
- `RECOMPACT_INPROC=0` turns it off. On a Claude Code without hooks modules, or one that refuses the
  module, nothing changes: the launcher path above runs as before.

Anything removed stays readable through the `recall` tool. `claude -p`, subcommands, and flags the
launcher does not recognize run plain claude. New versions install themselves when claude starts
(the plugin's auto-update); the first run of each version downloads its binary from GitHub, so it
needs network access (or `cargo`). A hook does that download in the background, so a prompt never
waits for it. `recompact update` updates on demand, and `recompact doctor`
checks the whole setup. To undo the shell change: `~/.claude/recompact/bin/recompact uninstall`.

### Installing or updating with an agent

Paste this to Claude (or any coding agent): "Install segment_recompact: follow the agent steps in
https://github.com/Don-Osipov/segment_recompact". The steps, for the agent:

1. Run `curl -fsSL https://raw.githubusercontent.com/Don-Osipov/segment_recompact/main/install.sh | sh`.
   It is non-interactive, idempotent (the same command updates), and safe inside a Claude Code
   session. If piping to `sh` is not allowed, run the steps in `install.sh` one by one.
2. Run `~/.claude/recompact/bin/recompact doctor` and relay its lines. Every line should be `ok` or
   `note`; for a `fix` line, run the command it names, then run doctor again.
3. Tell the user: open a new terminal and start claude as usual. Sessions already running keep the
   old setup until restarted. In sessions they want to run long, `/recompact on`.

Do not edit `~/.zshrc` or Claude Code settings by hand, build from source, or run `recompact shell`
inside a claude session. If doctor reports that the shell file already defines `claude`, ask the
user before changing that definition. To update later: `~/.claude/recompact/bin/recompact update`.

Already have the plugin (for example through a team's settings)? Type `/recompact setup` once
inside claude instead.

If a claude session cannot compact in place, it says why when it starts (at most once a day):
setup not done yet (type `/recompact setup`), a terminal opened before setup (open a new one), or
a shell file that defines `claude` itself. Editors do not go through the shell, so there `/recompact`
compacts and prints a resume command instead. The Claude desktop app has its own way in: see below.

### The Claude desktop app

Where the desktop app's Claude Code loads the plugin's hooks module, its sessions switch in place
as above and the gateway stands aside for them. For an app that does not:

The desktop app runs Claude Code itself, so the launcher cannot switch its sessions, and a restart
would end their background work. `recompact gateway` compacts them in place instead. It sits between
the app and your inference endpoint and forwards every request, except Claude Code's own compaction
request: that one it answers with recompact's twin of the session. The session keeps its process and
its background shells, monitors and agents, and recall reads the twin chain.

It needs the app in third-party mode with a gateway, at an `http://` endpoint:

1. `recompact gateway install --upstream http://127.0.0.1:62896` (your endpoint) starts the gateway
   at login on port 62897. `recompact gateway status` checks it; `recompact update` restarts it.
2. In the app, open Developer → Configure Third-Party Inference…, set the gateway base URL to
   `http://127.0.0.1:62897`, and restart the app.
3. Set `"autoCompactWindow": 600000` (or your `RECOMPACT_AT`) in `~/.claude/settings.json`, so that
   desktop sessions compact at that size. The launcher starts its own sessions with
   `--autocompact auto`, so they still compact on recompact's terms.

The gateway knows which request is the compaction from recompact's PreCompact hook: Claude Code runs
it right before it compacts and puts its output (a single-use marker) into that request. It does not
depend on how Claude Code words or arranges its compaction request.

`/compact` in a desktop session runs recompact too. When recompact cannot make a session smaller,
the request goes on to the endpoint unchanged and Claude Code's own summary applies. The log is
`~/.claude/recompact/gateway.log`.

### Share with a team

Add this to a repository's `.claude/settings.json`. Everyone who trusts the folder gets the
plugin and its updates; each person then types `/recompact setup` once for in-place compaction:

```json
{
  "extraKnownMarketplaces": {
    "segment-recompact": {
      "source": { "source": "git", "url": "https://github.com/Don-Osipov/segment_recompact.git" },
      "autoUpdate": true
    }
  },
  "enabledPlugins": { "segment-recompact@segment-recompact": true }
}
```

### Manual install and development

```bash
claude plugin marketplace add https://github.com/Don-Osipov/segment_recompact.git
claude plugin install segment-recompact@segment-recompact
recompact install        # inside claude, the plugin's bin/ is on PATH; or /recompact setup
```

`bin/recompact` is a launcher script: it runs `target/release/recompact` when you have built one
(`cargo build --release` in `plugins/segment_recompact`), and otherwise downloads the release
binary for the plugin's version into `~/.claude/recompact/bin`. Every version bump merged to
`main` publishes that release. For development, add the marketplace as a local path
(`claude plugin marketplace add /path/to/segment_recompact`) so edits apply without reinstalling.
`recompact version` prints the running version.

## How it works

```
recompact continue <session> --threshold 150000 --summarize-with haiku   # hands-off: plan, summarize, verify
recompact assemble <session.jsonl> --mode mask                            # zero-cost: mask bulky tool output
recompact extract  <session.jsonl> → worksheet; you write summaries.json; recompact assemble … → twin
recompact verify   <twin.jsonl> --source <session.jsonl>
recompact recall   --query "words" | <id>                                 # read back anything removed
```

A compacted twin:

- keeps every user turn, including messages typed mid-turn, verbatim;
- keeps the last turn verbatim up to a tail budget, and summarizes or masks older agent work;
- carries, beneath each summary, the files it changed, its errors verbatim, and the identifiers
  later turns still use, chosen by code from the session's future rather than by the summarizer;
- drops stale harness ceremony and persisted thinking, which Claude Code re-creates or strips anyway;
- ends with an orientation note: a mechanical brief of where the work stood (files, commits, PRs,
  the last check and its result, the most recent asks) and the user's standing instructions quoted
  verbatim. A SessionStart hook adds the compaction's age and the repo's drift since.

Everything removed stays addressable. Each summary footer and each marker carries an 8-character id
that the `recall` MCP tool resolves across every project directory, and `recall(query=…)` searches
the originals behind a session's whole compaction lineage. A query ranks records by the rarity of
the words they hold, marks a hit that is the answer to an earlier recall, and says when a later
record changed the file a hit is about. `recall(file=…)` lists every read, edit and write of one
file, oldest first.

A resumed session rarely asks. So each twin is written with an index of the exact values its
source held and it no longer shows (`.recompact-push-<id>.json`, next to the twin), and two hooks
read it. When your message names one of them, or a tool call's input names a commit, an id, a
figure or a link the twin no longer shows, the hook adds the verbatim line around it and the
recall id of the removed record: at most 1,500 characters, once per item in a session, and
nothing when nothing matches. It never blocks a call. `RECOMPACT_PUSH=0` turns it off, and
`recompact push show <twin.jsonl> --prompt "…"` prints what a message would add.

Sizes are what the model is sent: visible text at the session model's measured tokenizer ratio,
plus system and tool overhead. (The raw record size overstates a resumed twin by a median 3.6x.)

## Measuring it

`recompact eval` scores how well Claude carries on from a twin, on your own past sessions. It cuts
a long session at a past user turn, builds the twin of everything before the cut, and compares
what the resumed model does with what really happened next.

```
recompact eval points                          # once: choose cut points, keep a copy of each
recompact eval run --arm full --original       # the ceiling: resume the full history
recompact eval run --arm v1.12                 # the twin this version builds
recompact eval run --arm big --target 200k --tier0    # a candidate, free check
recompact eval report                          # each arm, and each against the first
```

Each point gets three scores: the details the next turns used that the context still shows (no
model call); whether the resumed model names the files it changed and the last check's result;
and whether its first action, given the real next message, matches the real one. That action is
recorded by a hook that denies it and stops the run, so nothing the model proposes executes.
The first score is free and exact, so use it after every change to what a twin keeps
(`--tier0`). The two model scores cost about $2 a point for a twin arm at list prices, more for
the full history; their first-action score is noisy, so compare arms over many points.

## Safety

- The original session file is **never modified** — opened read-only; output is create-new-only in
  the same project dir, and `verify` checksums the original to prove it. Rollback is deleting the
  new file.
- The assembled file strips stale `usage` metadata so `/context` reports the compacted size, not
  the original's.

## Caveats (read before relying on it)

- **Reverse-engineered format.** It reads/writes Claude Code's `.jsonl` internals, which are
  undocumented and change across versions. Re-verify after a Claude Code update.
- **`/context` reads `usage`, not a re-tokenization.** The helper strips `usage` from emitted
  records so the compacted session reports its true (small) size; if a future format change moves
  where the meter reads from, this may need updating.
- **Resume from a real terminal, not the VSCode extension picker.** The extension's session picker
  only lists sessions it created, so an externally-built compacted session won't appear there. Use
  `claude --resume <newId>` in a standalone terminal.
- **Human-in-the-loop.** Claude writes the summaries during the run; quality depends on the model
  and the rubric. The most-recent *K* turns are kept verbatim to hedge recent-context fidelity.

## Layout

```
segment_recompact/                         # marketplace repo
├── .claude-plugin/marketplace.json
└── plugins/segment_recompact/             # the plugin
    ├── .claude-plugin/plugin.json
    ├── skills/recompact/SKILL.md          # the /recompact skill
    ├── src/lib.rs + src/main.rs           # the helper (all subcommands)
    ├── tests/                             # integration suite, one file per phase
    ├── hooks/hooks.json                   # Setup hook: cargo build on install
    └── bin/                               # built binary lands here (gitignored)
```

## License

Copyright © Stephen Roylance.
