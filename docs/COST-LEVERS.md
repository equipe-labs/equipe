# Cost levers for hosted teams

A hosted team pays for every model call with credits, through a gateway that prices each call from the usage the
provider reports. These are the engine's parts of keeping that spend honest. All of them apply only on the **credits
profile** (`EQUIPE_AI=credits` in the daemon's environment, set by the hosted machine's setup) unless it says otherwise: a
person's own Claude plan, and every other provider, behave as before.

Code: `crates/core/src/cost_levers.rs` (profile, attribution, caps, effort), `runtime/heartbeat.rs` (PM wakes).

## Attribution

Each Claude Code turn carries `x-equipe-member`, `x-equipe-role`, `x-equipe-ticket` (`T-12`) and `x-equipe-turn` request
headers (Claude Code's `ANTHROPIC_CUSTOM_HEADERS`, merged with whatever was already set). The turn kind is one of
`pm_wake` (equipe woke the PM: a notice, a hand-in, a routine), `pm` (the PM answering or planning), `ticket` (a member's
lane), `design` (a designer's lane), `design_qa` (the light reviewer) and `desk` (a member's own conversation), and
`pm_note` for a PM turn a platform note started while the PM was at rest (a `pm` turn in every other way: same model,
effort, tools and cache lifetime). A ticket's lane also carries why it runs on its tier, as the ticket's model stood when
the lane opened: `x-equipe-tier` (a tier code, or `own`), `x-equipe-tierby` (`rule`, `person`, `escalation`),
`x-equipe-reason` and `x-equipe-classified` (`TierReason` codes) and `x-equipe-risk` (risk tag codes, comma-separated);
a tier set or an escalation while the lane runs shows on the next lane. Values are short plain tokens (letters, digits,
`-_.@`); never a prompt, a path or a person's words. The gateway strips them before the request goes upstream and keeps
them in the ledger line, so spend can be told by role, ticket, kind of turn and tier cause.

## PM wakes

Every turn the PM takes reads its whole context, and a cold one writes it again, so a wake that cannot change anything is
money for nothing.

- Notices that only inform the PM no longer wake it. They are kept and go with its next message: a bottleneck
  escalation (the line itself says to bring it up in the next message to the person), and the digest of work members
  landed themselves (it says there is nothing to do if they are fine).
- What the heartbeat hands the PM in one pass (reminders to review, uncovered requests, stale waits, an idle board, a
  failing self-watch) goes in ONE wake, in the order it came, instead of one turn each.
- Everything that needs a decision still wakes the PM at once: the person's messages, questions, a ticket handed in, a
  ticket handed back, a signal that fails, a lane that couldn't start.

## Limits on what a turn drags along

- Claude Code's own Bash output is cut at 15,000 characters (its default is 30,000) and an MCP answer at 10,000 tokens
  (its default is 25,000; equipe's own tools already cut at 10,000, `tool_cap`). Reading a file is not limited: a file cut
  short costs more steps than it saves.
- A member's lane that no tier or person gave an effort (the PM's and the designer's are never touched) runs at
  `medium` instead of Claude Code's `xhigh`.

## Building directly: reviews, design QA, budget stops (2026-12-06)

On a hosted team that builds directly (`EQUIPE_DIRECT`, on unless said off):

- **Reviews only where they earn their cost** (`review_gate::lean`). Equipe's deterministic checks decide "done": the
  build, the design precheck, `qa_check` with its scenarios, the deploy answering. The security reviewer is added only
  for risky work (money, sign-in or accounts, personal or health data, a migration or a secret, eight or more server or
  data files changed, or a ticket equipe already raised because its checks kept failing); QA's own model run only where
  the scripted scenarios did not run or did not pass. No review for work the platform's monitor opened or a tiny change
  (a few words, a colour, a speed tweak), unless it touches money, sign-in or data. Reviews run on the standard tier;
  a second round only for the reviewer that sent the change back, on its own points. What was skipped and why is a
  `reviews skipped` event on the ticket.
- **Design QA never holds "done"** (`design_qa::RouteAsk::lean`): the precheck still refuses a new S1/S2; a designer's
  own turn holds a change only for a waived finding or the person's own ask; everything else goes into the daily review.
- **A budget stop carries on** (`spend::carry_on`): on any hosted team, the first time a ticket passes its token budget
  it goes on in the same conversation with one more budget, instead of going to the PM (which put work back without
  its conversation, or narrowed it into a new ticket that started from nothing). The mid-turn "finish now" comes only
  past that room. The second stop goes to the PM as before; the PM's card says going on keeps the conversation.
- **The first version is told when it is live**: a `deploy_site` that put a product's first version live with its
  checklist passed wakes the PM once to tell the person, while the builder goes on finishing.
- **The quick-edit lane is on** for every hosted team unless its machine says off (`~/.equipe-quick-edit`).

### Cheapest builder first (a switch, off by default)

`cost_levers::cheap_builder`: every builder's lane starts on the standard tier (Sonnet, medium), whatever risk its
words carry; risk decides the review, not the builder's model. Work that keeps a stronger tier (a broad change, the
starter brand) runs on strong (Opus, medium), not deep (Opus, high). Escalation is the safety net: a send-back or a
second failed self-check raises the next lane one tier, in the same conversation.

With the switch on, the review decides what the builder's tier no longer does (`review_gate::cheap_floor`), on a
squad that has a security reviewer:

- any change to a server or data file gets the security review, whatever its words or however small its title;
- so does a change whose `qa_check` reports reads that answered without sign-in (`flows.open`, when the platform sends
  it), even when no server file changed;
- work the platform's monitor opened by itself (its own fix of a slow or broken page) still goes by the checks alone;
- QA's own run is decided as before.

The review reads the switch when the change is handed in, not when its lane started: a switch turned off in between
gives that change the old review rule. Without the switch the reviews are exactly what they were; a test holds the rule
to that, and to only ever adding the security review.

- All hosted teams: `EQUIPE_CHEAP_BUILDER=1` in the daemon's environment (the team machine's `start-daemon.sh`), read
  at each lane start once the daemon runs with it.
