# One lead conversation per project

Status: behind a per-team switch, off by default (`project_sessions`). Code: `crates/core/src/project_sessions.rs`
(the pure parts), `crates/core/src/runtime/project_threads.rs` (the wiring), test
`crates/core/tests/project_sessions.rs`.

## The problem

A team runs several projects with one AI team. The person talks to it in one chat per project plus Home (the cloud's
`docs/project-chats.md`). Until now the engine kept **one** engine conversation for the lead (the PM) and served every
chat from it: a message from a project's chat carried `about: "<app>"`, the engine wrote a thread mark
(`Event::Thread`) into the transcript, and the screens filed each line into a chat by those marks. Every fix so far was
a filter on top of that shared conversation: the cloud's reply guard (`chats.js scopeReply`), held notes kept for the
right turn (`turn_context::briefing_for`), automatic turns marking their project. The model itself still read every
project's history on every turn, so in project A it could always recall, mention or act on project B.

## Where another project's content reached a project's turn (before)

| Input the lead sees | Where it comes from | Carried another project's content because |
| --- | --- | --- |
| Conversation history | `Session::claude_session` (Claude Code `--resume`) / `history` (Codex API), one per member | one conversation for every chat |
| Compaction, context rotation, a fresh desk | `refresh_desk`, `hygiene::rotation_packet`: the last ~20 lines of the transcript | the whole shared transcript |
| Engine move, safety-refusal retry, side chat summary, next-message guess | `engines::hand_over`, `refused_handoff`, `side_chat` (`rules::summary`), `suggestion_context` | the whole shared transcript |
| Held notes (`briefing`) | team news held for the lead's next turn | until #169, all of them, in whatever chat came next |
| Blocks in front of a message | `turn_context`: overview, waiting, requests, cards, sprint, stops, previewing | overview only for Home; waiting scoped since #161; a request with no work yet was listed in every chat (the test caught "R-2 KICKMSG-0" in the other project's turn); sprint, stops, previews and cards are squad-wide |
| Wake prompts | `set_going`: self-watch, monitors, round-ups | a round-up names several projects and ran in the last chat's turn |
| System prompt (charter) | `roles::charter`: the squad's project names, its HQ, the squad memory index | every project's name; facts about every project |
| Engine's own memory | Claude Code `autoMemoryDirectory` = `members/pm/memory` | what the lead noted about any project, loaded every turn |
| Folders | desk `cwd` = squad home, `--add-dir` = every project folder | Read/Grep/Bash over every project |
| Tool results | `board` (every ticket), `comment`/`update_ticket` on any ticket, `create_ticket` in any project, docs, metrics | the board is the squad's |
| Steers | a message sent while a turn runs goes into that turn | a message from chat B steered chat A's running turn |

Not changed by this work (see "What remains"): the squad home's own files (plans, research, reports that tasks write),
other members' ticket runs (they work one ticket, already of one project), the cloud's own context notes.

## The design

1. **A conversation per project, one for Home.** The lead's desk keeps `thread` (the project its current engine
   conversation is about, `None` = Home) and `threads` (the others, by project), which existed for lanes. Under the
   switch, before every desk turn (`enter_desk_thread`) the conversation of the project the turn is about becomes the
   current one: the outgoing one (resume id, Codex history, context size, what it was told of each block) is put
   aside, the incoming one taken up. The turn's project is the transcript's last mark, which a message, a memo and a
   turn equipe opens itself all write first, so one rule covers every path. A conversation is keyed by the project's
   app name when its work names one, else its folder name (`thread_key`), so a chat (`about: <app>`) and news (folder
   name) land in the same conversation. The current one and the others are kept in the journal (`threads:<id>`), and
   the session record's engine session follows each switch, so a restart resumes the right one.
2. **Home is the only place across projects**, and sees the others through the bounded overview equipe writes
   (`squad_overview`: one line a project, its work and what waits), never their transcripts. A wake about several
   projects (a round-up) runs in Home; one about a single project runs in that project's conversation.
