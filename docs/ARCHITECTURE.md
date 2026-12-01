# Equipe architecture

Design decisions and the shape of the code. This is a living document; the
[roadmap](./ROADMAP.md) says what is built and what is next.

## Principles

1. **Don't rebuild the agent loop.** openclaw and hermes-agent show that a robust
   single-agent loop (compaction, retries, provider adapters, safety) is a large,
   mature effort. Equipe's value is the **team orchestration layer**, so we drive
   existing engines instead of reimplementing one.
2. **The board is the single source of truth.** Agents never coordinate by
   free-form conversation; they read/write tickets and append immutable events.
   This keeps handoffs auditable and avoids N² chatter.
3. **Roles are data, not code.** A role = charter (prompt) + toolset + permissions
   + preferred engine. Adding a role is a config change, not a new subsystem.
4. **Humans own the gates.** Irreversible or outward-facing steps (merge, deploy)
   pause at an approval gate.
5. **Sign in once.** However many engines a squad uses, a person signs in to each
   of their plans once. When an engine wants its own sign-in, equipe satisfies it
   from the login it already holds where that is allowed, and asks the person only
   when it isn't. Adding an engine must never add a login prompt to the daily path.
6. **Honest identity, and only the credentials we are entitled to.** equipe names
   itself to every backend and never impersonates another client. It holds a
   credential only when the provider allows a third-party tool to: the ChatGPT
   login, yes; Claude.ai credentials, never — Claude Code keeps those.

## Code layout

An all-Rust workspace. The domain lives in one core that every front end shares.

| Crate | Owns | Depends on |
|---|---|---|
| `equipe-protocol` (`crates/protocol`) | The contract between the brain and every screen: `Command`s in, `Event`s out | — |
| `equipe-core` (`crates/core`) | The brain: the `runtime` that runs members on engines; squads, roles and the board's rules; the journal in SQLite; the daemon's socket; the MCP board tools; worktree sandboxes | protocol, providers |
| `equipe-providers` (`crates/providers`) | Sign-in and engines: Codex (OAuth, models, Responses turns), the user's Claude Code | — |
| `equipe-desktop-control` (`crates/desktop-control`) | Members working the Mac's desktop apps: the tools and their aiming checks, the helper's socket, installing and signing the helper, the macOS calls (ScreenCaptureKit, CGEvent, Accessibility) | protocol |
| `equipe` (`crates/cli`) | Screens: the command line and the terminal UI | protocol, core, desktop-control |
| `equipe-desktop` (`crates/desktop`) | The desktop app on GPUI Kit — see [DESKTOP.md](./DESKTOP.md) | core |

### The brain and the screens

The core speaks in messages. A screen sends `Command`s — start a session,
submit a message, interrupt, close — and renders the `Event`s that come back:
text as it streams, tool use, turn ends, branches landed, errors with the
command that fixes them. Screens never call an engine and hold no state beyond
what they show. Codex's `core` / `tui` / `exec` / `app-server` split is the model.

- Inside one process, messages are Rust values on a channel. Every message also
  serializes to JSON, so `equipe serve` can later carry the same contract over a
  socket as JSON-RPC 2.0 — the shape of ACP, MCP and LSP — and the terminal,
  the desktop app, Slack or Zed attach as clients.
- The runtime owns each session: its engine and model, the conversation so far
  (Codex resends history; Claude Code resumes with `--resume`), and an editing
  session's worktree. One turn runs at a time per session; Esc interrupts it at
  once.
- Because both sides meet only at the protocol, each is tested alone: the
  runtime by sending commands against a stand-in engine, the screens by feeding
  events and checking what they draw.

## Layers

| Layer        | Equipe concept | Notes |
| ------------ | -------------- | ----- |
| Provider     | `equipe-providers` | how we sign in and which backends we reach |
| Model        | model id / alias | Codex: chosen from the account's live catalog; Claude Code: its own aliases |
| Engine       | `llm` \| `cli` \| `acp` | the thing that runs a turn — see below |
| Role         | `equipe_core::roles` | charter, file access, model tier, engine preference |
| Rules        | `equipe_core::board` | assignment and order — code, never a model's word; budgets and gates next |
| Board        | `equipe_core::store` | tickets, events, agent logs in SQLite |

## Engines

| Kind | What runs a turn | Today |
|---|---|---|
| `llm` | A thin provider call — no tools, no loop | **Codex Responses** (`openai::responses`): one streamed turn on the ChatGPT backend — the fallback only where the Codex CLI isn't installed |
| `cli` | A local coding-agent CLI, driven headless | **Claude Code** (`claude_code`): `claude -p --output-format stream-json`; **Codex** (`codex_app`): `codex app-server`, the JSON-RPC protocol OpenAI's IDE extension speaks — each reporting text and tool use as it works |
| `acp` | An external coding agent over the Agent Client Protocol | **Planned** for other agents (Copilot, Gemini, Cursor) |

A Codex turn runs one `codex app-server` in the turn's directory: it starts or
resumes the member's thread (the id kept as Claude Code's session id is), runs one
turn and exits. Its items come back as Claude Code's tools are named — a command
`Bash` (or `Read`/`Grep`/`Glob` when it only reads), a patch `Write`/`Edit` per
file with its diff, `mcp__<server>__<tool>`, `WebSearch`, its plan `TodoWrite` — so
screens show both alike. Access maps to Codex's sandbox and approval policy:
read-only → `read-only` / `never`; edit → `workspace-write` (the worktree and the
member's build cache, no network) / `on-request`; ask → `workspace-write` /
`untrusted`; full → `danger-full-access` / `never`. A member that checks a ticket it
doesn't edit (QA, a reviewer, any role without edits) is read-only, but on Codex
read-only can't run tests — its `read-only` sandbox refuses every write, so a test
runner can't even make its cache — and `workspace-write` would open the person's own
checkout. So such a turn runs in a *checking copy* (`equipe_core::check_copy`; see
*Where a member works*) with `workspace-write` / `never`. Codex's approval requests go to
the person exactly as Claude Code's permission prompts do (`approve`), squad "always
allow" rules included; Esc sends `turn/interrupt` and Codex winds the turn down.

Engine access is explicit. A Claude Code turn is `ReadOnly` (`--permission-mode
dontAsk`) unless the caller asks for `EditFiles` (`acceptEdits`): file writes inside
the working directory only, with shell commands and outside paths still needing an
approval that a headless run cannot give.

**ACP: version 1.** v2 is a draft and removes the client-provided `fs/*` and
`terminal/*` methods; v1's delegation of file access to the client is what lets
equipe confine an agent to its worktree. equipe is an ACP *client* toward engines;
exposing equipe itself as an ACP *agent* (so Zed or JetBrains can drive a squad) is
a later option.

## Sign-in

### Codex: bring your own, as Claude Code

With the Codex CLI installed, equipe treats it as it treats Claude Code: the person
signs it in (`codex login`, which `equipe login codex` runs), equipe asks `codex login
status` and reads only how it is signed in, and never reads `~/.codex/auth.json` or
stores or injects a token. `equipe status` says which path Codex takes.

Without the CLI, equipe signs in to the ChatGPT plan itself — the mechanism OpenAI's
own open-source Codex CLI uses — and Codex only answers, without tools:

- Public Codex OAuth client + PKCE (S256) against `auth.openai.com`, with a state
  value against CSRF. The loopback callback listens on **both** `127.0.0.1` and
  `::1` — the redirect URI says `localhost`, which browsers may resolve to IPv6
  first. A browser counts as opened only when the opener exits successfully;
  otherwise the link is printed.
- Traffic to `chatgpt.com/backend-api/codex` with **honest identity headers**
  (`originator: equipe`, `User-Agent: equipe/<version>`), plus the workspace headers
  the backend derives from the token: `ChatGPT-Account-ID` and, for
  residency-enforced workspaces, `x-openai-internal-codex-residency`.
- The model catalog is requested at a named Codex client level
  (`CATALOG_CLIENT_VERSION`): the backend hides models above the `client_version`
  it is sent and answers an empty list with HTTP 200. Hidden models are dropped and
  the rest ranked by priority.
- Credentials live in `~/.equipe/credentials/openai.json` (0600 in a 0700
  directory, replaced atomically), refreshed 60 s before expiry.


### Claude Code: bring your own

Anthropic's terms
([Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance))
don't let third-party developers offer Claude.ai login, route requests through
Free/Pro/Max credentials on their users' behalf, or collect, store or intermediate
Claude.ai credentials. They do allow an end user to sign in to the **unmodified
Claude Code binary** with their own plan, including where another product runs it,
provided that product doesn't remove or restrict its sign-in methods and each user
is billed under their own agreement. So equipe:

- runs the user's installed `claude` and never ships, patches or wraps a copy;
- never reads, stores or forwards Claude credentials, and never injects a token;
- asks `claude auth status --json` for status (non-secret fields only) and starts
  `claude auth login` when the user chooses to sign in;
- passes the environment through unchanged rather than stripping auth variables,
  which would restrict the user's own choice of method — and instead shows in
  `equipe status` whether usage is a subscription or per-token billing;
- never passes `--bare`, which skips the subscription login.

Open questions: whether a distributed orchestrator driving `claude -p` on a
subscription sits fully inside the "unmodified binary" allowance is not spelled
out — confirm with Anthropic before advertising subscription use. Claude Code plans
to make `--bare` the default for `-p`; equipe will then need an explicit opt-out.

## Board

Each squad's board lives in its database (`~/.equipe/squads/<squad>/squad.db`,
`equipe_core::journal`): tickets, and an append-only record of what happened to
each — created, assigned, handed in, commented, accepted, reopened. Tickets are
kept forever (a few hundred bytes each); conversations follow the storage policy.

Status flow: `proposed → todo → in_progress → review → done` (or `cancelled`),
with a side loop `in_progress → waiting → todo → in_progress` for a ticket that
can't go on without the person.

| Status | Means | Who moves it on |
|---|---|---|
| `proposed` | a member's suggestion | the PM or the person makes it `todo`, or drops it |
| `todo` | ready once its dependencies are done | equipe's rules hand it to a free owner |
| `in_progress` | a member is on it, in its worktree | the member hands it in or puts it down |
| `waiting` | put down until the person does their part; the note is their checklist | the person (`/resume T-3`) or the PM (`update_ticket` → `todo`) |
| `review` | handed in — first to a designer's design QA when its screens changed | the person accepts, reopens or cancels |
| `done` / `cancelled` | closed | the person can reopen |

