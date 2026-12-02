# Using equipe

The commands and console features in detail. For a first look, start with the
[README](../README.md); for how it is built, [ARCHITECTURE.md](ARCHITECTURE.md).

## Commands

| Command | What it does |
|---|---|
| `equipe` | **The squad console**, from any folder. The first time it sets up your squad in under a minute — no repository needed; after that it opens the squad of the project you're in, else the one you used last (`--squad <name>` picks one), and in a repository no squad has it asks once whether to add it (`n` is remembered). Then: **one conversation with the PM, and the work as tickets.** On the left, the PM, then every ticket by where it stands — waiting for you, in progress, to do, done — then the team; on the right, what's open. Tell the PM what you want — it answers what's quick and puts the rest on tickets (its own work too, so it's never out of reach), equipe hands each to its owner, engineers work on their own branches and hand the work in. Open a ticket (Tab, or a click) to see its work and steer it as it goes; `/accept` or `/reopen` it (Ctrl-B shows the board). `@name` talks to someone directly — the PM hears about it. In **auto** mode members install, build and test inside a sandbox around their worktree; anything beyond — a push, a deploy — waits for your answer: `y` (or `a`) allows it once, `A` always, `n` declines (`/mode` switches between read-only, ask me, auto and full access). **The squad lives in a background daemon** — leave, or close the terminal, and it keeps working; run `equipe` again to come back |
| `equipe browser` | **One Chrome for the whole squad, signed in once.** equipe runs a Google Chrome of its own on this Mac — an ordinary one as sites see it — and `equipe browser` opens a window in it where **you** sign in, or sign up, wherever the squad should work: Google, GitHub, Vercel, PostHog… Once is enough: every member works in that Chrome, each conversation in a window of its own that sees only its own tabs and the popups it opened, signed in as you — no copies of your sign-ins, nothing to repeat per member. Members' windows open behind what you're doing and work minimized; each glows in the member's colour with its name at the foot, and outlines what it clicks or types into. They ask you before creating accounts, accepting terms, paying or deleting anything, and leave passwords, codes and CAPTCHAs to you. Needs Node.js and Google Chrome. In the console, Ctrl-W (or `/browser watch`) shows the member you talk to's window live above its conversation; `/browser` brings that member's window to the front; `/browser signin` opens your window. Code a member runs in its browser's own process asks you first in auto, showing the code |
| `equipe desktop setup` | **Experimental, macOS.** Members work this Mac's desktop apps the way they work the browser — screenshot, read an app's buttons and fields, click, type (any language, IME input included), shortcuts, open and bring apps forward. You give Accessibility (and, for screenshots, Screen Recording) to one entry, *equipe* — equipe.app itself, or without the app a small helper bundle named equipe; members never get them. The daemon installs the engine and sets the helper up by itself and asks only for the one Accessibility switch (a card in the app, or the first-run step); `setup` does the same right away and says what is still missing. Once the switch is on, every member works the desktop; `equipe desktop off <member>` (or `off --everyone` for the squad) takes it back, `on` gives it back, `locked on` lets members act through the accessibility tree while the screen is locked (an unattended Mac), `status` checks, `remove` uninstalls. Each click is checked against the app the member means, typing is refused when the keyboard focus is elsewhere and stops if it moves — leave the Mac alone while a member works it. Screenshots are never saved by equipe (Claude Code's own transcript keeps them). See [DESKTOP-CONTROL.md](DESKTOP-CONTROL.md) |
| `equipe daemon status\|stop\|restart` | The daemon itself. `equipe` starts it when needed; stopping it keeps open sessions, which resume when it starts again. `restart --when-idle` waits until no member is mid-turn — what to run after `equipe update`. `status` says who is working |
| `equipe daemon install\|uninstall` | Run the daemon as a login service (launchd on macOS, systemd on Linux): it starts when you log in, comes back after a crash, and outlives the terminal or SSH session that started it |
| `/add` | Teammates are yours to add: `/add <role…>` brings one in, `/add custom <name>` one of your own making, and the PM proposes one when a role's work keeps piling up — equipe never adds members on its own. Big work runs in parallel inside a member instead: it splits a ticket that divides cleanly across subagents and runs them together, each shown under its name |
| `/send-apps` | Where a member on the desktop may send something in your name — Microsoft Teams, Slack, Mail, Outlook, Messages, Zoom, Discord… A message is typed as a draft, but Return or the Send button waits for your yes every time, in every mode, showing the draft, the conversation and the screen. Payment, account deletion, passwords and security settings take no input at all. `/send-apps add <app>`, `remove <app>`, `reset` |
| `Ctrl-V` · drop | Ctrl-V attaches the clipboard's image (a screenshot) to your message; dropping an image file on the terminal attaches it too. **Over SSH**, run `equipe paste-setup` once on the Mac you type on (or `curl -fsSL https://github.com/equipe-labs/equipe/releases/latest/download/paste-setup.sh \| sh` if equipe isn't installed there) and ⌃⇧V in iTerm2 types the clipboard's screenshot down the connection, where equipe attaches it (`--remove` undoes it). Without it, `equipe send-image <host>` sends the clipboard image from your Mac |
| `/find` · `/tidy` | **f** on the board (or `/find <words>`) narrows it as you type — titles, notes and T-numbers, done work too. `g` shows open work as a tree of what waits for what. Once a day the PM hears which unstarted tickets haven't moved in a week and proposes what to close, merge or keep — it never drops work itself; `/tidy` asks now |
| When it's done | A member starting anything longer than a couple of minutes says when it expects to be done — and, when it ships something, when that will be live. The console shows it beside the member (`done ~20:52 (12m)`). When a member hasn't said, equipe guesses from how long the same kind of work took before, and says it's a guess |
| `/suggest` | After a member answers you, your likely next message waits greyed in the empty composer, and **→** takes it; typing ignores it. Claude Code's small model guesses it from the end of the conversation alone. `/suggest off` stops it, `/suggest on` brings it back |
| `/model` | `/model <member> <model>` changes the model a member works on from its next turn — Claude Code's `opus` / `sonnet` / `haiku`, or any model its engine offers; its conversation carries on |
| `/usage` | The footer shows your Claude plan's five-hour and weekly windows; `/usage` adds when they start over, and each member's context, tokens processed and the share from cache |
| `equipe usage` | **Where a squad's tokens went, and what looks wasted** — `equipe usage [--squad S] [--since 7d\|24h\|2w\|2026-11-01] [--json] [--pm-context]`. Totals split into input, output, cache read and cache write; by day (UTC), engine and model, member (lanes such as `frontend-12` are folded into `frontend` with a lane count) and kind of turn (PM desk, member on a ticket, lane on a ticket, no ticket); turns bucketed by *context per call* (under 100k, 100–200k, 200–400k, over 400k); the biggest tickets, tokens on tickets that ended cancelled, rework tickets (15 turns or more) and how turns ended. A **Quality** section sits beside the tokens (below), and a **Waste signals** section then lists only the signals over their thresholds, each with a plain sentence and what to do. See [Token usage report](#token-usage-report) |
| `/compact` · `/clear` | `/compact [member]` summarizes a member's conversation now; `/clear [member]` starts clean. Memory and the board carry over either way |
| `/squad` · `/project` | `/squad <name>` switches to another squad, `/squad new <name> [folder]` starts one, `/squad add <folder>` / `/squad remove <project>` change what a squad works on. `/project <name>` (or **Ctrl-P**) filters the board, the review card and new requests to one project; `/project all` takes the filter off |
| `equipe telegram setup` | **Your squads from Telegram.** Make a bot with @BotFather, paste its token, tap the link it shows: the bot is paired with your Telegram account and answers no one else. Requests for permission arrive with Allow / Decline (once — never "always" from a phone), work to review with Accept / Ask for changes. Runs in the daemon; `equipe telegram off` disconnects. Messages travel through Telegram's servers (encrypted to them, not end to end) |
| `equipe pair` · `equipe devices` | Pair a phone running the equipe app with this machine. Phone and machine reach each other through the equipe relay ([`relay/`](../relay/README.md)), every frame sealed between the two ends (HPKE): the relay passes envelopes it can't open, and nothing listens on your machine. `equipe devices remove <name>` cuts one off at once. Protocol: [remote-protocol.md](remote-protocol.md) |
| `equipe login` | Pick an engine and sign in (`codex` / `claude` / `nebius`, `--again`, `--no-browser`) |
| `equipe logout` | Forget equipe's Codex login (Claude Code keeps its own) |
| `equipe status` | Which engines are ready, on which plan, with which models |
| `equipe review` | An NVIDIA Nemotron model on Nebius Token Factory reviews this repository's changes — see [OPEN-MODELS.md](OPEN-MODELS.md#nemotron-review-on-nebius-token-factory) |
| `equipe roles` | The roles a squad can have, what each does and the model it gets |
| `equipe squads` | Your squads and the projects each works on |
| `equipe squad delete <name>` | Delete a squad (asked first, saying how much space it frees; `--yes` for scripts). Its members stop. What can be made again goes at once: the worktrees equipe made for it (unless another squad's ticket uses them; their branches stay), its build caches, and build output in its folder. The rest — board, history, members' memory, home — moves to `~/.equipe/deleted/<name>-<YYYYMMDD-HHMMSS>` and is kept 7 days; moving it back to `~/.equipe/squads/<name>` with the daemon stopped restores it. `--purge` deletes it for good, now. The projects' folders and repositories aren't touched. The desktop app does the same from the squad switcher and Settings › Squad & machine |
| `equipe lang [code\|auto]` · `/lang` | The language equipe speaks to you — en, de, es, fr, ja, ko, zh-Hans, zh-Hant. Nothing picked (`auto`): `LANGUAGE`/`LC_ALL`/`LC_MESSAGES`/`LANG` in a terminal, then the system's preferred languages, else English. `EQUIPE_LANG` overrides everything. Members write to you in the language you write in |
| `equipe telemetry on\|off\|status` | Anonymous usage events, off until you say yes — the whole list is in [TELEMETRY.md](TELEMETRY.md) |
| `equipe update` | Update equipe to the latest release |
| `equipe try "…"` | One turn on whichever engine is ready (`--engine`, `--model`) |
| `equipe try --edit "…"` | An agent edits your repo **on a new branch**, in its own worktree. Your checkout is untouched; you get review / keep / discard commands |

```
$ equipe try --edit "In app.py, capitalize the name in greet()"
claude code · may edit files
  branch     equipe/try-6acb8840  from b54a531

· read   app.py
✎ edit   app.py
Done. greet() now capitalizes the name.

✓ Changes committed to equipe/try-6acb8840
  review     git show equipe/try-6acb8840
  keep       git merge equipe/try-6acb8840
  discard    git branch -D equipe/try-6acb8840
```

## Token usage report

Most of a busy squad's tokens are cache reads: the whole conversation is read
again on every model call. So the number that says how heavy a turn is isn't
its total but its **context per call** — `(input + cache read + cache write) /
calls`, what one request carries in. `equipe usage` reads each turn's tokens
from the squad's journal (read-only) and reports it that way.

The waste signals are hints, not verdicts; each is shown only over its
threshold, a named constant in [`crates/core/src/usage.rs`](../crates/core/src/usage.rs):

| Signal | Shown when |
|---|---|
| PM conversation never compacted | the PM desk (its turns with no ticket) averages over 400k context per call and holds 5% or more of the tokens |
| Huge contexts | turns over 400k context per call hold 25% or more of the tokens |
| Cancelled work | tickets that ended cancelled took 3% or more of the tokens |
| Rework loops | tickets with 15 or more turns hold 5% or more of the tokens |
| Abnormal endings | 5 or more turns ended `limited`, `failed_fast` or `handed_back` |

Share-based signals need at least 50M tokens in the window, so a quiet squad
says nothing. Turns recorded before tokens were kept by kind count in the
totals but not in the context buckets (they show as *unknown*).

**Quality.** Cheaper only counts if the work stays as good, so the report
carries the numbers to check that, over the same window as the tokens (all
from the squad's journal): tickets accepted; the share accepted on their
first hand-in (of the first hand-ins in the window that have a verdict, those
accepted with no send-back — one still waiting counts for neither side);
send-backs (reopened, sent back, design QA changes) per accepted ticket, and
the send-backs kept by reason; design QA runs by verdict and gate decision;
median and p75 time from a ticket's first assignment to its acceptance; and
turns and tokens per accepted ticket (all of a ticket's turns, whenever they
ran). `--compare 7d` prints the window before (that long, ending where
`--since` starts) next to this one with the change in percent for the token
and quality numbers — `--since 7d --compare 7d` is this week against last
week; with `--json` they come as `report`, `before` and `changes`.

**What a PM turn carries.** `equipe usage --pm-context [--since 7d] [--json]`
lists, for the PM's desk turns, each part of what a turn carries on average,
in characters: the blocks equipe puts in front of the message (`scope`,
`overview` — where each project stands, `cards`, `requests`, `stops`,
`waiting` — what waits on the person, `previewing`, `design`), the message
itself (with what the PM missed since its last turn), the hand-off a fresh
conversation opens with (`opening`), and the charter (`charter`,
`charter.memory`, `charter.machine`), each whole and as sent. A block is said
whole once per conversation; after that equipe sends only its lines that
changed and those that no longer hold, or — for what waits on the person —
one line with the counts; a fresh conversation, a compaction or a restart
hears every block whole again (`crates/core/src/turn_context.rs`). The daemon
log has the same line for every PM turn (`PM turn context:`).

**Daily note.** Once a day (the first minute after 09:00 local time the daemon
runs), if any signal is over its threshold for the last 24 hours, the person
gets one short note in the PM's conversation and the PM is briefed, with the
24-hour tokens next to the daily average of the 7 days before. At most one a
day per squad; nothing is sent on a day without a signal. `equipe usage digest
off` switches it off for a squad (`on` brings it back; the default is on).

Screens can ask the daemon for the same report with the `usage` request
(`{ squad, since? }`, answered with the report as JSON; see
[`rpc.rs`](../crates/protocol/src/rpc.rs)).

Tools outside equipe that keep their own record can read the journal's rows
over the same socket instead of opening `squad.db`: `journal_turns` (`{ squad,
after_rowid?, limit?, ended_before? }`) gives the turns and their token counts
after a cursor, and `journal_audit` (`{ squad, after_stop_id?, after_event_at?,
since_min_at?, limit? }`) the kinds of work members stopped and the tickets they
landed themselves. Both only read; an older daemon answers "unknown method"
(`crates/core/src/journal_read.rs`).

## Engines & sign-in

Every engine runs on a plan or key **you** already have. equipe never pays for, resells or
pools anyone's usage.

**Codex — equipe signs in.** `equipe login codex` runs OAuth so equipe can use
**your** ChatGPT plan, with PKCE and the public Codex OAuth client the same way
OpenAI's own Codex CLI does. equipe **identifies itself honestly** as a
third-party harness (`originator: equipe`) and never impersonates the official CLI.

> Whether a consumer subscription fits OpenAI's Terms this way is your call and
> your risk.

**Claude Code — bring your own.** equipe runs **your installed, unmodified
`claude`**, which signs itself in on Anthropic's own page (`equipe login claude`
just starts that flow). equipe never reads, stores or forwards Claude credentials:
Anthropic's terms don't allow third-party tools to offer Claude.ai login or handle
its tokens, and they do allow you to sign in to the unmodified Claude Code binary
with your own plan. Usage is billed to you under your own agreement; `equipe status`
says whether that's a subscription or per-token API billing.

> Anthropic's advertised Pro/Max limits assume ordinary, individual use. A whole
> squad on one subscription will reach them; plan to give Claude Code the roles that
> need it most.

**Open models through the Codex CLI — bring your key.** With neither plan, a provider key
(NVIDIA Nemotron on Nebius Token Factory, or any OpenAI-compatible server) and the free,
open-source Codex CLI run members on open models, billed per token to your key — see
[OPEN-MODELS.md](OPEN-MODELS.md).

## Project checks

When the PM accepts a code ticket, equipe can run the project's own checks on the
branch **merged with main** before anything lands. A member saying its tests pass is
never enough: the branch may be days behind main, and two changes that each pass alone
can break each other.

Declare the checks in `.equipe/checks.json` at the top of the repository, committed to
main like a CI workflow:

```json
{
  "commands": [
    "cargo test --workspace --locked",
    "cargo clippy --workspace --all-targets --locked -- -D warnings"
  ],
  "timeoutMinutes": 40
}
```

- **Where they run.** equipe works the merge out without touching main, checks that exact
  commit out in a temporary worktree (under `~/.equipe/checks/`, removed afterwards; the
  project's installed `node_modules` are cloned in copy-on-write where the lockfile
  matches), and runs each command there through the shell (`sh -c`; `cmd /C` on Windows),
  one after another, off the daemon's loop. `EQUIPE_CHECKS=1` is set; Rust builds go to a
  build folder of the squad's own (`~/.equipe/cache/build/<squad>/_checks`), kept between
  runs and trimmed like the members' ones.
- **Pass:** the ticket is accepted, and the very commit that was checked lands on main
  (pushed if the PM was asked to push). If main moved meanwhile, the checks run again on
  the new main (up to three times).
- **Fail or time out:** the ticket goes back to its member, on the same branch, with the
  failing command and the last lines of its output. Main is untouched.
- **Fails on main too:** if the same command also fails on main alone, main is broken
  already and it isn't the branch's fault: the failure is recorded on the ticket as
  *pre-existing on main*, the remaining commands still run on the merge, and the work lands
  when they pass. Where the output names failing tests (cargo, pytest, go, jest/vitest), a
  test that fails on the merge but not on main still sends the work back. equipe keeps
  exactly one top-priority "Main is red: <command>" ticket per failing check, and refuses
  `depends_on` (or a `waiting_on` hand-back) on it: nothing waits for main to be fixed.
  A member that finds a check failing on main before handing in names it in
  `submit_for_review`'s `failing_on_main`, with the same effect.
- **The file is read from main as it stands**, never from the branch being checked, so a
  branch can't weaken the checks it is held to. A file that can't be read (bad JSON, an
  unknown key, no commands) holds the merge back rather than guessing.
- **No file, no checks.** equipe doesn't guess a project's test command: full suites can
  take many minutes, and only the project knows what "passing" means. Such a project is
  merged as before, and the acceptance the person sees says no project checks ran.
- `timeoutMinutes` covers all the commands together: 30 when left out, at most 180.

The gate applies to the PM's own acceptance (`accept_work`). Work the person accepts and
merges themselves, from the board or a card, is merged as they say.

## Going live

Pushed to main is not live. A project that deploys from a push (a Vercel or Netlify Git
integration, a deploy workflow) is watched for that deploy: equipe asks GitHub for its
production deployments or the deploy workflow's runs, and says "live" only once one of
them succeeded for the commit. A project that deploys only when someone runs a command
declares that command, and equipe runs it after work lands.

Declare it in `.equipe/deploy.json` at the top of the repository, committed to main:

```json
{ "command": "npm run deploy:prod", "from": "main" }
```

| Key | Meaning |
| --- | --- |
| `command` | Required. Run through the shell (`sh -c`; `cmd /C` on Windows) in the project's main checkout, the folder where landings merge, with no input and `EQUIPE_DEPLOY=1` set. |
| `from` | The branch it deploys from. equipe lands work on the main branch, so naming another one stops it. Default: the main branch. |
| `timeoutMinutes` | How long it may run: 20 when left out, at most 60. |
| `quietSeconds` | How long after a landing equipe waits for more before deploying: 120 when left out, at most 900. |

- **When it runs.** After each landing that pushed main: a member landing its own work,
  the PM's acceptance with a push, or the person's merge with a push. Landings close
  together are deployed once: equipe waits until none came for `quietSeconds`, and at most
  ten minutes after the first. One run at a time per project, off the daemon's loop; a
  landing during a run is deployed by the next one.
- **Only on a clean checkout of what origin has.** The main checkout must be on the main
  branch, with no uncommitted or untracked files, at the commit origin's main points to.
  Otherwise nothing runs, and the PM and the person are told why.
- **Success** is a deploy like any other: "Live now in …" with what it brought, in the
  sidebar's list of what went live, in the PM's conversation and in each conversation
  whose work it carried. The daemon log names the command and the deployed commit.
- **Failure or timeout** tells the PM the reason and the last lines it printed, and the
  person that it isn't live yet. equipe tries again after the next landing; the PM can try
  again at once with `set_deploy` (`deploy_now: true`). The command's full output of the
  last run is in `~/.equipe/deploys/<squad>-<project>.log`.
- **The file is read from main as it stands.** A file that can't be read (bad JSON, an
  unknown key, no command) deploys nothing, and the PM hears what is wrong.
- **No file?** When a project has none but its own files show an obvious deploy command
  (a `deploy:prod` or `deploy` script in `package.json`, a `deploy` target in its
  `Makefile`) and GitHub can't confirm a deploy from a push, the PM is asked once to
  confirm it with `set_deploy` (`project`, `command`). A confirmed command works like the
  file (which wins over it); `command: ""` stops it. equipe never runs a command nobody
  declared or confirmed.
- **The person decides whether deploys wait for them.** Running a declared deploy after
  a landing is "Production deploys after a landing" in the autonomy policy: just do by
  default; set to ask, the PM is told the work is on main, not live, and asks the person
  before `set_deploy` with `deploy_now: true` ([AUTONOMY.md](AUTONOMY.md)).