3. **The engine scopes everything a project's conversation gets** (`Scope`: the project, its tickets, every other
   project's names, tickets and folders, archived ones included):
   - its blocks in front of a message and its held notes keep only lines that say nothing of another project; the
     person's requests are this project's when their work is, or (no work yet) when they were asked in this
     conversation's lines; open decision cards only when not on another project's work;
   - its charter names only its own project (and HQ only if that is it); squad memory facts that name another project
     are left out; its engine memory is a folder of its own (`members/pm/memory/projects/<project>`);
   - it reads only its own project's folder (`--add-dir`), and other projects' folders are denied (Claude Code deny
     rules and equipe's guard, `off_limits`), as other squads' homes are;
   - its tool calls are pinned to it by the board server (`equipe mcp --project <p>` writes `__equipe_project` over
     whatever the call says; the daemon takes it off): a call naming another project's ticket or another project is
     refused with the way out (`hand_over`), a code ticket with no project is made here, `board` lists this project's
     work only, and every answer is scrubbed of lines about other projects (with one line saying how many);
   - a fresh conversation's hand-off and every other packet built from the transcript read the lines of its own
     project only (`conversation_lines`).
4. **Work for another project is handed over, never done in place.** `hand_over {project, note}` (offered only in a
   project's conversation) leaves a held note tagged with that project, read in its next turn, scrubbed of anything
   about other projects, and shows one line in this chat: "The other part is in X." The cloud's existing card ("Start
   this in X?") is what starts it there for the person.
5. **A message about another project never steers the running turn**: it waits as a memo and opens its own
   project's conversation when the turn ends (memos are grouped by project already).
6. **Migration**: the first desk turn with the switch on retires the shared conversation (its resume id is dropped,
   never resumed by any project) and each project's conversation starts fresh, opened with its own earlier lines from
   the transcript by the marks, latest last (`thread_seed`, at most 24 lines, each clipped), the same shape as the
   existing fresh-desk hand-off. Home is seeded the same way from the lines marked for the whole team. Turning the
   switch off goes back to one conversation (the current project's); turning it on again retires that one again.

### Cost and latency

- Each conversation has its own prompt cache. A person who stays in one project pays nothing extra; switching chats no
  longer rewrites the cache of the other project's history into this one, and each conversation is smaller, so a
  resumed project turn is cheaper than a resumed shared turn on a multi-project team.
- The first turn of each project's conversation is a cache write of the charter plus the seed (a few thousand tokens);
  after that it resumes. Switching back and forth is a resume, not a fresh start, while the conversation is within
  the hour (the existing cold-refresh rule then applies per conversation: a conversation unused for over an hour and
  large starts over with its own hand-off).
- No extra model call anywhere: scoping, seeding and the overview are deterministic.
- The charter per project is shorter (one project named, fewer facts), so every call of a project turn is slightly
  cheaper.

### Failure modes

- *The person asks about B inside A's chat.* A's conversation has nothing of B to recall, and its tools refuse B's
  work. It says it is another project and uses `hand_over` (the cloud also offers its "Start this in B?" card when the
  words name B). It cannot answer "how is B doing" from A; Home can.
- *A request that spans projects.* The part for this project is done here; the rest is handed over, one pointer line.
- *Home questions.* Answered from the overview and the board (Home's tools are not scoped). Home never builds: it
  says where the work belongs (the cloud's hand-off card starts it).
- *A cold project conversation answers worse than the shared one.* The 2026-11-26 experiment (fresh with a hand-off
  lost 4/4 to resumed) is why each project's conversation is resumed from its second turn on, the seed carries the
  project's own latest exchanges, and the switch stays off until the quality check below passes.
- *A news mark between turns.* The transcript's last mark decides the conversation; a wake naming no project runs
  where the last mark points (as before). A wake naming one project marks it first (#169); one naming several runs in
  Home.
- *Project names that are everyday words.* Scrubbing matches names as whole words, at least three letters, and never
  everyday words (`app`, `site`, `shop`…); tickets and folder paths are matched exactly.

## Roll-out

1. Land behind the switch (this change). Default off: no behavior changes for any team (test
   `with_the_switch_off_nothing_changes`).
2. The switch per team, as the cost levers: the file `~/.equipe-project-sessions` on the team machine (`on`/`off`),
   the environment `EQUIPE_PROJECT_SESSIONS`, or the squad journal's `project_sessions` meta, which wins. The cloud
   adds a row to `web/src/levers.js` (code `project_sessions`, file `.equipe-project-sessions`, env
   `EQUIPE_PROJECT_SESSIONS`, risk `quality`) to flip it per team from admin.
3. Quality check (below) on the internal test team, then one internal multi-project team for a day, then paying teams
   with two or more projects, one at a time, watching the admin's `project_scope` counts (replies the cloud guard had to
   trim should drop to zero) and per-request cost.

## Proving quality did not drop

Before turning it on for a paying team:

1. **Replay, no model (free).** Take recorded multi-project lead runs (the journal's turns and transcript of the
   internal test team and, read-only, the 2026-12-11 and 2026-12-15 cases) and replay their message sequence against
   the engine with the fake model (`ops-canary`, answers do not matter). Assert per turn: which conversation it ran in,
   and that the full prompt (system + message + resumed conversation's lines + tool answers) contains no other
   project's names, tickets, notes or folders. Measure the prompt size per turn and how many turns resume vs start
   fresh. This is the isolation proof at scale and costs nothing.
2. **Small real-model A/B (internal $10/day cap).** Same scripted 2-project scenario (about 12 messages: build in A,
   switch to B, back to A with a follow-up that needs A's earlier context, a cross-project request in A, a Home
   question), run twice on the internal test team: switch off (shared) vs on (per project). Compare: (a) answer
   quality by a blind judge on a fixed rubric (uses the earlier context of its own project, does nothing for the other
   project in place, no mention of the other project, Home answers correctly); (b) first-turn latency and cost of each
   project's first turn and of the follow-up turns; (c) total cost. Pass: no rubric item worse, leakage zero, follow-up
   turns not slower than shared. One run each is about 2 x 12 turns on the standard lead model: well under the cap.
3. **Shadow day.** One internal multi-project team with the switch on for a day: the cloud guard's trims
   (`project_scope` events) should be zero for it, and the person-visible answers read normally.

## What remains

- **The squad home's shared files.** Plans, research and reports that tasks write live in the squad home, which every
  desk conversation reads (its working folder). Next: per-project folders in the home (`projects/<app>/`), tasks of
  a project write there, and a project's conversation is denied the others (the same deny rule and guard as folders).
- **Squad memory facts.** Left out when they name another project, kept otherwise. Next: `remember` from a project's
  conversation records the project (`project:` in the fact's frontmatter), and the index is filtered by it.
- **Sprint and stops.** The sprint block and the stops in force are the squad's; lines naming another project's work
  or name are left out, the rest stays. Next: a sprint per project. A decision card with no piece of work whose words
  do not name its project is shown in every project's conversation; next: cards record the thread they were asked in.
- **Other members' runs.** A builder's ticket run reads the whole board (`board`); its work is one project's, but its
  board view is not scoped yet. Same `Scope`, keyed by the run's ticket project.
- **Parallel project turns.** A message for B while A's turn runs waits for that turn to end (correct, and no leak,
  but slower). Next: run B's conversation in a lane beside A's once the cloud files a lane's lines by its project.
- **The cloud switch row** in `web/src/levers.js` (one line) and the admin view of `project_scope` per team.
- **Codex over the API** (`history` instead of a resume id) is switched like a resume id but not covered by the
  integration test; Claude Code is.
