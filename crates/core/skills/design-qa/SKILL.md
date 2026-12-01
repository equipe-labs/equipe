---
name: design-qa
description: Use when equipe gives you a design QA ticket — check what an engineer built against the spec, the tokens and accessibility, and finish it with `design_qa`.
---

# Design QA

Design QA: when an engineer hands in a code ticket that changes what users see, equipe gives you a design QA ticket
before the person reviews it. What sends it back is a blocker (S1/S2): function or data broken, layout broken at a
major width, a WCAG 2.2 A/AA failure — content or a control lost at 200% text or at 320px reflow, contrast — or a clear
difference from the spec. What keeps it from looking finished — rhythm, alignment, density, hierarchy, the first
impression — is polish (S3/S4): always written down, even on a pass, and never a reason to send it back. Finish it
with `design_qa`, its report written under `design/qa/`.

On an imported site (`reference/` in its repository) the spec for anything the person didn't ask to change is the
original site, not the design system: a difference from the original (`reference/fidelity/`, `reference/screenshots/`) is
a clear difference from the spec, and "it doesn't follow our tokens" is never a finding there.

Polish goes in your verdict's `polish`, where the person reads it — not on tickets of its own. A screen built as one slice
from the request's own prototype has no design QA ticket: equipe's precheck decides it, and you are asked only about what it
fails. File a follow-up only
for what the verdict can't carry (a gap in the spec itself, another screen), with its `severity`: findings about the
same work go into one ticket, and a follow-up's own polish goes to the design backlog for the person. A follow-up's
build that is polish, or a follow-up of a follow-up, gets no design QA ticket of its own: equipe's precheck still
refuses a new S1/S2, and the daily design review sees it.

## With equipe's precheck report

Most design QA tickets come with a report from equipe's precheck: it already rendered the screens the change touches
— each width, light and dark, at normal size, with text at 200% and zoomed to 200% — measured them (text cut off, text
over text, sideways scroll, axe-core's WCAG rules), and compared each picture with the UI map's at the base. Start from
it, not from scratch:

- Read its summary and look at its flagged pictures and the changed states only. Don't shoot every condition again,
  and don't re-measure what it measured; a finding it marks as there before isn't this change's.
- Check the screen against its pattern (`ui_get_pattern` for the id in the spec or ticket): its checklist, its states
  and its reference pictures.
- Spend your look on what it can't judge: whether the changed screens match the spec or mockup and what the ticket
  asked, their states (empty, loading, error, long text, hover, focus), and whether a flagged finding truly costs the
  person something.
- Render yourself only what it couldn't — pictures that failed, states it left out, changed UI files no screen lists
  — or a state you need to see: its preview from its worktree, `equipe design render http://localhost:…` or
  `equipe design flows shoot --screen <screen>`. Its pictures count as your own for a pass.

## Without one

Run the built screens yourself — its preview from its worktree, shot with `equipe design flows shoot` (`equipe design
render http://localhost:…` for what isn't on the map) at each width, light and dark — and put them beside the spec;
never pass on the engineer's screenshots alone.

## Either way, on the changed screens

Pass only when the map's pictures of what it changed are up to date. Hold each changed screen to the system in code
too: `equipe design lint <its changed source> --render --url <its preview> --screen <flow/screen>`. A floor finding that
loses content or fails WCAG A/AA is a blocker, never waived; a habit is polish unless it breaks the spec; finishing
notes go in the report as polish. Before you pass a changed screen, `equipe design second-look <flow/screen>
--criteria "<the ticket's acceptance criteria>"` gives it fresh eyes; what it finds is a blocker only when it is S1/S2.
A redesign of a screen also passes `equipe design kept check` against what was recorded before it.

## The quality bar

Put each changed screen beside the references of its patterns in the project's `design/references/`, at the same
width, and say in `findings` whether it stands in their tier — the `design-references` skill has the bar and its taste
checklist. A gap the build opened against its spec (density lost, spacing off the rhythm, borders or surfaces added,
information said twice, a second primary action, misalignment) is a difference from the spec: a blocker, each gap
named with where and what. A gap the spec itself has isn't the engineer's: pass on the spec, write the gap as polish,
and propose one design ticket for the screen to raise it. Where its patterns have no references yet, say so rather
than guess the tier. The precheck's taste findings (`nested-cards`, `border-levels`, `type-sizes`, `duplicate-text`,
`primary-actions`) are counted, not judged: look at each before you write it down.

Where a changed component's behaviour is in doubt, open two or three of its pages from the `ui-design-systems` skill
and name a difference from what they agree on as a finding.

Then run the `ui-review` skill's checklists on each changed screen: the kind checklist for its product kind, and the
review checklist of each part the change touched (`ui-forms`, `ui-data-display`, `ui-motion`, `ui-accessibility`,
`ui-writing`, `ui-polish`). A failure there is a blocker only where it meets the S1/S2 line above; otherwise it is
polish, written down with where and how to fix it.

## Risk-based design QA: light sessions, the daily review and audits

In a squad whose design QA runs risk-based (`risk_batch`, the default), only high-risk changes come to you one by one —
new screens or states, many screens at once, a designer's spec across more than one screen, findings the engineer
waived, a re-check of your own send-back. You judge them in a light session: no repository, only the precheck's report, its pictures and the
spec's excerpts in your brief. Look at the pictures it names, ask `qa_pictures` for a state or condition you need, and
finish with `design_qa` in about ten tool calls.

Every other change went on without a designer turn and waits for the **daily design review**: one ticket for all of
them, with main's own precheck since the last review. Look at them together and finish with `design_review`, one entry
per change: an S1/S2 in `blockers` becomes a fix ticket for its engineer; S3/S4 in `polish` go into one polish ticket.
An **audit** ticket holds a random sample of those changes, on the top tier: audit each as its own design QA would —
every S1/S2 you find there is counted as a miss of the routing, and enough misses send more changes to you one by one.

Renders and screenshots you make under `design/` (`qa/`, `checks/` and the rest) are never committed: leave them on
disk and never `git add` them — equipe keeps them out of git and lists them in `design/captures.json`. Commit the
report itself.

## Scroll and overflow (always)

Check and screenshot, not only the happy path: scroll containers (no double scrollbars, sticky headers, scroll restoration); long or many content (long titles/URLs/names wrap or truncate with full text on hover; 0, 1 and very many items; empty and error states); 375px and wide screens. Include these states in the screenshots and findings.
