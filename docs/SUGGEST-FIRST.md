# Suggest first

Work the team thinks of by itself is a suggestion the person starts with one tap, not work that runs on its own. People
turn the team up as they come to trust it. This page is what the engine does about it; a hosted service can drive it
(equipe's cloud sets it from its "work dial").

## The team's own work: `Kind::Initiative`

A level in the squad's autonomy policy (`protocol::autonomy`), set with `set_autonomy initiative <level>` like any other
kind. Unset (`Policy::initiative == None`), nothing changes: the scope gate (`core/src/scope_gate.rs`) works as before.

| Level | A ticket a member or the PM files that serves none of the person's requests |
| --- | --- |
| ask | Waits as a proposal; the PM puts it to the person and links it to their request once they say yes. Only a broken finding (S1/S2) or a tiny fix of the person's own work goes on. |
| decide_and_tell | The hosted rule on any squad: small, safe fixes and follow-ups of asked work go on; new features and anything bigger wait. |
| just_do | Nothing waits. |

Never gated, at any level: what serves a request, what is cut from a plan the person approved, what the person filed,
and equipe's own quality checks (design QA, independent reviews, "main is red"), which never come through the gate.
`EQUIPE_SUGGEST_FIRST=off` reads every squad as unset.

## Stops, in part

A stop (`stop_work`, `protocol::requests::Stop`) can now cover:

- `app`: one project's work only. A pause (`scope: "all"`) of one project holds that project's tickets; other projects
  go on.
- `kinds`: kinds of work by ticket label (`design`, `feature`, `fix`, `chore`, `deploy`, `check`).
- `except` (pauses): what goes on all the same, by words its titles have or `app:<name>`: "stop everything except the
  app stores" is `scope: "all", except: ["app store"]`.

`stop_work` with `lift` and `only` lifts part of a stop: a pause adds `only` to what goes on; a stop of a kind of work
stops covering `only` (and is lifted whole once nothing is left). The PM never has to lift everything for one thing.

## What a turn is for: `x-equipe-work`

Every model turn carries `x-equipe-work: asked | check | outage | unasked` (`core/src/work_kind.rs`) next to its other
`x-equipe-*` tags, so a ledger can tell quality checks and outage fixes from the person's own work and from work nobody
asked for. It is a label only.