- One team: `1` (or `0`) in `~/.equipe-cheap-builder` on its machine. It wins over the environment and is read at each
  lane start, with no restart and no engine release.
- Each snapshot says which rules ran (`cost_policy`: `direct`, `cheap_builder`, `quick_edit`).

### The platform's review judgment (a switch, off by default)

`cost_levers::review_judge` (`1` in `~/.equipe-review-judge`, else `EQUIPE_REVIEW_JUDGE`, on a hosted team that
builds directly) lets a small model on the platform read the change —
its ticket, the facts of what it changed and the diff of the files handed in (what a merge of main brought into them
left out, `origin`'s main too), server and data files first, up to 24,000 characters — in place
of the word rules on the ticket (`crate::review_judge`). It is asked only where it could change a review: the security
reviewer is a candidate, the work is not the monitor's own, and no fact forces the review already (checks that kept
failing, a large server change, data answered without sign-in on a cheap builder's squad). The change waits for the
answer (30 s at most, reading the diff included), and the PM cannot accept it meanwhile:

- judged: its tags decide the security review (auth, payments, migration, security, concurrency or personal data add
  it; none leaves it out), in place of the words and the cheap builder's floor; the facts still force it;
- unjudged or blocked (no answer, an error, an answer outside the contract, switched off on the platform, the
  platform's hour spent): the security review is added. It never goes back to the word rules.
- lost on a restart (the wait is held in memory; the ask is on the ticket's record, with the reviews no judgment would
  give it): when the PM tries to accept it, those of them not yet made start and the change waits for their verdicts.
  It counts as decided only once every review it got is on record ("reviews decided" on the ticket), so a restart at
  any point, even between two reviews, brings it back.

An answer for an earlier hand-in of the same ticket is dropped, and a change no longer waiting (cancelled, sent back)
is not resumed by its answer.

With the switch off nothing of a change is read for it and nothing is sent: the review rule is exactly what it is
without it (above). The platform holds its own switches; the engine's only decides whether it asks.

## Levers behind a switch (off by default)

`cost_levers::Lever`: each is its own switch, on a hosted team that builds directly, read at each turn like the cheap
builder's: `1` (or `0`) in the team machine's home folder file, else the fleet's environment, else off. With a switch
off nothing changes. A call a lever shaped carries `x-equipe-lever` (its codes, comma-separated) in the ledger, so the
platform's report can tell it fired and what those calls cost.

| lever | code | team file | fleet env | what it does |
|---|---|---|---|---|
| PM notes for the person | `pm_quiet` | `~/.equipe-pm-quiet` | `EQUIPE_PM_QUIET` | The person's waits gone stale reach the PM with its next turn, not in a turn of their own: they ask nothing of the PM, and the person has equipe's notices and escalations for them already. The turn that reads them is tagged. |
| Everyday tools up front | `tools_loaded` | `~/.equipe-tools-loaded` | `EQUIPE_TOOLS_LOADED` | A builder's or reviewer's lane gets the few board tools it uses on nearly every ticket (`cost_levers::preloaded_tools`: its checklist, the hand-in, its estimate and notes; a reviewer's verdict) in its prompt from the first call (`equipe mcp --preload` marks them `anthropic/alwaysLoad`), instead of behind Claude Code's tool search, which spends a whole call, the conversation read again, to fetch each. The rest of the board stays behind the search: it is about 16k tokens, re-read on every call. |
| Earlier compaction | `early_compact` | `~/.equipe-early-compact` | `EQUIPE_EARLY_COMPACT` | A builder's or reviewer's lane compacts its conversation at 100k tokens (`CLAUDE_CODE_AUTO_COMPACT_WINDOW`) instead of near the model's whole window, so a long lane's later calls re-read less. The designer's lanes, the PM and desks are left as they are. The most likely of the three to cost quality: a compacted lane works from a summary. |

Measurement, not a switch: a PM wake's cause (`x-equipe-wake`) is read from the wake's own words. What equipe gathered
for the PM since its last turn rides along with whatever woke it, and its hand-ins and landings no longer make a
routine or a failure count as `hand_in`; a turn that is only that briefing is `briefing`.

## Tried and not applied

- **Routine screens on the standard tier (Sonnet) when a hosted team's ticket names the fixed stack.** Cost per
  accepted ticket fell 46%, same smoke-check pass rate, but a blind Opus judge preferred the Opus build in 3 of 3 pairs
  (visual 8.1 vs 7.0, clarity 8.3 vs 7.5). Not applied; the existing rules for routine, checked changes are unchanged.
- **A limit of two designer rounds in design QA.** Of the 5 valid paired loops, 3 needed 3 to 4 rounds to clear a blocker,
  so the limit would have shipped them with the blocker open. Not applied.

## How they were checked

See the measurement notes in the cloud repository's `docs/cost-levers-ab-2026-11-22.md`: fixed ticket specs on a fixed
repository snapshot, current against changed, three runs each, cost per accepted ticket, bounce-backs, smoke-check pass
rate, precheck S1/S2 counts and a blind Opus judge.