- **The PM writes the board** through tools; a ticket has an owner (a role or a
  member), a kind (`code`, `task`, `action` — see *Ticket kinds*), a project for
  `code`, dependencies, and acceptance criteria. A ticket from any other member is a *proposal* until the PM or the
  person makes it `todo`.
- **equipe's rules hand out the work** (`equipe_core::board::assignments`, plain
  code): a `todo` ticket whose dependencies are finished goes to a free member who
  owns it, oldest first, one ticket per member. The rules run whenever something
  changes — a ticket, a member joining or finishing a turn.
- **A member works on its ticket** in a worktree of its own on
  `equipe/<name>-t<id>-…` — of the ticket's project for `code`, of the squad home
  for `task` and `action` — in a conversation of its own for that ticket; its
  desk conversation waits.
- **It hands the work in** (`submit_for_review`): at the end of the turn its
  changes are committed to the branch and the ticket goes to `review`. The
  worktree stays, so the work can be sent back.
- **Changed screens pass a designer first** (*design QA*, below): a `code`
  ticket that changes what users see waits in `review` for the squad's designer
  before the person is told it is ready.
- **It puts the ticket down when it needs the person** (`block_on_person`): a
  token to issue, an account or a setting to change. At the end of the turn its
  changes so far are committed, the ticket goes to `waiting` with the person's
  checklist (`- [ ] …`) as its note, and the member is free — the rules hand it
  its next ticket. The worktree, the branch and the ticket's conversation stay.
  The board and the card under every conversation show waiting tickets, and
  what each needs, beside the reviews. When the person has done it,
  `/resume T-3 <what I did>` (or the PM setting it back to `todo`) returns it to
  the member that put it down — while it is still on the squad — in the same
  worktree and conversation. A restart never picks a `waiting` ticket back up:
  only `in_progress` tickets resume on their own.
- **Only the person closes work.** `/accept T-3` makes it `done` (the worktree
  goes, the branch stays); `/reopen T-3 <what to change>` gives it back to
  its member on the same branch and conversation; `/cancel T-3` drops it. These are
  commands from the person's screen straight to equipe — no member can send them.
- **Merging is the person's too** (principle 4), for `code`; a `task` merges
  into the squad home as part of `/accept` (see *Ticket kinds*). Right after `/accept` the screen
  asks "merge it into main now? y/n", then whether to push main to `origin`; only
  their yes sends `merge`. `/merge T-3` (or `m` on the board) does it later. The
  merge is worked out apart from any checkout (`git merge-tree`) and a conflict
  merges nothing; a checkout that has main out follows by fast-forward, keeping
  its uncommitted changes, or refuses — and then nothing moves. Work accepted but
  not on main waits in the inbox ("Accepted, not in main yet") with why, when
  equipe knows (`off_main` on the ticket: a conflict, a failed merge, or kept on
  its branch by the person's `keep_on_branch` — which takes it out of the inbox
  for good; a later `merge` still lands it). A branch with nothing left to bring
  to main — in it already, or `+0 −0` because its changes landed another way or
  cancel out — counts as merged: at acceptance, after any merge, and on the
  daemon's minute.
- **Accepted work is where the next ticket starts**, merged or not: a new
  ticket's worktree is cut from `HEAD` with the branches of the `done` tickets it
  depends on (and theirs) merged in. When they conflict, it doesn't start: it goes
  back to a proposal saying which ticket and files, for the person or the PM.
  Both, not one: without the merge question work piles up off main (equipe-site,
  October 2026: eight accepted tickets, a README on main); without starting from
  dependencies, a person who wants to look before merging holds the squad up.

### Design QA

A squad's designer checks changed screens before the person reviews them, the
way a company's designer checks a build against their spec. The person decided
it (T-143, 2026-10-16): required for every change users see, skipped when the
squad has no designer. `equipe_core::runtime::design_qa`.

- **What counts as a screen change is the engineer's word**, not a guess from
  file names: `submit_for_review` on every `code` ticket by anyone but a
  designer must say `changes_screens` — true when users see a change (a screen,
  page, layout, style, visible copy, an icon), false otherwise. Left out, the
  hand-in is refused with why. True requires fresh screenshots in `images` and
  all four `screen_checks`: relevant languages, supported widths, light and
  dark, and large text. The runtime refuses the hand-in and names any missing
  proof. This self-check applies even without a designer; with one, the complete
  hand-in continues to design QA. A designer's own code ticket (checked through
  its design ledger), a `task` or an `action` skips this step.
- **The hand-in waits in `review` on a design QA ticket.** At the end of the
  turn the ticket goes to `review` as ever, with `design_qa: <id>` set, and
  equipe creates that ticket: a `task` owned by `designer`, created by `equipe`,
  about the same project. The rules hand it to a free designer; its turn is
  told the checked ticket's body (the spec), the engineer's hand-in and
  screenshots, and its branch and worktree, to read only. The PM hears it was
  handed in for design QA; the person isn't told it is ready, and screens leave
  it out of what waits for them, showing it as *Design QA*.
- **The verdict is a tool** (`design_qa`), not a hand-in — `submit_for_review`
  on a design QA ticket is refused. `pass`: the design QA ticket is done (its
  files go into the squad's folder without a review of their own), the checked
  ticket's `design_qa` clears, its note gains "Design QA by <designer>
  (T-<id>): passed." and the findings, its pictures the designer's, and the
  person is told it is ready for review. `changes`: the checked ticket goes back
  to its engineer — `todo`, same branch, worktree and conversation, like the
  person's send-back — with the numbered findings as its note; the engineer
  fixes them and hands in again, which asks for a new design QA.
- **The person stays the gate.** Accepting, reopening or cancelling the ticket
  while its design QA is open cancels the design QA ticket; cancelling or
  accepting the design QA ticket itself releases the ticket to their review.
  An older screen, which doesn't know `design_qa`, shows the ticket as an
  ordinary review.
- **Engineers finish on current main.** Immediately before hand-in they refresh
  main, rebase the ticket branch onto it, resolve to zero conflicts and run the
  relevant tests on the rebased tree. After a merge the PM pushes main at once
  and verifies that its upstream ahead/behind counts are both zero.
- **A designer's own code ticket** has no design QA, and changes only the
  repository's `design/`: its hand-in is refused while the worktree changes
  anything else (`Sandbox::touched_files`, committed or not).
- **What a designer counts as a defect**: differences from the spec, the
  design system's tokens and accessibility — not taste. New ideas are proposed
  tickets.

### Board tools (MCP)

A Claude Code member gets its tools from `equipe mcp`, a stdio MCP server equipe
starts for it (`--mcp-config`). The server holds nothing: each call goes to the
daemon over its socket (`tool` in the protocol), where the runtime decides. The
member's identity comes from how equipe started the server, not from anything the
model says.

| Tool | Who | Does |
|---|---|---|
| `board` | everyone | the open tickets as text |
| `create_ticket` | everyone | the PM's are `todo`; anyone else's are proposals. The title is held to the title rule (below) and may carry a `label`; `request` puts it with one of the person's requests. A ticket of a kind the person stopped is turned away |
| `update_ticket` | the PM | change a `proposed`/`todo`/`waiting` ticket; accept or drop a proposal; resume a waiting one. A new title is held to the rule; the old one is kept in the ticket's history |
| `retitle_open_tickets` | the PM | without `titles`, lists the open tickets whose title breaks the rule; with them, applies the titles the PM wrote (equipe writes none itself) |
| `comment` | everyone | add to a ticket's record |
| `submit_for_review` | the member on a ticket | hand it in; on a `code` ticket in a squad with a designer, `changes_screens` (and screenshots in `images`) says whether it goes to design QA |
| `design_qa` | a designer on a design QA ticket | `pass` (on to the person's review) or `changes` (back to its engineer), with findings |
| `stop_work` | anyone the person just told to stop a kind of work | cancels its open tickets and turns new ones of it away until the person lifts the stop ([REQUESTS.md](./REQUESTS.md)) |
| `block_on_person` | the member on a ticket | put it down until the person does their part; `ask` (one line, what they must do) and `effort_minutes` are required: lists show them, with the ticket's title smaller below, in place of the title |

**The title rule** (`equipe_protocol::title`, checked by the daemon when a ticket is
created or renamed): a short outcome in the squad's language, at most 60
characters and 12 words (ideally 40 and 8), saying what changes or is checked for
whom. Refused, with what to change: a ticket id or test code (`T-12`, `TP-3`, `#12`),
a `[bracketed]` prefix, an arrow, a title cut off with `…`, or one not in the squad's
script (each locale names its script in `title.script`). What the title drops goes in
the body; the sort of work goes in the ticket's `label` (feature, fix, check, deploy,
design, chore), a small chip in lists. It is separate from `kind`, which says where
the work happens.

`--strict-mcp-config` keeps the person's own MCP servers (mail, calendar…) away
from the squad, and `--allowedTools mcp__equipe` lets a headless run use equipe's
tools without a prompt. A Codex member's thread gets the same servers through its
config (`mcp_servers`, the board's tools approved), and the person's own — which a
config override adds to rather than replaces — switched off by name.

### Desktop tools (experimental, macOS and Windows)

Members can work the computer's desktop apps the way they work the browser — the
design and what the T-20 spike proved are in [DESKTOP-CONTROL.md](./DESKTOP-CONTROL.md).
Off for everyone until the person runs `equipe desktop on <member>
--experimental`.

```
member's claude ──stdio──▶ equipe mcp --server desktop ──socket: desktop──▶ daemon
                                     (is this member allowed? its turn? the send gate)
daemon ──~/.equipe/desktop/helper.sock + token──▶ equipe Desktop Helper.app
                                                   (LaunchAgent im.equipe.desktop-helper, Aqua)
helper ──child process, stdin for text──▶ agent-desktop 1.2.0 (pinned, checksum-verified)
```

- **Two kinds of tools.** The accessibility tools (`snapshot`, `find`, `act`,
  `apps`, `windows`, `wait`, `notifications`, `clipboard`;
  `crates/desktop-control/src/engine`) read an app's accessibility tree as a
  compact text tree with refs and act on refs headless — no pointer, no
  keystrokes, no focus — through [agent-desktop](https://github.com/vercel-labs/agent-desktop)
  (Apache-2.0, see THIRD_PARTY_NOTICES.md), which the helper runs as a child
  process under its own Accessibility grant. They take no screen lease
  (`desktop::Use::Read`/`Headless`), so members work side by side and beside
  the person; headless actions still stop while the Mac is locked and after
  `/desktop stop`. The screenshot tools below are the fallback for pixels and
  physical input, one member at a time.
- **The send gate covers both.** For a ref action the helper answers the
  daemon's `_scene` from what the member's snapshot showed — the ref's app,
  window, role and name, and the draft in the same window — and the daemon's
  `desktop_gate` judges it as it judges a click. After the person's yes the
  helper re-reads the conversation and the draft live; agent-desktop
  re-identifies the element itself (`STALE_REF` if it changed).

- **Only the helper holds the permissions.** A TCC grant belongs to the process
  launchd started and every child inherits it: granted to the daemon, every
  member's Bash could capture the screen. With equipe.app installed the helper
  is the app's own executable (`equipe-desktop desktop serve`, started by the
  LaunchAgent), so the app's one "equipe" grant covers it (docs/DESKTOP-CONTROL.md,
  "One permission entry"). Without the app, the helper is an app bundle
  (`im.equipe.desktop-helper`) whose executable is a copy of `equipe` that runs
  `desktop serve` and nothing else, signed with a fixed identity so a rebuilt
  helper keeps its grants: a self-signed certificate made on the Mac, in a
  keychain of its own under `~/.equipe/desktop/signing`, until there is a
  Developer ID (`equipe desktop setup --sign "<identity>"` switches; `Signer` in
  `install.rs`). The bundle lives in `~/Applications` — System Settings lists
  only apps Launch Services knows, not bundles in hidden folders like
  `~/.equipe` — and a new build is staged beside it and swapped in, since App
  Management blocks rewriting a bundle in place.
- **Reached through the daemon.** The helper answers only requests carrying the
  token beside its socket, which fenced members can't read (`deny_read`, like the
  credentials). The runtime checks the member is turned on; the call itself runs
  outside the runtime's loop. The helper serves the screenshot tools one request
  at a time and each accessibility call on a thread of its own.
