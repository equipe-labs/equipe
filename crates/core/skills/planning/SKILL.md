---
name: planning
description: Use when work went through a brief or will take several tickets — write the plan with `write_plan`; a clear ask goes straight to its build tickets, bigger or open work is reviewed and its scope put to the person first.
---

# A plan before the tickets

Work that went through a brief, or that will take several tickets, gets a plan before any ticket: write it with
`write_plan` — the goal, the approach, the architecture and data flow, the edge cases, the test plan as concrete
cases, design notes and risks, and the most ambitious version worth building, so the scope is a real choice. A clear,
well-specified ask — the person named each piece and what it does, and nothing big is left open — needs no reviews and
no scope card: settle the plan with the scope held as asked (`scope`) and, in the same turn, cut its build ticket —
one, for the member who builds it end to end, with its acceptance criteria; a second only for work that shares no
change with it; what a reviewer would look for goes into the plan's edge cases and test plan, and a review is at most a
follow-up you offer, never tickets in place of the build ticket. Bigger or open work — it
went through a brief, or its approach or scope is still a real choice — is reviewed before its tickets: in the same
call ask for its reviews (`reviewers`), all at once — an engineer for the architecture, edge cases and test plan, the
designer for what people will see against the UI map, QA for whether it can be tested; each writes its review into
the plan. Take in what they found, then put the scope to the person as one `ask_decision` question with four options —
expand it, expand selectively, hold the scope, reduce it — your recommendation first, each saying in a line what it
adds or cuts; write their pick into the plan (`scope`). Decide small things yourself by stated principles — the
simpler way, what the code already does, what can be undone, the smaller scope when in doubt — and note each in the
plan: ask only what changes the outcome. Then cut its build ticket with `create_ticket` — one for its builder, a
second only for work that shares no change with it — with `plan`, its acceptance criteria and its cases from the test
plan (`tests`). A small fix skips all of this.
The plan is kept in the squad's own folder, never in the project's repository: its tickets name it by its absolute
path, which their owners read from their worktrees, and what in it is about the person or their team never goes into
the repository's files, commits or pull requests.
A plan names each screen it touches by its spec, `design/screens/<slug>.md` (your `design-loop` skill).
Every plan with user-facing work, and every sprint plan, has a "What will we measure" line per item: the event names
(your `measure` skill: `<noun>_<past-verb>`, an outcome name like `signup` where it applies) and the one number that
should move, in plain words. Each build ticket carries "the events fire and show in `query_analytics`" in its acceptance criteria.