- **Aimed, not just placed.** Coordinates are pixels of the member's last
  screenshot (captured at the model's size, ≤1568 px and ≈1.15 MP); the helper
  maps them to points. Before a click it brings the app forward (AX
  `AXFrontmost`/`AXRaise`) and asks Accessibility's hit test what the point
  reaches — the window list lies under BetterDisplay's overlay — and refuses if
  it isn't the app the member means. Typing and keys are refused unless the
  keyboard focus (`AXFocusedApplication`) is in that app, and typing stops the
  moment it moves. An element from `elements` is pressed through Accessibility
  where it can be. These rules are tested against a fake desktop
  (`controller.rs`).
- **No images kept.** A screenshot is a JPEG in memory, passed back as the tool
  result; the journal records the tool call's one line. (Claude Code's own
  transcript keeps tool-result images — equipe can't stop that.)
- The daemon does this by itself (`core/src/desktop/auto.rs`: engine in the
  background, helper once a member works the desktop, macOS's prompt once, a
  card for the one switch, a light watch for it; see DESKTOP-CONTROL.md
  "Automatic setup"). `equipe desktop setup` is the same, now: it installs the helper, downloads and verifies the pinned
  agent-desktop release, asks macOS for the permissions, opens the Settings
  panes and checks: a GUI session, the daemon as a login service there,
  Accessibility (which takes the person's password or Touch ID to switch on),
  sending input, the engine working under the helper's grant, Screen Recording
  (optional: screenshots only), the display. `equipe desktop status` checks
  without changing anything, and Settings › Squad › Desktop apps shows the same
  in the app (`Command::DesktopCheck`, with "Allow…" asking macOS on the daemon's
  machine); members without the permissions are told to ask the person for
  `equipe desktop setup`.

### Phone tools (mobile QA)

QA and mobile members of a squad whose projects include an iOS or Android app test it on the
ticket's own simulator or emulator — start, look, act, record, frames, report, stop — through
`mcp__phone__…`. Details, setup and what gets installed: [mobile-qa.md](./mobile-qa.md).

```
member's engine ──stdio──▶ equipe mcp --server phone ──socket: phone──▶ daemon
   (is this a QA or mobile member, on a ticket, of a squad with a mobile app?)
daemon, off its loop ──▶ xcrun simctl + AXe (iOS) · adb + emulator (Android)
```

- The runtime only says yes or no and where files go (`runtime/phone.rs`); the device work runs
  off its loop (`crate::phone`), as a desktop call does. Devices and running recordings are held
  per member in the daemon (`phone::PHONES`).
- Installing AXe is the person's call, on an approval card (`phone::INSTALL`); a report reaches
  the ticket's record and the member's conversation as a note the desktop draws as a card.
- Offered nowhere else: a squad without a mobile app, and every other role, get exactly what they
  got before (`tests/integration/members_without_phone.rs` pins it).

### Plans are notes; tickets are commitments

Engines report their own step-by-step plan (ACP `agent-plan`). It is **not** a
ticket, just as a developer's notebook is not the team's tracker:

1. A plan belongs to the ticket being worked and is shown beside it as progress
   (`2/4`). Each update replaces the previous plan whole (ACP requires this).
2. Plan entries never become tickets on their own.
3. Work outside the ticket's scope is **proposed** as a new ticket (through a board
   tool equipe offers the agent over MCP); the PM or the person accepts it (`create_ticket` from anyone but the PM is a
   proposal).
4. A plan with every step done does not close the ticket. Review and the approval
   gate do.

## Execution: git worktrees

A code-writing agent never works in the user's checkout. `equipe try --edit` — and
the orchestrator per ticket in Phase 2 — cuts a branch from `HEAD`
(`equipe/try-<id>`), checks it out in a worktree under
`~/.equipe/worktrees/<repo>/<id>` (outside the repo, so `git status` stays clean),
runs the engine there, commits what changed to the branch and removes the worktree.
What remains is one reviewable branch. A run that changes nothing leaves no branch;
a run that fails keeps its partial changes on it.

The squad home is a repository like any other to this code: `task` and `action`
tickets get worktrees of it under `~/.equipe/worktrees/<squad>.home/` (named by
squad, since every home's folder is called `home`), cut and merged by the same
functions.

A ticket's worktree is made off the daemon's core loop (`runtime/workspace.rs`):
`git worktree add`, a squad home's sparse checkout and the finished work it builds
on merged in can take seconds on a busy machine. Starting a run reserves the
ticket on the loop at once — its run's generation and lease, the ticket in
progress for the member, the run's session open (screens show it preparing its
workspace, and the lane policy counts it) — and the worktree is made in the
background, one at a time per project in the board's order. When it is ready the
run's first turn starts; when it fails the reservation goes and the ticket goes
back to the proposals with the reason, as before. A worktree that comes after its
run ended (cancelled, its member gone) starts nothing and is removed; the ticket
starts again only once that job is back. The daemon logs how long each took.

## What went live

Merged is not the end for the person: they want to know when their work
reaches the people who use the project. Each minute the daemon looks at every
project off its loop (`runtime/deploys.rs`; the rules, tested alone, are in
`crates/core/src/deploys.rs`):

- **How a project goes live.** For a GitHub project with commits on main that
  aren't live yet (asked at most every two minutes), `gh api` says whether it
  reports production deployments (Vercel does for every push) or has a deploy
  workflow (an active one whose file or name starts with `deploy`). It is
  live once a production deployment, or that workflow's run, succeeded for a
  commit on main. A
  project with neither, without GitHub, or whose `gh` fails, counts its
  commits landing on main, which is as far as equipe can see. Watching starts
  where main is the first time; earlier history is never news, and a rewritten
  main starts watching again quietly.
- **What it brought.** equipe's merge commits name their tickets
  (`equipe: merge T-12 …`), so a deploy's note is one line per ticket the
  person can see, in the ticket's own title. No model writes it. Lines for one
  of the person's requests ([REQUESTS.md](./REQUESTS.md)) go together.
  Checks, chores, tasks and actions, `refactor:`/`test:`/`docs:` titles, and
  changes to only tests, docs, CI, design specs, tooling or lockfiles are
  counted as "+N internal changes", not listed.
- **Told once, together.** Deploys of one project within ten minutes are one
  note, told once three minutes pass with nothing new, or when the ten minutes
  are up: a line in the PM's conversation, a line in each conversation the
  work was asked in (with only that work), and `Event::Deployed`, which the
  app turns into a notification (Settings › Notifications › "Work goes live",
  on by default; a project with no deploy is told under "Work is merged into
  main"). A deploy of only internal work is listed, never told.

Screens get the last 60 deploys in the snapshot (`deploys`) and in
`Event::DeploysChanged`. The desktop app shows a project's latest live deploy
for a day under its name in the sidebar, and every deploy on its page's
"What's live" tab (`crates/desktop/src/live.rs`, `views/project.rs`).

equipe's own updates say what they bring the same way, from each pull
request's `## For users` section ([RELEASING.md](./RELEASING.md), "Release
notes").

## Terminal

The command line is a product surface, styled per [BRAND.md](./BRAND.md):

- Monochrome; one cool accent, used only for success (✓) and edits (✎). Weight and
  dimming carry the hierarchy. No emoji.
- Text wraps to the terminal width between words, keeping indents, counting
  Hangul/CJK as two columns; a word longer than a line (a URL) stays whole.
- Answers go to stdout, everything else to stderr, so `equipe try … > file` keeps
  only the answer. Plain text when piped or under `NO_COLOR`.
- Every failure ends with the command that fixes it (`→ equipe login codex`).
- Interactive choices are menus at a terminal and sensible defaults in scripts.

### The daemon

The runtime lives in a daemon, one per user: `equipe daemon run`, started in the
background by `equipe` when none is answering and detached from the terminal
(`setsid`), so closing the terminal never reaches it or the agents it runs.

- **The door** is a Unix socket, `~/.equipe/equipe.sock` (0600 in a 0700
  directory): no network port, and only its owner can drive the squad. Messages
  are the protocol in JSON-RPC 2.0, one per line — `hello` (attach to a squad,
  get its snapshot), `command`, `event`, `shutdown`, `version`, and for screens
  that can't read the daemon's disk `squads` and `upload` (`equipe_protocol::rpc`).
- **From another machine** a screen reaches the door over SSH:
  `ssh <host> equipe attach --stdio` carries it on standard input and output,
  after one `attached` line saying which builds answered. SSH signs in; equipe
  adds no port and no credential. See [DESKTOP.md, "Remote"](./DESKTOP.md#remote-a-daemon-over-ssh).
- **Attaching** is one step of the runtime loop: the snapshot and the
  subscription to everything after it are taken together, so no event is missed
  or doubled. A screen follows one squad, wherever it was opened; sessions opened
  in it from any screen appear on all of them.
- **The journal** keeps one SQLite database per project under
  `~/.equipe/projects/<name>-<hash>/`: the session record (engine, model, branch,
  title, tokens, the engine's own conversation id) and the conversation — messages,
  finished replies, one line per tool use. Streaming fragments are joined before
  they are stored; raw material (file contents, command output, images, thinking,
  diffs) never is. Conversations past the retention window (90 days) are pruned
  daily and the space returned (incremental vacuum); the record stays.
- **Restarting** resumes every open session: Claude Code continues with
  `--resume`, Codex with its journaled history, editing sessions in their
  worktrees. Stopping interrupts running turns; it never closes sessions.
- **Builds**: a screen and the daemon compare build ids; a daemon left running
  from an older build is pointed out, not restarted under agents mid-turn
  (`equipe daemon restart`).
- `equipe try` stays a standalone, in-process runtime for scripts and CI.

Events fold into a conversation through one shared function
(`equipe_protocol::Transcript`), used by the journal and every screen alike, so a
screen that attaches later sees exactly what a screen that watched live saw.

### The team console

`equipe` with no command opens the terminal UI (`ratatui`), a client of the
daemon. It takes the whole screen (alternate screen) because a team means several
agents updating at once — something a scrolling transcript can't show. Leaving
(Ctrl-C twice, `/quit`) only detaches: the agents keep working, and a summary —
who is still working, branches landed — is printed to the normal screen.

- Left: the team — each agent, its state (`● working`, `○ ready`), its model or
  branch. Right: the selected agent's conversation and work. Bottom: the message.
- Pastes arrive whole (bracketed paste): a newline inside a paste never sends.
  A multi-line draft shows its size before it's sent.
- Enter sends (a memo, if the member is mid-turn) · Alt-Enter / Ctrl-J add a line ·
  Esc stops the member · Tab or `@name` picks who to talk to · Ctrl-B (`/board`)
  shows the board, the person's reviews first · PgUp/PgDn or the wheel scroll ·
  `/mouse` hands the mouse back to the terminal for selecting text · Ctrl-C clears
  the draft, twice leaves · `/add`, `/accept`, `/reopen`, `/cancel`, `/close`,
  `/help`, `/quit`.
- Replies are Markdown, drawn as such: bold, code, lists, code blocks, and tables
  whose cells wrap inside their columns — wrapped by the console, Hangul counted
  as two columns.
- Work waiting for the person is always in sight: `1 to review` in the status bar.
- Drawn only when something changed; nothing redraws on a timer.

## The squad

A **squad** is the person's team, not a repository: the way a company's squad
owns a product's app, API and site at once, one squad works on several projects
(`equipe_core::squads`). Everything it keeps lives in `~/.equipe/squads/<squad>/`;
each project belongs to one squad. **Work starts at the squad, not at a
repository** (decided 2026-10-13): `equipe` opens a squad wherever it is run, a
squad can exist with no project at all, and work that isn't code has a place of
its own — the squad home. The picture is an assistant like OpenClaw or Hermes,
reached from anywhere, that happens to be a team and happens to also write code.

```
~/.equipe/
  state.json                 last squad opened; repositories the person said no to
  squads/<squad>/
    squad.db                 board, record, projects, rules
    home/                    the squad home: an internal git repository (main)
    members/<name>/memory/   each member's own memory
  worktrees/<repo>/…         code tickets, one per ticket (as before)
  worktrees/<squad>.home/…   task and action tickets, one per ticket
```

### Where equipe starts

`equipe` with no command picks the squad to show, first match wins
(`onboard::squad_for`):

1. `equipe --squad <name>` — the one named.
2. The current directory is inside one of a squad's projects — that squad (as
   today).
3. It is inside a squad home or one of its worktrees — that squad.
4. The squad opened last (`state.json` → `last_squad`, written on every attach)
   — or, if that one is gone, the only squad, or the first by name.
5. No squad at all — onboarding.

No directory is special any more: the home folder, `/`, Downloads and a plain
folder are all simply "not a project", and the squad opens as in 4. Nothing is
asked there.

**A repository no squad has.** When the directory is inside a git repository that
belongs to no squad, the squad from step 4 opens and the console asks once, in
the approval slot above the composer: *"equipe-site isn't in a squad. Add it to
acme? y/n"* (with several squads, `y` adds to the one shown; `/squad add` puts it
elsewhere). `n` is remembered in `state.json` (`declined`, by repository root) and
never asked again for that repository; `/squad add .` still adds it. Only a git
repository is offered: a plain folder joins only when typed (`/squad add <folder>`).

**Onboarding without a repository**, under a minute, from anywhere: engines are
checked (a squad needs one to run on), then the person names the squad (suggested:
the git remote's owner when run inside a repository, else their user name, slugged
— `abel` → `abel`, taken → `abel-2`), staffs it (the PM, plus designer and
frontend ticked by default) and picks the mode. The squad and its home are created
with **no project**. If it was run inside a repository, one last question: *"Add
equipe-site to the squad? Y/n"*. Nothing is ever written into a repository.

**Switching**: `/squad <name>` (as today) re-attaches the console to another
squad and records it as the last; `/squad new <name> [folder]` starts one, the
folder now optional; `equipe squads` lists them with their homes. A squad with no
project is valid everywhere: `/squad remove` may take its last project away.

**Deleting** (`Command::DeleteSquad`; `equipe squad delete <name>`, the desktop's
squad switcher and Settings › Squad & machine): the daemon stops the squad's
members the way it does when it stops — turns, browsers, side chats and helpers
end, every screen hears `SessionClosed` — but writes nothing about them into the
journal, then closes the journal; its checks waiting in line are dropped. Off
the loop (`squads::delete`) what can be made again goes at once: the worktrees
equipe made for it — its tickets', its home's, and any of its projects'
repositories under `~/.equipe/worktrees` or `~/.equipe/checks`, unless another
squad works on the same repository or another squad's ticket uses the worktree
— removed with `git worktree remove` and pruned (branches stay; the projects'
checkouts are never touched), its members' build caches
(`~/.equipe/cache/build/<name>`, the checks' among them), and `node_modules`,
`target` and `.next` in its folder. The rest of `~/.equipe/squads/<name>/`
moves to `~/.equipe/deleted/<name>-<YYYYMMDD-HHMMSS>`: a rename on the same
disk, never a copy, on the machine the squad lived on, with `.deleted-at`
saying when. Moving it back with the daemon stopped restores the squad — board,
history, members' memory, home. The daily tidy deletes it after
`squads::KEPT_DAYS` (7); `purge` (`--purge`, the desktop's "Delete permanently
now") deletes it at once. `SquadDeleted` says how many bytes went (`freed`);
`rpc::SQUAD_FOOTPRINT` measures it beforehand, for the question. While it goes, and after,
nothing opens its journal again (which would make an empty squad of the same
name): `squads::is_gone`, until a squad of that name is made again. If it was
`last_squad` in `state.json`, the next squad by name takes its place, or none.
Every screen hears `SquadDeleted { next }`: a window on it opens `next`, or —
the last squad deleted, which is allowed — the screen that starts a new one.

### The squad home

Every squad has a **home**, `~/.equipe/squads/<squad>/home`: a git repository
equipe keeps for it and never shows as one. It is where members are by default,
and where the squad's work that isn't code lives — research, notes, drafts,
reports, the things a task produces.

- **Made** with the squad (`squad_home::ensure`, idempotent): `git init -b main`,
  a local `user.name equipe` / `user.email equipe@localhost` (so it works without
  the person's git config, and its commits never carry their name), and a first
  commit with:

  ```
  README.md     what this folder is, in the person's language, for Finder
  notes/        research, findings, references — the squad's notebook
  outputs/      what tasks hand over: outputs/T-12 teams-reply/…
  .gitignore    .DS_Store, *.tmp
  ```

  (`notes/` and `outputs/` hold a `.gitkeep`, since git keeps no empty folder.)
  equipe's own git calls in the home pass `commit.gpgsign=false`,
  `core.hooksPath=/dev/null` and its own name, so the person's git setup never
  gets in the way.

  Folders other than these are fine; the charter tells members the layout, and
  equipe writes no `CLAUDE.md` there — one the person or the PM adds is theirs,
  and every member reads it, since the home is their working directory.
- **Members write it in conversation** (decided 2026-10-13, changing T-25's
  "desk never writes"): the person wants work that isn't development to just
  happen, so a short thing asked at the desk — save a note, tidy material, make
  one table — is written straight into the home, with no ticket. Each change is
  **saved as soon as the turn ends** (`squad_home::save`), one line saying who and
  why: `pm: note down the tax deadline` — the member's name and the person's words. The
  member's conversation shows *"✎ pm saved notes/tax-deadline.md in the squad's
  folder · /home undo takes it back"*.
- **Every change can be taken back.** `/home changes` (and `equipe home changes`)
  lists the latest ten — when, who, which files, why — numbered; `/home undo [n]`
  takes back the latest or the n-th (`git revert`, saved as a change of its own by
  the person, so an undo can be undone). A change that later ones built on is left
  as it is, and the person told why.
- **The person may open it.** `/home` in the console (and `equipe home`) opens it
  in Finder (`open`, `xdg-open`) and prints its path; outputs are named for people
  to find. The person may edit or drop files there. Before equipe saves, takes
  back or merges anything in the home, it saves whatever the person changed as
  theirs (`the person: changed in the squad's folder`) — before each desk turn,
  when no member is mid-turn at its desk — so nothing they did is lost or
  credited to a member, and they never need git.
- **No git words reach the person.** Branches, merges and commits of the home
  appear in the console as "T-12's work is in the squad's folder", never as a
  branch name; the board shows no "not on main" for it.
- **Storage.** The home is the person's data, like a repository: never pruned by
  the retention window, not counted against the journal's size cap, listed with
  its size in `equipe storage`. It has no remote; backing it up is the person's
  (Time Machine covers it). Adding a remote later is an outward step that asks.
  Removing a squad keeps its home unless the person confirms deleting it.
- **Other squads' homes are private.** A member's fenced commands can't read
  another squad's home (`deny_read`, beside credentials and the browser), its
  file tools are denied it (`Read(//<home>/**)`, `Edit(//<home>/**)` deny rules),
  and a request through `approve` that names it is refused without asking.

### Where a member works

| Where | Working directory (`cwd`) | Read too (`--add-dir`) | Writes |
|---|---|---|---|
| At its desk | the squad home (main) | every project | the squad home, each change saved |
| On a `code` ticket | the project's worktree | the squad home | the worktree |
| On a `task` / `action` ticket | a worktree of the squad home | every project | the worktree |

- **Checking on Codex** (`equipe_core::check_copy`): a member on a `code` ticket it
  doesn't edit works in the project itself, read-only. On Claude Code its commands
  still run (only the edit tools are refused), so it runs the tests. On Codex the
  OS sandbox would refuse every write, so each such turn — in auto or full, never in
  read-only — runs in a disposable copy of the checkout under the lane's temporary
  folder (`~/.equipe/tmp/<squad>/t<N>/checkout`): a `git clone --shared` (the
  person's objects read in place, nothing registered in their repository) with the
  working tree cloned copy-on-write over it — uncommitted changes, `node_modules`,
  `.env` and all; a Rust project's own `target` is left out, as members build in
  their own place. The sandbox is `workspace-write` rooted in the copy, plus the
  member's build cache and temporary folder, with the network off and approvals
  `never`, as read-only's: tests, builds, caches and dev servers run; the person's
  checkout can't be written. The member is told where it is (a developer note).
  After each tool that could write (a command, an edit), and once more when the turn
  ends, equipe compares the copy's source — tracked files and new files git doesn't
  ignore — with how it was made: a change is undone, the member is told in the turn
  (`turn/steer`), and the person gets a notice. What git ignores (caches, build
  output) stays. The copy is kept while the checkout stands as it was (its HEAD, its
  changed files and their times) and made again once it moves; it goes with the
  lane's temporary folder. It is made only where the system clones copy-on-write
  (APFS, a reflink filesystem such as Btrfs or XFS) — never a full copy; elsewhere,
  or in a folder that isn't a git checkout, the turn stays read-only, as before.
- **At the desk, by mode**: read-only writes nothing; ask puts each change to the
  person; auto writes the home on its own (`acceptEdits`), fenced in by the
  sandbox like a ticket; full writes freely. Repositories are read in every mode
  — code changes only on a `code` ticket, in its worktree.
- **What stays a ticket**: work of several steps, work handed to a teammate, and
  anything whose result the person should review before it counts (T-28's
  `task`). Anything reaching outside — sending, submitting, paying — asks the
  person first, at the desk or on a ticket. The charter tells members all this.
- A directory added for reading is **for reading only** in every access, bypass
  included: Claude Code would otherwise accept edits there too, so each one gets
  deny rules (`Edit(//<dir>/**)`, `Write(//<dir>/**)`, in the turn's
  `permissions.deny`), the sandbox's `denyWrite`, and equipe refuses through
  `approve` an edit — or, at the desk, a shell command that doesn't only look —
  naming it, without asking the person.
- A project's `CLAUDE.md` is loaded from an added directory only when
  `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=1` is set: equipe sets it for
  members (adding a variable, not removing the person's), so the desk still knows
  each project's conventions.
- **A folder the squad doesn't have** is asked for: a read outside the `cwd` and
  the added directories goes to the person through `approve` ("backend wants to
  read ~/Documents/plan.pdf"); `a` allows that folder for the squad
  (`Read(//<folder>/**)`), never write.

### Ticket kinds

A ticket has a **kind**, which says where its work happens and what the person's
approval does (`Ticket.kind`, `equipe_protocol::TicketKind`):

| Kind | Work happens in | Hand-in | `/accept` |
|---|---|---|---|
| `code` | a worktree of the ticket's project, on `equipe/<name>-t<id>-…` | a branch | `done`; then the merge question (as today) |
| `task` | a worktree of the squad home (`worktrees/<squad>.home/`), same branch naming | files under `outputs/` or `notes/` | merges into the home's main at once, then `done` — no question, no git words |
| `action` | as `task`, plus doing something in an app or the browser | what was done, and its notes | as `task`; each outward step was approved before it happened (T-23's gate) |

- **Choosing the kind.** `create_ticket` and `update_ticket` take `kind`. Left
  out, it is `code` when the ticket has a project — named, or the squad's only
  one — and `task` otherwise, so a ticket with no project is never stuck (a squad
  with one project keeps today's behaviour). `code` needs a project: named, or
  the squad's only one; with several and none named, the tool answers "name the
  project", as today. A `task` or `action` may name a project as what it is
  *about* (the console files it there), but never writes to it. A ticket that has
  work under way (a branch) keeps its kind. The PM's charter says: changing a
  repository → `code`; finding out, writing, deciding → `task`; doing something
  in the world → `action`.
- **Shown** on the board as text for models (`T-4 [todo] … — task, owner data`),
  and in the console as a tag before the title (`task · Competitor research`) and
  in the ticket's facts. A task's or action's ticket shows no branch and no
  "not on main"; `d` shows its files against the home's main.
- **Assignment** (`board::assignments`): a `code` ticket is ready when it knows its
  project (or the squad has one); a `task` or `action` ticket needs no project.
- **Who may write.** `Role.edits` is about repositories: on a `task` or `action`,
  every role writes in its home worktree (a data member writes its report, the PM
  its plan), within the mode — plan still changes nothing.
- **Hand-in.** A task's review note is the member's summary followed by the files
  its branch leaves in the folder (`In the squad's folder: - outputs/T-4 …/report.md`);
  an action's adds what the person allowed or declined on the way, from the
  ticket's record (`What you approved on the way: - ✓ …`). The work prompt tells an
  action's member to wait for the person's yes before anything outward and to
  hand in a step-by-step log as its summary.
- **Approval of a task** (`Runtime::land_in_home`). equipe saves the person's own
  changes in the home (when no member is mid-turn at its desk), then merges the
  branch into main (`worktree::merge_into_main`, as for code), the commit saying
  who and which ticket (`data: T-4 Competitor research`, so `/home changes` lists
  it). A conflict merges nothing and closes nothing: the ticket goes back to its
  member (`todo` for that member, then `in_progress` in the same worktree and
  conversation) with the note "the squad's folder changed under this work, so it
  couldn't go in…" — the member merges main into its branch inside its fence.
  Only a clean merge makes it `done`. Worktree and branch then go. `/merge` of a
  task says its work is in the folder already; the console asks no merge
  question for one. The home's own settings turn off commit signing and hooks
  (`squad_home::ensure`), since its worktrees commit with plain git.
- **Dependencies** work across kinds: a `task` cut after a done `task` starts from
  the home with that work in (it is on main already); a `code` ticket after a
  `task` reads the outcome in the home.

**Moving existing squads.** On the first start of a daemon that knows the home,
each squad without `home/.git` gets one (`squad_home::ensure`, in `restore`).
Projects, tickets, branches and worktrees stay as they are. Existing tickets get a
kind: `code` if they have a project, `task` if not (`kind TEXT NOT NULL DEFAULT
'code'` plus that backfill). A member's desk conversation was opened in a project,
and Claude Code resumes a conversation only from the directory it began in, so
each desk starts afresh in the home from a summary (`refresh_desk`), once; ticket
conversations continue in their worktrees untouched.

### Members and roles

A **member** is a long-lived session with a role in a squad: a charter, an engine,
a model, its own memory, and — while on a ticket — that ticket's worktree (see
*Where a member works*). Between tickets it sits at its desk, in the squad home —
writing there, reading every project. Roles live in `equipe_core::roles`:

| Role | Does | Edits files | Model tier |
|---|---|---|---|
| `pm` (or `po`) | turns what the person wants into a plan and tickets; the main contact | no | top |
| `designer` | flows, UI, design system and brand; design QA of changed screens | yes | upper |
| `frontend` | pages, components, styles, client logic | yes | upper |
| `backend` | servers, APIs, data models, integrations | yes | top |
| `qa` | reviews, test plans, edge cases, acceptance | no | mid |
| `data` | metrics, analysis, answers with numbers | no | mid |
| `custom <name>` | whatever its name says | no — yes with `--edits` | upper |

*Edits files* is about a project's files, on a code ticket. Every role writes the
squad home — at its desk, and on a `task` or `action` ticket in a worktree of it —
so research, writing and paperwork need no editing role. The PM does short work
itself in conversation, puts bigger work on the board, and when no member fits
owns it or suggests `/add`.

- **Engines and models.** A tier is resolved against what the person's plan
  offers: Claude Code by alias (`roles::CLAUDE_MODELS`: `opus` for judgment, design
  and review, `sonnet` for everyday building), Codex from its live `model/list` by
  family (the latest Sol, else Astra; Luna for light work; a reviewer never below Sol).
  Claude writes and Codex reviews (`roles::DEFAULT_ENGINES`) — which puts QA on a
  different engine from the engineers, so a second model checks the first one's work.
- **Models per ticket** (`equipe_core::tiers`). A lane picks a *tier* once, when it
  starts, and the tier is mapped to a model and effort on the member's engine. By
  default the squad is on *quality* (`ModelChoice::QualityFirst`): each ticket gets
  the cheapest tier that does it well, and escalation is the safety net.

  | Ticket | Tier | Claude | Codex |
  |---|---|---|---|
  | Trivial and mechanical (rename, formatting, links, status check), with a check to run | light | Haiku · medium | Luna · medium |
  | Routine code (one area, small diff, clear acceptance criteria), tests added, chores, copy, i18n, docs, read-only research, checklist QA, design QA of small changes | standard | Sonnet · medium | Sol · low |
  | Features, unclear specs, several areas, design work | strong | Opus · medium | Sol · medium |
  | Real risk (auth, payments, migrations, security, concurrency, deploys) and broad refactors | deep | Opus · high | Sol · high |
  | Escalated work, or the person's pick | max | Opus · xhigh | Sol · xhigh |

  Escalation moves a ticket one tier up for its next lane, fresh, with a handoff
  note: a correctness send-back (a failed check or failed design QA is one), a lane
  caught looping, or a member handing its ticket back as beyond it. The first and
  second send-backs each go up a tier; the third goes to the PM. Style and
  environment send-backs raise nothing. Nothing reads the plans: a plan running low
  shrinks the lanes, never the tier.

  A member's own model does not decide any of this. Only a model the person chose
  (`/model`, a model set for its role, or their own move with a model) is a floor
  that lanes never go below; a model equipe left on a member (a role's default, an
  automatic move to the other engine) is not. To override: the person sets any
  ticket's tier with `SetTicketTier` (the Model row on its card in the desktop app;
  lower than the rules included) and may pin it so escalation leaves it; the squad's model
  choice setting (`SetModelChoice`: `/model-choice quality|best|off`) puts every lane
  on strong at least (`best`, "most careful") or turns picking off, so members run on
  their own models.

  A hosted squad (`EQUIPE_AI=credits`) builds on a known stack and pays per call, so
  a few cells differ (`tiers::hosted`, set from an A/B of real first-run tickets): a
  faithful copy (an imported site put live as it is) and server-side work with
  nothing on screen run standard unless they are a foundation (design system, data
  model, API, architecture), deployed or not, since the platform's deploy tool does
  the release; a few words or a link is light. Screens a person sees keep the table's
  tiers: on standard, and on strong at medium effort, the first versions came out
  plainer in a blind review. Its role models are equipe's own setup, not the person's, so they are no
  floor. The PM, design, reviews, broad changes and other risks keep their tiers,
  and escalation stays the safety net. "Redo more carefully" on a ticket is
  `SetTicketTier` to `deep`, then `Reopen` with the note. `model_choices` in the squad's journal keeps every
  lane's tier, model, effort, why (`reason`), what the rules made of the ticket by
  itself (`classified`) and, where it ran above that, the tier they asked (`shadow`).
- **Reserve for the person** (`equipe_core::pacing`). On auto parallel work nothing is
  held back while an engine's weekly window has more than 15% left. Under it, before the
  window resets (or before the other engine is back, when it is out), only the PM's
  work and urgent or high tickets start on that engine, so the squad can still answer;
  nothing running is stopped, models are never lowered. Max parallel work ("Run at full
  speed") overrides it.
- **Charters** are added to the engine's own instructions, never replacing them:
  `--append-system-prompt` for Claude Code, `instructions` for Codex. A charter names
  the member, its teammates and who keeps the plan, and is rebuilt every turn, so it
  follows the team as members come and go.
- **Skills** (`equipe_core::skills`, sources in `crates/core/skills/<name>/`) hold
  what only some work needs — office hours, planning, plan reviews, the designer's
  setup, process, tools, UI map and design QA, a security review, reports, the
  browser — so the charter carries only what every turn needs and an index: each
  skill's name and a line on when to open it. A skill's `SKILL.md` (front matter
  `name`, `description`; at most 500 lines) is read when the work matches, its
  `references/` only when it says so. Each is offered to the roles, and squads,
  whose charter it came out of, rendered for them (`{{tools_at}}`, `{{hq_in}}`,
  `{{#if <flag>}}` blocks). Claude Code gets them as a plugin, `--plugin-dir`
  `~/.equipe/skills/<version>/<role>-<hash>/` — written once per content, so the
  prompt stays the same turn to turn — with `Skill(equipe:<name>)` and a `Read` of
  that folder allowed; Codex's CLI gets the index with each `SKILL.md`'s absolute
  path; Codex over the API, which reads no file, gets every skill inline.
  `crates/core/charter-coverage.txt` lists every sentence the charters said before
  skills, and a test checks each still reaches its member (`EQUIPE_BLESS_CHARTERS=1`
  rewrites it after a deliberate change).
- **Names** are unique per team — `frontend`, `frontend-2` — and editing members
  work on `equipe/<name>-<id>` branches.
- **The designer** works like a company's product designer (T-142's playbook,
  taken on in T-143): problem and success criteria → references → at least
  three genuinely different options side by side in one comparison sheet →
  the person's critique → full fidelity → a handoff spec → design QA of the
  build. The person makes the taste calls. Mockups are files (tokens as DTCG
  JSON, SVG, HTML, markdown), rendered and looked at before they are shown —
  through a `data:` URL, since the members' browser opens neither `file://` nor
  a server started on the Mac — and contrast is computed, not judged. A
  project's design assets live in its own repository's `design/`, versioned
  with its code, made there from the start on a `code` ticket that changes only
  `design/` (`submit_for_review` refuses a designer's hand-in that changes
  anything else); the squad home's `design/` holds only principles every
  project shares. Learned from T-145/T-152 (2026-10-26): design system work is
  done only when it is on a real screen of one platform, with before and after
  screenshots, or a code ticket per platform applies it; colours and sizes are
  judged on real screens; components become each platform's code and design QA
  compares with it; each unconfirmed item goes up as a proposal; copies of
  generated token files are listed in `design/copies.json` and checked against
  their source ([DESIGN-SYSTEM.md](./DESIGN-SYSTEM.md)).

### Talking to the team

**The PM is the person's main contact**, the way a CEO mostly talks to the PM.
But the person can talk to anyone, the way a CEO can walk over to any desk — Tab or
`@name` in the console. Three rules keep that from splitting the team:

1. **Direct talk is never hidden.** What the person tells a member shows in the
   PM's conversation (`↪ You → backend: …`), and what was said both ways travels
   with the PM's next message — so the PM keeps up without spending a turn on every
   exchange.
2. **A busy member is left a memo.** A message sent mid-turn waits and is
   delivered when the turn ends (memos left in the meantime arrive together). Esc
   stops the turn, and a waiting memo goes in at once — a tap on the shoulder.
3. **Scope changes become tickets.** A member asked for something beyond its task
   says so and proposes a ticket instead of quietly widening its work.

Approvals never pass through the PM: equipe asks the person directly, because no
agent's word — the PM's included — can authorize a merge or a deploy.

**What the person asked for is followed for them.** The tickets that come of
one ask — whoever files them — are kept together as a request: one status
line, news when something lands or needs them (once each, batched), and every
member's turn starting with where it stands. They can stop a kind of work for
good. See [REQUESTS.md](./REQUESTS.md).

### Heartbeat

The PM wakes when someone hands it something: the person's message, a ticket
that can't start, work handed in. On its own, an empty board wakes nobody — a
squad could sit still for days. Three things give it a pulse
(`crates/core/src/heartbeat.rs`, `runtime/heartbeat.rs`):

1. **A weekly check-in.** A new squad starts with one routine, on: Mondays at
   09:00, in the person's language — last week in short, the metrics and the
   feedback, the next 1–3 pieces of work as proposed tickets, and what the
   person must decide gathered into one card. It is the person's like any
   routine: they change it or turn it off.
2. **Routines the PM proposes.** Only the person makes a routine; the PM's
   `propose_routine` only puts one on a card (title, schedule, prompt, why) —
   kept in memory, like a change to the team, and on every screen
   (`Event::RoutineProposed`). The person's click
   (`Command::ApproveRoutine`) saves it as their own `SaveRoutine` would;
   declining saves nothing, and the PM is told either way. A squad that
   predates the check-in gets it this way.
3. **An idle wake.** When nothing is to do, under way or waiting (todo, in
   progress, waiting — proposals and hand-ins don't count) and nothing has
   happened for a while (the board's last move or the person's last message;
   24 hours unless the person says, `Command::SetIdleWake`, 0 turns it off),
   the PM is handed an `[Idle · 24h]` message: the board is empty, propose
   what's next against the goal. At most once a day, kept across a restart;
   with no routine yet, it is also asked to propose the check-in.

Either message comes to the PM as the person's would, after its turn if one
runs. What it brings back are proposed tickets and one bundled ask — nothing
starts until the person takes it on.

### Signals

A squad can't see what it doesn't measure, nor notice when the measuring
breaks: in October 2026 the site went 17 days without its analytics tag and the
traffic workflow failed 18 times in a row, and nobody knew. A **signal** is a
project's check of something the squad measures or ships — a shell command or
a product's number read straight from its API, an expectation and a schedule
(`crates/core/src/signals.rs`, `signal_sources.rs`, `runtime/signals.rs`).

**Where they live.** In the squad's journal (`meta` key `signals`), each tied
to one of the squad's projects by name — not in a file in the project, so no
member's commit can change what the daemon runs. Each signal:

| field | |
|---|---|
| `project` | the project's name, as the board names it; the command runs in its folder |
| `name` | short, letters, digits and dashes: `site-analytics` |
| `command` | run with `/bin/sh -c`, stopped after 60 s |
| `expect` | `exit0` (the default), `at_least`/`at_most` a number (the first number printed: `grep -c` printing 0 with exit 1 counts as 0), `equals`/`contains` a text |
| `change_pct` | also tell the PM when the number moves this many percent from the reading before |
| `every` | `30m`, `6h`, `1d` — between 5 minutes and 7 days; 6h by default |
| `source` | `command` (the default), `posthog` or `app_store` — see below |
| `on` | false when the person paused it from a screen: kept, not run |

**API sources.** Product numbers are awkward to get from a shell and a key in
a command would show on the card and in readings, so two sources are read by
the daemon itself (`signal_sources.rs`), outside any fence, with keys from a
file the person saved on an `ask_secret` card (`keys`, `~/…`, checked as
`ask_secret` checks where it saves):

| source | fields | keys' file | value |
|---|---|---|---|
| `posthog` | `posthog_project`, `event` (all events when left out), `days` 1–90 | `POSTHOG_PERSONAL_API_KEY` (personal key, query read); `POSTHOG_HOST` (default `https://us.posthog.com`) | a HogQL `count()` of the events in the last `days` days, via `POST /api/projects/<id>/query/` |
| `app_store` | `app_id` (Apple ID), `days` 1–31 | `ASC_KEY_ID`, `ASC_ISSUER_ID`, `ASC_VENDOR_NUMBER`, `ASC_KEY_FILE` (the `.p8`) or `ASC_PRIVATE_KEY`; `ASC_API_URL` (default Apple's) | first downloads (product types 1, 1F, 1T, F1, 1E…) of the app in the daily `SALES/SUMMARY` reports of `days` days ending the day before yesterday (UTC); a day with no report (404) counts 0. The key needs the Sales role. |

The host a key is sent to comes from the keys' file only — never from what
the PM proposed — so a proposal can't send the person's key elsewhere. The card
shows what is read and from which file (`PostHog 700951 · $pageview · 1d (keys:
~/.config/equipe-site/analytics.env)`); a key never appears in the signal, a
reading, an error (an API's refusal is kept as its status and own words,
blanked) or on a screen. Unless the PM says otherwise an API signal expects
`at_least 0`: it fails only when the number can't be read. Tested against
stand-in APIs in `crates/core/tests/integration/signal_sources.rs`.

**On screens.** Every screen gets the squad's signals with their last 30
readings (`Snapshot.signals`, `Event::SignalsChanged` on each reading or
change; `protocol::signals::SignalView`). The desktop lists them under
Settings, with status, last value and trend, and the person pauses one or
starts it again there (`Command::SetSignalOn`; started, it runs at once). Only
the person sends it; turning a signal on or changing its command still goes
through the PM's card.

For this squad, the three of T-197:

```text
site-analytics    equipe-site  curl -s https://equipe.im/ | grep -c analytics-config          at_least 1
traffic-workflow  equipe-site  gh run list -R equipe-labs/equipe-site -L1 --json conclusion \
                                 --jq '.[0].conclusion'                                        equals success
stars             equipe       gh api repos/equipe-labs/equipe --jq .stargazers_count          at_least 0, change_pct 20, every 1d
```

**Turned on by the person.** The PM's `propose_signal` (and `remove: true` to
turn one off) is checked — a name, a project of the squad's, never a command
of the [blocked](#permission-modes) floor — and put to the person on a confirm
card, as `ask_person` is, showing the exact command, its expectation and its
schedule; the PM's call waits for the answer. Only a yes keeps it, and it runs
at once.

**Run and kept.** Each minute the daemon runs the signals that are due, off
the loop. A run's reading — when, passing or not, what it printed (trimmed, one
line, 200 characters at most) and why it failed — is kept with the last 90 of
that signal (`meta` key `signal_states`).

**Told to the PM.** A signal failing — and not told before — wakes the PM
with a `[Signal · name · failing]` message (after its turn if one runs): what
broke, the command, what was expected and got, and to act now — a ticket to
fix it, or what the person must do (a token, a setting) on a card
(`block_on_person`, `ask_secret`, `ask_person`), never only words. It isn't
told again until the signal has passed once; then the recovery, and any big
move (`change_pct`), go with its next message. With no PM in the squad, a
failure waits to be told at the next reading. The PM reads them with
`signals` (last value, trend over the last ten, `name` for all 90, `check` to
run them now); a routine's message reminds it the squad keeps signals, so the
weekly check-in reads them.

**Security.** A signal's command runs inside a macOS `sandbox-exec` fence the
daemon builds for it: it writes nowhere but a scratch folder of its own
(`TMPDIR`), reads none of what no member's fenced command reads — the person's
browser sign-ins, equipe's logins, the desktop helper's keys, other squads'
folders — and is stopped after 60 seconds. The network is open and `gh`,
`curl` and the project's tools run as the person signed them in: the person
saw that exact command on the card, as they see a member's command that runs
outside its fence. Where there is no such fence (not macOS), signals don't
run. A reading keeps what the command prints, so a signal must never print a
secret; what looks like one — a long unbroken token, a known key prefix
(`ghp_`, `sk-`, `phc_`…) — is blanked before it is kept or shown.

### A conversation being compacted

A member's conversation is sometimes summarized to make room, and every screen
is told while it happens (`compacting` → `compacted` or `compact_failed`; the
snapshot's session carries `compacting` meanwhile — `runtime/compact.rs`). Three
kinds, one set of events:

- **Claude Code's own**, mid-turn, its context nearly full: it prints
  `{"type":"system","subtype":"status","status":"compacting"}` (repeated, with
  `compact_output_chars`, as the summary streams), then `status` `null` with
  `compact_result` `success` or `failed` (and `compact_error`), then a
  `compact_boundary` whose `compact_metadata.trigger` is `auto` or `manual`. Seen
  from Claude Code 2.1.308 on 2026-10-27, both a typed `/compact` and an automatic
  one (forced with `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`). The summary it goes on from
  comes as a `user` line marked `isSynthetic`, not `isReplay`: it is not counted as
  a steer read. equipe never types `/compact` into Claude Code, so its compactions
  are `auto`.
- **Codex's**, mid-turn: a `contextCompaction` item started and completed (the
  app-server's v2 schema, codex-cli 0.154.0; `thread/compacted` is its deprecated
  echo). Not yet seen from a live Codex.
- **equipe's own**, at a desk conversation's start (`refresh_desk`): the last
  messages handed to a fresh conversation, because it grew full or cold (`auto`)
  or the person asked with `/compact` (`manual`). It takes no model, so it begins
  and ends at once. `/clear` hands nothing on and is no compaction.

`estimate_ms` is a guess, not progress: the longest of the last five
compactions of the same engine and model (`~/.equipe/compactions.json`), or two
minutes before there are any (two seconds for equipe's own). A turn that ends
mid-compaction says `compact_failed` just before `turn_ended`.

What the person says meanwhile is never lost: a message sent while the member
works is a steer (Claude Code, Codex) that the engine reads at its next step,
after the compaction; one not read by the turn's end becomes a memo, delivered
after it — the same as at any other moment of a turn. equipe's own compaction
happens before the turn starts, as its prompt is put together.

### Context hygiene

Every model call re-reads the whole conversation, so a conversation that runs on
to the end of a 1M window costs many times what one at a quarter of that does,
and models attend worse to very long contexts. Three squad settings keep what
members read short; all default on, each off with `equipe context-config`
(`--rotation`, `--tool-caps`, `--obsolete-check`, `on|off`; no flag shows the
state, the thresholds and the last week's rotations):

- **Session rotation** (`runtime/hygiene.rs`). As a turn starts, a conversation
  whose last known context (`Session::desk_context`, `Session::context`) reached
  `ROTATE_DESK_TOKENS` (250k, desk conversations: the PM's and the ones the
  person opened) or `ROTATE_TICKET_TOKENS` (300k, a conversation on a ticket)
  goes on in a fresh engine session: its resume handle is dropped (the old
  session stays in the journal), and the turn's prompt opens with a packet from
  `engines::rotation_packet` — the same builder as an engine switch's hand-over
  packet (ticket and its acceptance criteria, the member's notes on it, where
  things stand, files touched, what the person said, the last commands and the
  end of the conversation verbatim), except that nothing is committed or moved:
  the worktree stays. Never mid-turn (it is decided at turn start), and not
  while an approval or a question is open, a hand-in or wait is open, a
  compaction runs or a move to the other engine hasn't opened. A notice says
  *Context refreshed…*, the ticket's record gets a `context refreshed` line, and
  `context_rotations` in the squad journal counts each one (`equipe context-config`
  shows the week's). No model call: unlike Claude Code's own compaction
  (`--autocompact`, a summarizing call over the full context, mid-turn and lossy)
  it costs nothing and loses nothing a model would have summarized away. The
  older `refresh_desk` (full by percentage, cold after an hour, asked for) is
  unchanged and goes first.
- **The engines' own compaction, and the window** (`hygiene::window_for`). Both
  engines have a verified setting, passed per turn: Claude Code's `--autocompact
  <tokens>` (100k–1M, in its `--help`) and Codex's `model_auto_compact_token_limit`
  (`-c`, to `codex app-server`). They are a backstop above rotation —
  `NATIVE_DESK_TOKENS` 300k, `NATIVE_TICKET_TOKENS` 360k — because rotation only
  acts at turn boundaries and one turn can run for hours. Members run on the
  standard window: Claude Code gets `CLAUDE_CODE_DISABLE_1M_CONTEXT=1` (so its own
  compaction comes early), unless the squad set `--window large` or the ticket
  has a line `context: large` in its body, and only then is `--autocompact` passed.
  `--native-compact off` stops the flags; `--window large` allows the large window.
  A ticket always starts on a fresh engine session of its own (each run is its own
  session; only a ticket's own earlier session is resumed when it comes back).
- **Tool answer caps** (`tool_cap`). Every answer of equipe's MCP servers (board,
  desktop, phone, design tools) past ~10k tokens is cut at a line, ending with
  the call that shows the rest. The board is paged by its own arguments
  (`board` with `after` / `status`). Playwright's browser tools are a third
  party's and are not capped by equipe.
- **Obsolete tickets** (`obsolete`). Before a member starts a ticket (`todo`, no
  branch yet) it is checked without a model call: a blocker it depends on was
  cancelled (the board counts a cancelled ticket as finished), or an earlier open
  ticket of the same project, kind and owner has the same normalized title (three
  words at least). Such a ticket is held and the PM is told once, on its brief;
  the PM touches it (`update_ticket`) to let it start, or cancels it. And a run
  still working a ticket that is cancelled, by any path, is stopped and its
  session closed (the person's cancel already did).

### Permission modes

How much a member may do on its own while it works a ticket — the squad's
default, or one member's (`/mode`, chosen at onboarding). At its desk a member
writes only the squad home, as the mode allows (see *Where a member works*), and
a role that doesn't edit never writes a repository, whatever the mode.

| Mode | A member on a ticket | Claude Code |
|---|---|---|
| **plan** | reads and plans; changes nothing | `dontAsk` |
| **ask me** | asks the person before every change and command | `manual`, prompts to equipe |
| **auto** (default) | edits and runs commands inside its worktree; asks for anything beyond | `acceptEdits` + sandbox, prompts to equipe |
| **full access** | anything the person's account can do, except what equipe blocks | `bypassPermissions` |

Two layers, as in Codex (sandbox × approval policy) and Claude Code (sandbox ×
permission modes), with the presets on top (`equipe_core::permissions`):

- **A fence the operating system enforces.** In auto, Claude Code's sandbox
  confines a member's shell commands: they write only inside its worktree and
  reach only package registries and source hosts (`ALLOWED_DOMAINS`), and run
  without asking while they stay inside. A prompt can talk a model into anything;
  it can't talk the kernel out of a sandbox.
- **Questions for everything beyond it**, put to the person. Claude Code sends its
  permission prompts to equipe's `approve` tool (`--permission-prompt-tool`); the
  console shows the exact command, who asks, for which ticket and why, in a fixed
  place above the composer — `y` allow, `a` always allow, `n` decline. Commands
  that reach outside — `git push`, publishing, deploying (`OUTWARD`) — ask even
  inside the fence. A command that must leave the fence asks too, and runs
  outside only when allowed.
- **The fence is the same in the squad home.** A `task` or `action` member in Auto
  writes only inside its worktree of the home — not the home's main, not a
  project; the directories added for reading stay read-only (deny rules), and a
  folder the squad doesn't have is a question, not a read.
- **"Always allow"** becomes a rule for the whole squad (`Bash(npm install:*)`,
  `WebFetch(domain:docs.rs)`), kept in its database and passed to every member's
  turn. A chained command (`a && b`) is allowed once, never as a pattern.
- **Never, in any mode** (`BLOCKED`): `sudo`, `rm -rf /`, force-pushes and the
  like are refused without asking — by the engine (`--disallowedTools`) and by
  equipe, which checks every command of a chain.
- **Nobody answering is a no.** A request waits 30 minutes for the person, then is
  declined; stopping the member withdraws it. Every answer is noted on the ticket's
  record.
- **Sending in the person's name from a desktop app** (`equipe_core::desktop_gate`).
  Before the desktop helper makes an input, the daemon asks `Handle::desktop_gate`.
  In one of the squad's messaging apps (`/send-apps`; Teams, Slack, Mail… by
  default) whatever may send — Return, a click on a button that isn't plainly
  harmless, a drag — waits for the person, in every mode, with the draft, the
  conversation and a screenshot to open (`o`); `a` is never offered. Typing a
  draft, looking and scrolling go ahead; other apps never ask. Payment, account
  deletion, password fields and security settings take no input at all. See
  [DESKTOP-CONTROL.md](./DESKTOP-CONTROL.md#send-gate-t-23).

### The Mac's screen

One mouse, one keyboard: the daemon lets one member at a time use the desktop
tools, and the person always comes first (`equipe_core::desktop`). Every desktop
tool call asks the daemon before it reaches the Mac (`Handle::desktop_ask`) and
says when it has ended (`desktop_done`); the answer is code, not the model's.

- **A lease, across squads.** The first call gets the screen; the others are told
  "frontend is using the screen; you are number 1 in line" and keep their place.
  It passes to the next in line when the member's turn ends, when it lets go
  (`desktop_release`), or after 2 minutes without a desktop call. Looking
  (screenshots, the accessibility tree) waits its turn too: the one who has the
  screen may be halfway through something.
- **The person first.** macOS tells how long ago the last input of any source came
  (`CGEventSourceSecondsSinceLastEventType`). The members' own clicks count there
  too, so equipe tells them apart by *when* they ran: an event outside every
  window in which a member's call was posting is the person's — at the Mac, or
  over Jump Desktop, whose input is synthetic as well. After the person's last
  touch, members' input waits 30 seconds; looking stays allowed.
- **Locked or logged out**, no input (`CGSSessionScreenIsLocked`); members can't
  unlock it. Not knowing — a daemon outside the GUI session — counts as no.
- **`/desktop stop`** takes the screen back from everyone at once and empties the
  line; nothing is let through until `/desktop resume`. The console's header and
  `equipe status` show who has the screen and how many wait.
- Kept in memory only: a restarted daemon starts with a free screen.

### Memory

Claude Code keeps an auto memory per directory, shared with the person's own
sessions there — run naively, a member would read the person's private notes and
write into them. Each member instead keeps its own: equipe moves Claude Code's
auto memory to the member's directory with a setting of the unmodified binary
(`--settings '{"autoMemoryDirectory": …}'`), under
`~/.equipe/squads/<squad>/members/<name>/memory`. It belongs to the member, not a
project: like a person, a member carries what it learned from one project to the
next. What a project needs everyone to know belongs in the repository
(`CLAUDE.md`, `AGENTS.md`), which every member reads.

**The squad's memory** (decided 2026-10-13, T-32). Work that has no repository —
an assistant's errands, taxes, research — had nowhere to keep what everyone
should know, so there are two layers:

| Layer | Where | Holds |
|---|---|---|
| A member's | `members/<name>/memory/` (above) | how it works: its own knack and lessons |
| The squad's | `home/memory/` (`equipe_core::squad_memory`) | what everyone needs: facts about the person (preferences, schedule, the services they use), decisions, recurring deadlines, terms, contacts |

- **One fact per file**, `memory/<name>.md`, with a frontmatter: `name`,
  `description` (the one line the index shows), `kind` (`person`, `decision`,
  `deadline`, `term`, `contact`, `other`), `updated` (a date) and `by`. A file
  without one — dropped in by the person — is a fact too, named for its file and
  described by its first line.
- **equipe builds the index, not the members.** `memory/INDEX.md` is made from the
  files' frontmatter, so it can't drift from them: a file the person adds, fixes
  or deletes is in — or out of — the index on the next turn.
- **Reading: in the charter, every turn.** Each member's charter carries the index
  (up to 150 lines; past that, a pointer to `INDEX.md`) and the memory's path; a
  fact's body is read when it bears on the work — from the home at the desk, as an
  added directory on a ticket. The charter is rebuilt every turn, so a member
  started later, a resumed one and a Codex member (no file tools) all know the
  same. Not `home/CLAUDE.md`: equipe writes none there (the person's or the PM's
  is theirs), and a charter reaches every engine and every place a member works.
- **Writing: equipe's `remember` and `forget` tools**, from the desk and from a
  ticket alike — on a ticket the home is only read, and a tool is how a member
  writes past that fence without opening it. `remember` takes a name, the line, a
  kind and an optional body; the same name updates the fact (so a duplicate is an
  update), and `forget` removes one that turned out wrong. Each is saved in the
  squad's folder at once, by the member (`pm: remembered tax-filing: …`), shown to
  the person (*"✎ pm remembered for the squad: … · /memory shows what the squad
  knows"*), and taken back with `/home undo` like any change there. Members are
  told to write facts only through the tools.
- **What the person wrote wins.** Before a tool writes, whatever the person changed
  in `memory/` is saved as theirs; a fact whose latest change is theirs isn't
  overwritten until the member asked them and calls again with `confirmed`.
- **The person sees and fixes it.** `/memory` (and `equipe memory`) opens the
  folder in Finder and lists the facts and the latest changes; `/memory changes`
  lists the last ten changes to the memory alone.
- **Tidying.** Past 60 facts (`CROWDED`, a few screens of index) the PM's charter
  asks it to propose a ticket that merges overlapping facts and drops stale ones.
- **No secret values** (with T-31): the charter says to remember where an original
  is (`outputs/T-12 …/id.pdf`), never a resident registration, card or account
  number or a password, and `remember` refuses what looks like one (a registration
  number, a Luhn-valid card, an account-shaped run of digits; phone numbers and
  dates pass).
- **Private to its squad**: the memory is inside the home, which other squads'
  members can neither read nor be told about (see *The squad home*).

Members are told they run inside equipe without a screen, so they never ask the
person to press keys or change Claude Code's permission mode — equipe sets it.

### Where the plans went

A person's Claude and Codex plans are shared by everything signed in to them: equipe's
members, and the person's own Claude Code and Codex sessions. `equipe_core::plan_use` shows
where each went.

- **What is read.** Every Claude Code transcript (`$CLAUDE_CONFIG_DIR/projects` or
  `~/.claude/projects`, `**/*.jsonl`: each request's `usage`, once per message id, its output
  as last written) and Codex rollout (`$CODEX_HOME/sessions` or `~/.codex/sessions`,
  `rollout-*.jsonl`: each `token_usage_record` by response id, else the growth of
  `token_count` totals). Only lines that can hold usage are parsed, into the few fields
  needed; the conversation is skipped as it is parsed and never kept. Nothing else in those
  folders is opened — never `auth.json` — and nothing leaves the machine.
- **Incrementally.** Each file is read on from where it was left (a byte offset per file
  in `<home>/plan-use.db`); a line still being written waits. The ledger keeps ten days of
  hours: tokens by kind and requests, by engine, model, the engine's session and folder. A
  pass runs every minute off the loop; a first pass reads only files written in those ten
  days. Only the person's own equipe home reads transcripts (`EQUIPE_PLAN_USE=on|off`
  overrides).
- **Members' turns.** Each turn's tokens by kind, model, engine and the engine's session
  are kept with it in the squad's `turns` table: they place a session's hours with its
  member and ticket, and stand in for an engine that leaves no transcript here.
- **Whose.** A session a squad's journal knows is its member's (and ticket's); a folder
  under `<home>/worktrees/<project>/t<N>-…` is ticket N's; anything else under equipe's
  home is equipe's; the rest is the person's own, by folder.
- **Load, not tokens.** Raw totals are mostly cheap cache reads. Each kind of token is
  weighed by the model family's published API prices (`plan_use::weights`, one table kept
  by hand, never fetched): a share is of that load, and of the plan's week — its share of
  the week's load times the week's used percent.
- **Telling.** One ticket, or the use outside equipe, taking 5% of a week in three hours is
  told to every screen once (`plan_burn`). The Usage screen asks with `plan_use`.

## Desktop

`equipe-desktop` renders the same core in a native GPUI window. Its rules
("draw nothing when nothing changed", logs never in UI memory) and measurements are
in [DESKTOP.md](./DESKTOP.md); the stack research behind it is in
[research/desktop-stack](./research/desktop-stack/README.md).
