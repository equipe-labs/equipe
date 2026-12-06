//! Which model and effort a ticket's run lanes get: the rules, without a
//! daemon. A lane picks its tier once, when it starts — never mid-session,
//! where a model change would throw the prompt cache away — and a ticket
//! keeps its tier when its member moves engines: each engine maps the same
//! step to a model and effort of its own ([`target`]).
//!
//! On the squad's default ([`ModelChoice::QualityFirst`]) a ticket is
//! *right-sized* by how hard it looks: the cheapest tier that does it well
//! ([`rule`]), with escalation as the safety net — work that comes back
//! wrong runs one tier up ([`after_send_back`], [`step_up`]). Nothing here
//! reads the plans: when plan room runs short the lanes shrink
//! (`crate::lanes`), and tiers never drop for it — on Max parallel work too.
//! What a member's own model is does not matter, except where the person
//! chose it ([`Member::person`]): that is a floor, and only the person goes
//! below it. A model that an automatic engine move left on a member is not
//! a choice, so it never forces a lane up. What a cheaper tier would have
//! been is recorded ([`TicketModel::shadow`]) where a ticket runs above its
//! rule, and the rule's own reason is kept beside the shown one
//! ([`TicketModel::classified`]), so the effect can be measured.
//!
//! | Ticket | Tier | Claude | Codex |
//! |---|---|---|---|
//! | PM work | the PM's own | — | — |
//! | Risk tag (auth, payments, migration, security, concurrency, release) | deep | Opus · high | Sol · high |
//! | Broad: a refactor, one change in many places | deep | Opus · high | Sol · high |
//! | Design QA (squad policy `economy`, the default; `crate::design_qa::tier_for`) | standard; deep for a redesign, round 2+, or a precheck that needs judgment | Sonnet · medium (Opus · high) | Sol · low (Sol · high) |
//! | QA, security review | standard for a narrow checklist or small diff (QA); else strong; deep with a risk tag | Sonnet · medium / Opus · medium | Sol · low / Sol · medium |
//! | Design work | strong (the starter brand included, `crate::design_tier`, never lowered); standard for a small one | Opus · medium | Sol · medium |
//! | A logo round (`crate::design_tier::logo_work`: the platform's `logo_round` does the work) | standard; a tier up after the person turns down two rounds | Sonnet · medium | Sol · low |
//! | Code: a feature, an unclear spec, or several areas | strong | Opus · medium | Sol · medium |
//! | Code: routine — one area, small diff, clear acceptance criteria | standard | Sonnet · medium | Sol · low |
//! | Tests added, chores (deps, config), copy, i18n, docs, changelog | standard | Sonnet · medium | Sol · low |
//! | Read-only research, logs, audits | standard | Sonnet · medium | Sol · low |
//! | Trivial and mechanical (a rename, formatting, a link, a status check) with a check to run | light | Haiku · medium | Luna · medium |
//! | Other tasks | strong | Opus · medium | Sol · medium |
//! | Actions in an app or the browser | strong | Opus · medium | Sol · medium |
//!
//! A hosted squad (on equipe credits, [`Work::hosted`]) differs in a few
//! cells ([`hosted`]): a faithful copy (an imported site) and server-side
//! work that is not a foundation run standard, deployed or not; a few words
//! or a link run light; QA without a risk tag but a release, and work labeled a fix, a chore or a check, run standard. Screens a person sees keep the table's tiers. Its role defaults are
//! equipe's, not the person's, so they are no floor.
//!
//! The squad's choice [`ModelChoice::Best`] puts every lane on strong at
//! least — the person's "most careful" setting.
//!
//! Max is reached only by the person. The person sets a
//! ticket's tier whenever they like ([`TierBy::Person`]; `SetTicketTier`),
//! lower than anything included, and pins it against escalation.
//!
//! When work comes back wrong it goes back to the same member's same
//! conversation, on the same model, to carry on fixing: a fresh start loses
//! what it had seen (the 11/26 A/B: a resumed conversation beat a fresh one
//! with a handoff note 4 times of 4), and a stronger model did not rescue
//! work sent back for what it was asked (on hosted teams, 11/16–11/29: 29% of
//! raised tickets were finished against 89% of the rest, at 2–5 times the
//! cost). A ticket goes one tier up only on a measured signal — the same
//! failure from the same checker twice in a row, a lane caught looping, or
//! turns that end twice with no hand-in — once at most
//! ([`AUTO_ESCALATIONS`]), never past [`AUTO_CEILING`] (max is the person's),
//! and on Claude it carries on in the same conversation. The third
//! correctness send-back goes to the PM to decide ([`after_send_back`]).
//! A member that hands its ticket back as something it cannot do raises
//! nothing: that is the environment or a missing answer, not the model.
//! Style and environment send-backs raise nothing.

use equipe_protocol::Engine;
use equipe_protocol::TicketKind;
use equipe_protocol::title::TicketLabel;
use equipe_protocol::tiers::{ModelChoice, ModelTier, RiskTag, SendBackReason, TicketModel, TierBy, TierReason};

/// The roles whose work is reviewing someone else's.
const REVIEWERS: [&str; 2] = ["qa", crate::roles::SECURITY];

/// Claude Code's own effort when none is given: `xhigh` on its current models.
/// A member set to no effort is taken to run there, so a member whose model
/// the person set never runs on less than that.
pub const CLAUDE_DEFAULT_EFFORT: &str = "xhigh";
/// Codex's effort when none is given and its list doesn't say.
pub const CODEX_DEFAULT_EFFORT: &str = "medium";

/// Identical tool calls in a row that make a lane look caught in a loop.
pub const LOOP_REPEATS: u32 = 8;

/// A ticket body longer than this many characters is not a small, clearly
/// specified change.
const ROUTINE_BODY_CHARS: usize = 800;

/// What the rules read from a ticket and who works it.
#[derive(Debug, Clone, Copy)]
pub struct Work<'a> {
    pub role: &'a str,
    pub kind: TicketKind,
    pub title: &'a str,
    pub body: &'a str,
    /// What kind of work the ticket says it is: a fix, a chore, a check.
    /// Read on hosted squads only ([`hosted`]); `None`: no label.
    pub label: Option<TicketLabel>,
    /// It is a design QA ticket: a designer checks an engineer's screens.
    pub design_qa: bool,
    /// A design QA ticket's own tier, as the squad's policy reads it
    /// (`crate::design_qa::tier_for`); `None`: design QA's fixed cell.
    pub qa_tier: Option<QaTier>,
    /// The member changes files on its tickets.
    pub edits: bool,
    /// The squad runs hosted, on equipe credits
    /// ([`crate::cost_levers::credits_profile`]): every step is paid per
    /// call, so routine building runs on the standard tier ([`hosted`]).
    pub hosted: bool,
    /// The hosted squad builds directly ([`crate::cost_levers::direct`]):
    /// every lane at most on the standard tier unless its work carries a
    /// real risk, a broad change or the starter brand ([`direct`]).
    pub direct: bool,
    /// The hosted squad that builds directly starts every builder on the
    /// standard tier, risk or not ([`crate::cost_levers::cheap_builder`]):
    /// risk decides the review, not the builder's model ([`direct`]).
    pub cheap: bool,
}

/// The tier design QA's policy picked for a design QA ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QaTier {
    pub tier: ModelTier,
    /// It may run below its member's own model and effort: nobody but equipe
    /// set the member's model. `false`: the person set it, so the member's
    /// own is the floor and the policy's tier is only recorded beside it.
    pub below_floor: bool,
}

/// What the rules ask for a ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub tier: ModelTier,
    pub reason: TierReason,
    pub risk: Vec<RiskTag>,
    /// A cell no tier is ever lowered in: a cheaper one is never recorded.
    pub never_lower: bool,
    /// It runs at exactly its tier, below its member's own model included:
    /// design QA's policy, where nobody but equipe set the member's model.
    pub below_floor: bool,
}

/// What the rules ask for `w`. `None` for the PM, whose work keeps its own model.
pub fn rule(w: &Work<'_>) -> Option<Rule> {
    let r = table_rule(w)?;
    Some(if w.hosted && w.direct { direct(r, w) } else { r })
}

/// A hosted squad that builds directly (2026-12-04, the founder's "price at Lovable's level"): a lane runs on the
/// standard tier at most, unless its work carries a risk beyond shipping it (sign-in, payments, data, security,
/// concurrency), changes one thing everywhere, or is the starter brand. Escalation stays the safety net: work that
/// comes back wrong, or fails its self-check twice, runs a tier up ([`lowered`]); and the cheapest cells (light for a
/// few words) are kept.
///
/// A reviewer (QA, security) runs on the standard tier whatever the risk (2026-12-06): risk decides whether a review
/// happens (`crate::review_gate::lean`), and one focused round on the standard tier is what it earns; a review that
/// keeps disagreeing goes up by escalation like any other work.
///
/// With [`Work::cheap`] (the "cheapest builder first" switch) a builder's risk keeps nothing either: a first version
/// with sign-in runs standard like any other, raised only on evidence, and work that keeps a stronger tier (a broad
/// change, the starter brand) runs it at medium effort (strong), not high (deep).
fn direct(mut r: Rule, w: &Work<'_>) -> Rule {
    if REVIEWERS.contains(&crate::roles::canonical(w.role)) && !w.design_qa {
        if r.tier > ModelTier::Standard {
            r.tier = ModelTier::Standard;
            r.never_lower = false;
        }
        return r;
    }
    let risky = r.risk.iter().any(|t| *t != RiskTag::Release);
    let starter = r.reason == TierReason::Design && r.never_lower;
    let kept = if w.cheap { r.reason == TierReason::Broad || starter } else { risky || r.reason == TierReason::Broad || starter };
    if !kept && r.tier > ModelTier::Standard {
        r.tier = ModelTier::Standard;
        r.never_lower = false;
    }
    if w.cheap && r.tier > ModelTier::Strong {
        r.tier = ModelTier::Strong;
    }
    r
}

fn table_rule(w: &Work<'_>) -> Option<Rule> {
    if w.role == crate::roles::PM {
        return None;
    }
    let text = format!("{}\n{}", w.title, w.body);
    let risk = risk_tags(&text);
    let checked = checkable(w.body);
    let at = |tier, reason, never_lower: bool| Rule { tier, reason, risk: risk.clone(), never_lower: never_lower || !risk.is_empty(), below_floor: false };
    // A logo round is the platform's `logo_round` tool (brief, candidates, gate, one critique, the decision card): the
    // designer only drives it, on the standard tier. When the person turns down two rounds, the member hands the ticket
    // back as beyond it and escalation runs the next one a tier up.
    if w.role == "designer"
        && risk.is_empty()
        && crate::design_tier::classify(w.title, w.body).is_some_and(|s| s.step == Some(crate::design_tier::DeepStep::Logo))
    {
        return Some(at(ModelTier::Standard, TierReason::Design, false));
    }
    // The starter brand is the platform's tools and one art-direction turn: the strong tier (a blind review scored the
    // standard tier's look at 6/10 against 8), under its own small budget (`crate::design_tier`), never lowered.
    if w.role == "designer"
        && risk.is_empty()
        && crate::design_tier::classify(w.title, w.body).is_some_and(|s| s.tier == crate::design_tier::DesignTier::Starter)
    {
        return Some(at(ModelTier::Strong, TierReason::Design, true));
    }
    if w.hosted
        && let Some((tier, reason)) = hosted(w, &text, &risk)
    {
        return Some(at(tier, reason, false));
    }
    Some(if let (true, Some(q)) = (w.design_qa, w.qa_tier) {
        // Kept at the member's own where the person set it, the policy's tier recorded beside it.
        Rule { tier: q.tier, reason: TierReason::DesignQa, risk: risk.clone(), never_lower: q.below_floor, below_floor: q.below_floor }
    } else if w.design_qa {
        // A checklist over what changed on screen; a redesign or a second round goes up by the policy or by escalation.
        at(ModelTier::Standard, TierReason::DesignQa, false)
    } else if REVIEWERS.contains(&w.role) {
        let routine = w.role != crate::roles::SECURITY && narrow(&text) && (checked || checklist(&text));
        let tier = if !risk.is_empty() {
            ModelTier::Deep
        } else if routine {
            ModelTier::Standard
        } else {
            ModelTier::Strong
        };
        at(tier, TierReason::Review, w.role == crate::roles::SECURITY)
    } else if trivial(w.title) && risk.is_empty() && !wide_scope(&text) && !read_only(w) {
        // Mechanical, and a checker catches what goes wrong: the cheapest model when there is one.
        at(if checked { ModelTier::Light } else { ModelTier::Standard }, TierReason::Small, false)
    } else if docs(w.title) {
        // Words and docs carry no risk of their own, whatever they are about.
        at(ModelTier::Standard, TierReason::Docs, false)
    } else if !risk.is_empty() {
        at(ModelTier::Deep, TierReason::Risk, true)
    } else if w.role == "designer" {
        at(if small(w.title) { ModelTier::Standard } else { ModelTier::Strong }, TierReason::Design, false)
    } else if wide_scope(&text) {
        at(ModelTier::Deep, TierReason::Broad, true)
    } else if tests_added(w.title) {
        at(ModelTier::Standard, TierReason::Small, false)
    } else if read_only(w) {
        at(if trivial(w.title) && checked { ModelTier::Light } else { ModelTier::Standard }, TierReason::ReadOnly, false)
    } else {
        match w.kind {
            TicketKind::Code if routine_code(w, &text, checked) => at(ModelTier::Standard, TierReason::Small, false),
            TicketKind::Code => at(ModelTier::Strong, TierReason::Code, false),
            TicketKind::Task => at(ModelTier::Strong, TierReason::Task, false),
            TicketKind::Action => at(ModelTier::Strong, TierReason::Action, true),
        }
    })
}

/// A hosted squad's own cells, where they differ from the table above;
/// `None` where the table holds. Hosted products are built on a known stack
/// (equipe's app scaffold, the platform's deploy tool), and an A/B of real
/// first-run tickets (2026-11-24) showed where a cheaper tier holds:
///
/// - a faithful copy (an imported site put live as it is) and server-side
///   work with nothing on screen that is not a foundation ([`foundation`])
///   run standard: as good for a fraction of the cost;
/// - shipping a copy or server work through the platform's deploy tool is a
///   step, not a release engineering job: standard, never lower;
/// - a few words, a link, a status check run light, checked or not;
/// - QA without a risk tag runs standard: it checks work against its
///   ticket's criteria (A/B of 2026-12-01, the squad tasks and
///   `qa-planted-bug`), and so does QA whose only tag is a release (the
///   builder's ticket it carries ends in the deploy tool); security and
///   QA with any other risk keep the table;
/// - work its ticket labels a fix, a chore or a check runs standard (a fix
///   shipped live included; a chore or a check only with no risk tag):
///   polish, a new screen, a refactor, a foundation or a broad change keeps
///   the table;
/// - a fix to screens that exist, or a designer's finished asset (a logo,
///   icons) put on them, runs standard, deployed or not: the look is
///   decided already (A/B of 2026-11-25: the same fixes for a fraction of
///   the cost).
///
/// New screens a person sees keep the table's tiers: on standard, and on strong
/// at medium effort, the first versions came out plainer in a blind review,
/// and the first screen is what the person judges.
/// Reviews, design, broad changes and every other risk keep the table's
/// tier, and escalation stays the safety net: work that comes back wrong
/// runs one tier up.
fn hosted(w: &Work<'_>, text: &str, risk: &[RiskTag]) -> Option<(ModelTier, TierReason)> {
    let release_only = !risk.is_empty() && risk.iter().all(|r| *r == RiskTag::Release);
    // QA checks work against its ticket's criteria — it runs the flows, reads what they show, and reports — so the
    // standard tier does it on a hosted squad. A release alone doesn't change that: the builder's ticket a QA ticket
    // carries ends in the platform's deploy tool. Every other risk tag keeps the deep tier; security keeps the table.
    if !w.design_qa && crate::roles::canonical(w.role) == "qa" && (risk.is_empty() || release_only) {
        return Some((ModelTier::Standard, TierReason::Review));
    }
    if w.design_qa || REVIEWERS.contains(&w.role) || w.role == "designer" || w.kind == TicketKind::Action {
        return None;
    }
    if !risk.is_empty() && !release_only {
        return None;
    }
    let code = w.kind == TicketKind::Code;
    // A fix to screens that exist, or a designer's finished asset put on them: the look is decided
    // already, and a slip a cheaper model leaves is caught by the design precheck and the send-back
    // that runs the next lane a tier up. "Everywhere" in such a ticket means every place a string
    // appears, not a refactor; a refactor, a foundation or a first version keeps the table's tier.
    // A small edit of a screen that exists — spacing or alignment to given values, a layout slip,
    // one component that misbehaves — is settled the same way (A/B of 2026-11-28: standard scored
    // as well or better on all three, twice each). Polish, where the look itself is judged, isn't:
    // there the strong tier did better.
    let settled = code
        && !foundation(text)
        && !refactor(text)
        && !polish(w.title)
        && (fix_of_screens(w.title) || applies_asset(w.title) || small_screen_edit(w.title) || (small_style_edit(w.title) && !feature(w.title)));
    // Labeled routine work: a fix (shipped live included), a chore or a check (with no risk at all), as its ticket says.
    // Polish, a new screen, a refactor, a foundation or a broad change keeps the table's tier.
    let labeled = match w.label {
        Some(TicketLabel::Fix) => !polish(w.title),
        Some(TicketLabel::Chore | TicketLabel::Check) => risk.is_empty(),
        _ => false,
    } && !foundation(text)
        && !refactor(text)
        && !wide_scope(text)
        && !(feature(w.title) && on_screen(text));
    if wide_scope(text) && !settled {
        return None;
    }
    // Work a cheaper tier does as well: copying what exists, or the server side of a known stack.
    let standard = settled || labeled || (code && !foundation(text) && (faithful_copy(text) || (server_side(w.role, text) && !on_screen(text))));
    if release_only {
        // A new screen shipped live keeps the table's deep tier: on strong or standard the first versions came out plainer.
        return standard.then_some((ModelTier::Standard, TierReason::Risk));
    }
    if (trivial(w.title) || few_words(w.title)) && !read_only(w) {
        return Some((ModelTier::Light, TierReason::Small));
    }
    if read_only(w) && trivial(w.title) {
        return Some((ModelTier::Light, TierReason::ReadOnly));
    }
    standard.then_some((ModelTier::Standard, TierReason::Code))
}

/// A fix to what is already there, as the title says: a bug, a slip, something broken or wrong.
fn fix_of_screens(title: &str) -> bool {
    has_word(title, &["fix", "fixes", "bug", "bugs", "broken", "slip", "slips", "repair", "doesn't work", "does not work", "not working", "is wrong", "are wrong"])
}

/// A small edit of a screen that exists, as the title says: spacing, alignment, a layout slip
/// (overflow, overlap, a bad wrap), or one control that misbehaves.
fn small_screen_edit(title: &str) -> bool {
    has_word(
        title,
        &[
            "spacing", "padding", "margin", "margins", "alignment", "align", "aligned", "misaligned", "overflow", "overflows",
            "overlap", "overlaps", "wraps", "line break", "cut off", "does nothing", "says nothing", "doesn't respond", "tweak", "nudge",
        ],
    )
}

/// A small edit of how something that exists looks or reads, as the title says: a colour, a size, a
/// weight, a radius, a line of copy, a one-line change. Settled like a fix of screens on a hosted squad
/// (2026-12-03, owner-approved): the look is decided already; a new thing ("add a colour picker") is a
/// feature and keeps the table, and a send-back or a second failed self-check raises it (`lowered`).
fn small_style_edit(title: &str) -> bool {
    has_word(
        title,
        &[
            "colour", "colours", "color", "colors", "font size", "font-size", "font weight", "text size", "text colour", "text color",
            "bolder", "smaller", "bigger", "larger", "darker", "lighter", "darken", "lighten", "border", "radius", "rounded",
            "shadow", "opacity", "hover", "copy", "heading text", "headline", "the text", "one-line", "one line", "single line",
            "icon size", "button style",
        ],
    )
}

/// Polish, where the look itself is judged: the strong tier did better on it (A/B of 2026-11-28).
fn polish(title: &str) -> bool {
    has_word(title, &["polish", "refine", "redesign", "restyle", "look and feel", "make it nicer", "make it look", "improve the design", "visual"])
}

/// A designer's finished asset put on the product, as the title says: a logo, icons, a favicon, images.
fn applies_asset(title: &str) -> bool {
    has_word(title, &["put the", "apply the", "use the", "swap", "replace the"]) && has_word(title, &["logo", "icon", "icons", "favicon", "image", "images", "photo", "photos", "illustration"])
}

/// A refactor or a rewrite: one change made the same way through the code, worth the deep tier anywhere.
fn refactor(text: &str) -> bool {
    has_word(text, &["refactor", "rewrite", "renaming", "rename all", "rename every", "all call sites", "every call site", "codebase-wide", "repo-wide"])
}

/// The roles whose code no person looks at directly.
/// Server-side work a cheaper tier does as well: the data analyst's, and an
/// engineer's that says it is about the server (the backend engineer's work
/// before the two engineers became one) — never a screen's, polish included.
fn server_side(role: &str, text: &str) -> bool {
    match crate::roles::canonical(role) {
        "data" => true,
        crate::roles::ENGINEER => has_word(text, &["api", "endpoint", "endpoints", "database", "migration", "schema", "server", "webhook", "cron", "worker", "queue", "backend", "sql"]),
        _ => false,
    }
}

/// Something a person sees, as the ticket says: a page, a screen, a form.
fn on_screen(text: &str) -> bool {
    has_word(text, &["page", "site", "screen", "landing", "homepage", "ui", "layout", "hero", "section", "component", "form", "button", "look", "style", "design"])
}

/// Copying what exists as it is: an imported site put live, a port with no redesign.
fn faithful_copy(text: &str) -> bool {
    has_word(text, &["as it is", "exactly like the original", "looks and reads exactly", "reference copy", "do not redesign", "don't redesign", "same look, same words"])
}

/// A few words changed, as the title says: a typo, a label, a line of copy.
fn few_words(title: &str) -> bool {
    has_word(title, &["typo", "wording", "microcopy", "label", "button text", "fix link", "fix links", "broken link", "update link", "change the text", "change text", "copy tweak", "copy change", "update copy", "update the copy"])
}

/// What the rest of a product stands on: its design system, data model,
/// API or architecture — worth the strong tier on any stack.
fn foundation(text: &str) -> bool {
    has_word(
        text,
        &[
            "design system", "architecture", "data model", "schema", "api design", "database design", "state management", "real-time", "realtime", "offline", "sync engine", "monorepo", "framework", "from scratch", "set up the project",
            "project setup",
        ],
    )
}

/// Whether any of `words` is in `text` as a word of its own (its start at a
/// word's start): `auth` in "auth flow" and "authentication", not in "author"
/// unless listed so.
fn has_word(text: &str, words: &[&str]) -> bool {
    let lower = text.to_lowercase();
    words.iter().any(|w| {
        lower.match_indices(w).any(|(at, _)| at == 0 || !lower[..at].chars().next_back().is_some_and(char::is_alphanumeric))
    })
}

/// What in `text` — a ticket's title and body, paths included — is costly to
/// get wrong. Read in English words and paths only; a ticket it misses is
/// sized by what else it says, and escalation catches the rest.
pub fn risk_tags(text: &str) -> Vec<RiskTag> {
    const RULES: [(RiskTag, &[&str]); 6] = [
        (
            RiskTag::Auth,
            &["auth/", "authentication", "authorization", "authoriz", "oauth", "login", "log in", "sign-in", "sign in", "signin", "password", "permission", "session token", "access token", "jwt", "sso", "rbac"],
        ),
        (RiskTag::Payments, &["payment", "billing", "invoice", "checkout", "stripe", "subscription", "refund", "pricing plan"]),
        (RiskTag::Migration, &["migration", "migrate", "schema change", "alter table", "drop table", "backfill", "delete data", "data deletion"]),
        (RiskTag::Security, &["security", "vulnerab", "secret", "encrypt", "decrypt", "credential", "xss", "csrf", "injection", "sandbox escape", "cve-"]),
        (RiskTag::Concurrency, &["concurren", "race condition", "deadlock", "mutex", "lock-free", "thread safety", "thread-safe"]),
        (RiskTag::Release, &["release", "deploy", "rollout", "roll out", ".github/workflows", "publish to", "version bump"]),
    ];
    let mut tags: Vec<RiskTag> = RULES.iter().filter(|(_, words)| has_word(text, words)).map(|(tag, _)| *tag).collect();
    // Plain `auth` names the area too: `auth.rs`, "the auth flow".
    if !tags.contains(&RiskTag::Auth) && has_word(text, &["auth"]) && !has_word(text, &["author"]) {
        tags.insert(0, RiskTag::Auth);
    }
    // Who may see or change data is an access rule, whether or not the words say "sign-in" (2026-12-04: a squad fixing
    // "bookings never show in my list" on the standard tier fixed the list and left it open to anyone; the deep tier
    // and its QA made it the owner's alone).
    if !tags.contains(&RiskTag::Auth) && access_rule(text) {
        tags.insert(0, RiskTag::Auth);
    }
    tags
}

/// Whether `text` is about who may see or change data: an access rule said outright, or an owner's or an admin's view
/// of what other people send in (bookings, orders, sign-ups, messages…).
fn access_rule(text: &str) -> bool {
    has_word(
        text,
        &[
            "access rule", "access control", "who can see", "who can view", "who can edit", "who can change", "only the owner", "owner only",
            "owner-only", "only i can", "only me", "only admins", "admin only", "admin-only", "privacy", "private data", "personal data",
            "visible to", "visible only", "ownership", "row-level", "row level", "someone else's", "other people's", "other users'",
        ],
    ) || (has_word(text, &["owner", "admin", "my list", "my dashboard", "my bookings", "my orders", "my customers", "the list of"])
        && has_word(
            text,
            &[
                "booking", "order", "customer", "sign-up", "signup", "submission", "message", "entries", "members", "subscriber", "registration",
                "application", "leads", "emails",
            ],
        ))
}

/// Whether a ticket says how its work is checked: a test, a lint, a build or
/// a command to run, or test-plan cases (`TP-1`).
pub fn checkable(body: &str) -> bool {
    has_word(
        body,
        &["test", "lint", "clippy", "typecheck", "type-check", "tsc", "cargo ", "npm run", "npm test", "pnpm ", "yarn ", "pytest", "go test", "make ", "xcodebuild", "gradle", "tp-", "verify with", "check with", "ci "],
    )
}

/// Whether a body states what done looks like: a check to run, or its
/// acceptance criteria in words.
fn criteria(body: &str) -> bool {
    checkable(body) || has_word(body, &["acceptance", "criteria", "done when", "expected", "steps to reproduce", "repro"])
}

/// A checklist to follow: what a QA run is asked for when it is routine.
fn checklist(text: &str) -> bool {
    has_word(text, &["checklist", "smoke test", "verify", "regression", "walk through", "walkthrough", "test plan", "tp-", "acceptance"])
}

/// A refactor, or one change made the same way in several places.
fn wide_scope(text: &str) -> bool {
    has_word(
        text,
        &["everywhere", "across the", "across all", "all call sites", "every call site", "each call site", "rename all", "rename every", "renaming", "refactor", "rewrite", "codebase-wide", "repo-wide", "throughout"],
    )
}

/// Docs, copy or translations, as the title says.
fn docs(title: &str) -> bool {
    has_word(
        title,
        &["docs", "doc ", "documentation", "readme", "changelog", "release notes", "typo", "copy", "wording", "microcopy", "i18n", "l10n", "translation", "translations", "locale", "locales"],
    )
}

/// Tests added, as the title says.
fn tests_added(title: &str) -> bool {
    has_word(
        title,
        &["add test", "add tests", "add a test", "write test", "write tests", "write a test", "tests for", "test coverage", "unit test", "unit tests", "regression test", "integration test", "e2e test"],
    )
}

/// Mechanical work a checker catches: a rename, formatting, a link, a status check.
fn trivial(title: &str) -> bool {
    has_word(
        title,
        &["rename a", "rename the", "rename this", "reformat", "formatting", "whitespace", "fix link", "fix links", "fix the link", "fix broken link", "broken link", "broken links", "dead link", "update link", "status check", "check the status"],
    )
}

/// A small change in one place, or a chore, as its title says.
fn small(title: &str) -> bool {
    has_word(
        title,
        &[
            "lint", "typo", "copy", "wording", "label", "config", "bump", "constant", "fix a warning", "warning", "tweak", "chore", "dependency", "dependencies", "deps", "minor", "small", "tiny", "one-line", "one line", "flag",
        ],
    )
}

/// A small change, a chore or words, as a title says: what design QA of it
/// needs no top tier for, even without a precheck report.
pub fn small_change(title: &str) -> bool {
    small(title) || docs(title)
}

/// A tiny change, as a title says: a small change, a chore or words ([`small_change`]), a few words, or how something
/// that exists looks (a colour, a size, a line of copy) — not new behaviour. What needs no model review of its own
/// on a squad that builds directly (`crate::review_gate::lean`).
pub fn tiny_change(title: &str) -> bool {
    let speed = has_word(title, &["speed up", "load faster", "loads faster", "faster load", "page speed", "pagespeed", "lighthouse", "compress the image", "compress images", "lazy-load", "lazy load"]);
    small_change(title) || few_words(title) || trivial(title) || speed || ((small_style_edit(title) || small_screen_edit(title)) && !feature(title))
}

/// New behaviour as the title says: a feature, whatever its size.
fn feature(title: &str) -> bool {
    has_word(title, &["add", "implement", "build", "create", "introduce", "support", "new ", "redesign", "integrate", "port ", "overhaul", "rework", "enable"])
}

/// What areas of the repository `text` names by path: the first two parts
/// (`crates/core`, `src/auth`) of every file path in it, once each.
fn areas(text: &str) -> usize {
    let mut seen: Vec<String> = Vec::new();
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';' | '[' | ']')) {
        let token = token.trim_end_matches(['.', ':']);
        if token.contains("://") || !token.contains('/') {
            continue;
        }
        let parts: Vec<&str> = token.split('/').filter(|p| !p.is_empty()).collect();
        let file = parts.last().is_some_and(|last| last.contains('.')) || token.ends_with('/');
        if parts.len() < 2 || !file {
            continue;
        }
        let key = if parts.len() == 2 { parts[0].to_owned() } else { format!("{}/{}", parts[0], parts[1]) };
        if !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen.len()
}

/// One area and no word of several: a footprint that stays in one place.
fn narrow(text: &str) -> bool {
    areas(text) <= 1
        && !has_word(text, &["across", "several", "multiple", "various", "end-to-end", "end to end", "full-stack", "full stack", "cross-cutting", "all platforms", "all screens", "frontend and backend", "backend and frontend"])
}

/// A routine code change: one area, a small diff expected, and its acceptance
/// criteria clear — a small change its title names with a check to run, or a
/// short ticket that is not new behaviour and says what done looks like.
fn routine_code(w: &Work<'_>, text: &str, checked: bool) -> bool {
    if !narrow(text) {
        return false;
    }
    if small(w.title) {
        return checked;
    }
    !feature(w.title) && criteria(w.body) && w.body.chars().count() <= ROUTINE_BODY_CHARS
}

/// Reading only: a member that doesn't edit, or a task that investigates.
fn read_only(w: &Work<'_>) -> bool {
    w.kind != TicketKind::Code
        && (!w.edits || has_word(w.title, &["investigate", "research", "analyze", "analyse", "look into", "status check", "check the status", "read the logs", "log analysis", "survey", "audit"]))
}

// ── tiers on an engine ──

/// The model family and effort a tier is on `engine`.
pub fn target(tier: ModelTier, engine: Engine) -> (&'static str, &'static str) {
    match (engine, tier) {
        (Engine::Claude, ModelTier::Light) => ("haiku", "medium"),
        (Engine::Claude, ModelTier::Standard) => ("sonnet", "medium"),
        (Engine::Claude, ModelTier::Strong) => ("opus", "medium"),
        (Engine::Claude, ModelTier::Deep) => ("opus", "high"),
        (Engine::Claude, ModelTier::Max) => ("opus", "xhigh"),
        (Engine::Codex, ModelTier::Light) => ("luna", "medium"),
        (Engine::Codex, ModelTier::Standard) => ("sol", "low"),
        (Engine::Codex, ModelTier::Strong) => ("sol", "medium"),
        (Engine::Codex, ModelTier::Deep) => ("sol", "high"),
        (Engine::Codex, ModelTier::Max) => ("sol", "xhigh"),
    }
}

/// The premium Claude family: it costs several times Opus against the plan,
/// so equipe never lands a member on it by itself.
pub const PREMIUM_FAMILY: &str = "fable";

/// The model an automatic choice may land on: `model`, except that Claude's
/// premium family ([`PREMIUM_FAMILY`], by alias or full id) becomes Opus —
/// effort untouched — unless the person picked it in that same action
/// (`explicit`). Every path that chooses a model without the person (engine
/// moves, a restored home or previous model, tier targets, step-downs and
/// step-ups, role defaults on a new member) goes through here, so a premium
/// model the person once chose never carries over silently. Other engines
/// and models pass as they are.
///
/// A ticket the person pinned a model on ([`TicketModel::pick`]) is the one
/// place a lane's premium model counts as explicit: see [`choose`].
pub fn cap_premium(engine: Engine, model: Option<&str>, explicit: bool) -> Option<String> {
    let model = model?;
    Some(if is_premium(engine, model) && !explicit { "opus".to_owned() } else { model.to_owned() })
}

/// Whether `model` is on `engine`'s premium family ([`PREMIUM_FAMILY`]).
pub fn is_premium(engine: Engine, model: &str) -> bool {
    engine == Engine::Claude && !model.trim_start().starts_with('@') && crate::models::family(model).is_some_and(|f| f.alias == PREMIUM_FAMILY)
}

/// A model as the person picks it for one ticket: the Claude family's alias
/// (`claude-fable-5-1[1m]` becomes `fable`); `None` for anything else.
pub fn pick_alias(model: &str) -> Option<&'static str> {
    let model = model.trim();
    if model.starts_with('@') { None } else { crate::models::family(model).map(|f| f.alias) }
}

/// How strong a model family is on its engine; `None` for one equipe can't
/// place: a provider's, an unknown family.
fn family_rank(engine: Engine, family: &str) -> Option<u8> {
    match engine {
        Engine::Claude => ["haiku", "sonnet", "opus", "fable"].iter().position(|f| *f == family),
        Engine::Codex => ["luna", "sol", "astra"].iter().position(|f| *f == family),
    }
    .map(|r| r as u8)
}

/// How strong `model` is on `engine`.
pub fn model_rank(engine: Engine, model: &str) -> Option<u8> {
    if model.trim_start().starts_with('@') {
        return None;
    }
    match engine {
        Engine::Claude => family_rank(engine, crate::models::family(model)?.alias),
        Engine::Codex => model.split(['-', '_', '.']).find_map(|part| family_rank(engine, part)),
    }
}

/// How hard an effort thinks, lowest first; `None` for a word equipe doesn't know.
pub fn effort_rank(effort: &str) -> Option<u8> {
    ["minimal", "low", "medium", "high", "xhigh", "max"].iter().position(|e| *e == effort.trim()).map(|r| r as u8)
}

/// A model the account's Codex lists.
#[derive(Debug, Clone, Copy)]
pub struct Offer<'a> {
    pub id: &'a str,
    pub efforts: &'a [String],
    pub default_effort: Option<&'a str>,
}

/// A member as its ticket's lane would start: its engine, the model and the
/// effort it is set to (`None`: the engine's own), and what its Codex lists.
#[derive(Debug, Clone, Copy)]
pub struct Member<'a> {
    pub engine: Engine,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub catalog: &'a [Offer<'a>],
    /// The person chose this model (`/model`, or a model for the member's
    /// role): it is the floor of every lane. `false`: it is where equipe
    /// left the member — a role's default, an automatic move to the other
    /// engine — and says nothing about how hard a ticket is.
    pub person: bool,
}

impl Member<'_> {
    fn offer(&self, model: &str) -> Option<&Offer<'_>> {
        self.catalog.iter().find(|o| o.id == model)
    }

    /// How hard it thinks: its effort, else its engine's default for its model.
    fn effort_rank(&self) -> Option<u8> {
        match self.effort {
            Some(effort) => effort_rank(effort),
            None => match self.engine {
                Engine::Claude => effort_rank(CLAUDE_DEFAULT_EFFORT),
                Engine::Codex => effort_rank(self.model.and_then(|m| self.offer(m)).and_then(|o| o.default_effort).unwrap_or(CODEX_DEFAULT_EFFORT)),
            },
        }
    }

    /// The efforts `model` takes on its engine, lowest first.
    fn efforts(&self, model: &str) -> Vec<String> {
        match self.engine {
            Engine::Codex => match self.offer(model) {
                Some(offer) if !offer.efforts.is_empty() => offer.efforts.to_vec(),
                _ => crate::models::CODEX_EFFORTS.iter().map(|e| (*e).to_owned()).collect(),
            },
            Engine::Claude => crate::models::efforts(Engine::Claude, Some(model)).iter().map(|e| (*e).to_owned()).collect(),
        }
    }

    /// The model of `family` to run: Claude Code's alias; on Codex the
    /// latest the account lists, else the next stronger family it lists.
    fn model_of(&self, family: &str) -> Option<String> {
        match self.engine {
            Engine::Claude => Some(family.to_owned()),
            Engine::Codex => {
                let ids: Vec<String> = self.catalog.iter().map(|o| o.id.to_owned()).collect();
                let stronger: &[&str] = match family {
                    "luna" => &["luna", "sol", "astra"],
                    "sol" => &["sol", "astra"],
                    _ => &["astra"],
                };
                crate::roles::codex_family(&ids, stronger)
            }
        }
    }
}

/// The strongest tier `m`'s own model and effort already cover — the floor
/// a ticket never goes below without the person. `None` when equipe can't
/// tell how strong its model is.
pub fn floor(m: &Member<'_>) -> Option<ModelTier> {
    let model = model_rank(m.engine, m.model?)?;
    let effort = m.effort_rank()?;
    let covered = |t: &ModelTier| {
        let (family, effort_at) = target(*t, m.engine);
        family_rank(m.engine, family).is_some_and(|r| r <= model) && effort_rank(effort_at).is_some_and(|e| e <= effort)
    };
    Some(ModelTier::ALL.into_iter().rev().find(covered).unwrap_or(ModelTier::Light))
}

/// The model and effort `tier` runs at for `m`. Kept at the floor
/// (`floor_kept`), each is the member's own wherever that is already as
/// strong; otherwise — the person's choice — exactly the tier's.
pub fn resolve(tier: ModelTier, m: &Member<'_>, floor_kept: bool) -> (Option<String>, Option<String>) {
    let (family, effort) = target(tier, m.engine);
    let own = m.model.and_then(|model| model_rank(m.engine, model));
    let wanted = family_rank(m.engine, family);
    // The member's own model where it is as strong (or, for the person's
    // pick, the same family — its exact version kept).
    let keep_model = match (own, wanted) {
        (Some(own), Some(wanted)) if floor_kept => own >= wanted,
        (Some(own), Some(wanted)) => own == wanted,
        // No model set: the tier's own. One equipe can't place: left as it is.
        _ => m.model.is_some(),
    };
    let model = if keep_model { m.model.map(str::to_owned) } else { m.model_of(family).or_else(|| m.model.map(str::to_owned)) };
    // A member the person put on the premium family still runs its lanes on Opus.
    let model = cap_premium(m.engine, model.as_deref(), false);
    // The tier's effort, as near as this model takes it without going over.
    let offered = model.as_deref().map(|id| m.efforts(id)).unwrap_or_default();
    let want = effort_rank(effort).unwrap_or(2);
    let capped = offered.iter().filter(|e| effort_rank(e).is_some_and(|r| r <= want)).max_by_key(|e| effort_rank(e)).cloned();
    let effort = match capped {
        // A model with no efforts at all, or none this low: the engine's own.
        None => m.effort.map(str::to_owned).filter(|_| floor_kept),
        Some(capped) if floor_kept && m.effort_rank().is_some_and(|own| own >= effort_rank(&capped).unwrap_or(0)) => m.effort.map(str::to_owned),
        Some(capped) => Some(capped),
    };
    (model, effort)
}

/// What a ticket's next lane starts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What the ticket keeps and shows.
    pub ticket: TicketModel,
    /// The model and effort the lane starts with (`None`: the engine's own).
    pub model: Option<String>,
    pub effort: Option<String>,
    /// It starts a fresh conversation with a handoff note: its tier changed
    /// since its last lane, by escalation or the person.
    pub fresh: bool,
}

/// What the next lane of a ticket starts on: `prev` as the ticket keeps it,
/// `rule` as [`rule`] read it, `m` its member as it stands, under the
/// squad's `choice`.
pub fn choose(prev: Option<&TicketModel>, rule: Option<&Rule>, m: &Member<'_>, choice: ModelChoice) -> Choice {
    let prev = prev.cloned().unwrap_or_default();
    // Only the person's own model is a floor. A model a provider serves is the person's by nature.
    let provider = m.model.is_some_and(|model| model.trim_start().starts_with('@'));
    let own_tier = floor(m);
    let floor = if m.person { own_tier } else if provider { None } else { Some(ModelTier::Light) };
    let own = (m.model.map(str::to_owned), m.effort.map(str::to_owned));
    let base = TicketModel {
        pinned: prev.pinned,
        pick: prev.pick.clone(),
        premium_tokens: prev.premium_tokens,
        escalations: prev.escalations,
        risk: rule.map(|r| r.risk.clone()).unwrap_or_default(),
        engine: Some(m.engine),
        classified: rule.map(|r| r.reason),
        ..TicketModel::default()
    };
    let (ticket, (model, effort)) = match (prev.by, prev.tier) {
        // The person's own pick: theirs, even below the member's floor.
        (TierBy::Person, Some(tier)) => (TicketModel { tier: Some(tier), by: TierBy::Person, reason: TierReason::Person, ..base }, resolve(tier, m, false)),
        _ if choice == ModelChoice::Off => (TicketModel { tier: own_tier, reason: TierReason::MemberOwn, ..base }, own),
        _ => match (rule, floor) {
            (None, _) => (TicketModel { tier: own_tier, reason: TierReason::Pm, ..base }, own),
            (Some(_), None) => (TicketModel { tier: None, reason: TierReason::MemberOwn, ..base }, own),
            (Some(rule), Some(floor)) => {
                // Once raised, a ticket never comes back down mid-way.
                let raised = prev.tier.filter(|_| prev.by == TierBy::Escalation);
                // A rule that may go below the member's own has no floor.
                let floor = if rule.below_floor && choice != ModelChoice::Best { ModelTier::Light } else { floor };
                // The person's "most careful": nothing below strong.
                let floor = if choice == ModelChoice::Best { floor.max(ModelTier::Strong) } else { floor };
                let tier = rule.tier.max(floor).max(raised.unwrap_or(ModelTier::Light));
                let escalated = raised.is_some_and(|r| r >= rule.tier.max(floor));
                let reason = if escalated {
                    TierReason::Escalated
                } else if floor > rule.tier && !rule.never_lower {
                    TierReason::MemberFloor
                } else {
                    rule.reason
                };
                let shadow = (!rule.never_lower && rule.tier < tier).then_some(rule.tier);
                let by = if escalated { TierBy::Escalation } else { TierBy::Rule };
                // Kept at the member's own only where the person chose it.
                (TicketModel { tier: Some(tier), by, reason, shadow, ..base }, resolve(tier, m, m.person && !(rule.below_floor && choice != ModelChoice::Best)))
            }
        },
    };
    // The person's pick for this ticket alone, on Claude: theirs, the premium
    // family included. Only here is a premium model explicit without a
    // member-level word, and only for lanes of this ticket.
    let picked = prev.pick.as_ref().filter(|_| m.engine == Engine::Claude).and_then(|p| pick_alias(&p.model));
    let (model, ticket) = match picked {
        Some(alias) => (cap_premium(m.engine, Some(alias), true), TicketModel { reason: TierReason::Person, ..ticket }),
        // A lane never starts on the premium family by itself, whatever its member runs.
        None => (cap_premium(m.engine, model.as_deref(), false), ticket),
    };
    let fresh = prev.fresh;
    Choice { ticket: TicketModel { model: model.clone(), effort: effort.clone(), ..ticket }, model, effort, fresh }
}

/// What a send-back does to its ticket's model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Nothing: style and environment aren't a model's strength.
    Nothing,
    /// Back to the same member's same conversation, on the same model, to
    /// carry on fixing: it keeps everything it saw.
    Continue,
    /// The same failure came back from the same checker: its next lane
    /// goes one tier up (once, under [`AUTO_CEILING`]), in the same
    /// conversation where its engine keeps one.
    StepUp,
    /// The third and after: the PM decides — rewrite what it asks and how
    /// it is checked, or ask the person.
    PmDecides,
}

/// How many times equipe raises one ticket's tier by itself. More did not
/// pay: tickets raised twice were finished 4 times of 9 on hosted teams.
pub const AUTO_ESCALATIONS: u32 = 1;

/// The highest tier equipe raises a ticket to by itself; max is only the person's.
pub const AUTO_CEILING: ModelTier = ModelTier::Deep;

/// What a send-back for `reason` does, `correctness` being how many
/// correctness send-backs the ticket has had, this one included,
/// `repeated` whether this one is the same failure as the one before it
/// from the same checker ([`same_failure`]), and `escalations` how often
/// equipe already raised the ticket.
pub fn after_send_back(reason: SendBackReason, correctness: u32, repeated: bool, escalations: u32) -> Next {
    match reason {
        SendBackReason::Style | SendBackReason::Environment => Next::Nothing,
        SendBackReason::Correctness if correctness >= 3 => Next::PmDecides,
        SendBackReason::Correctness if repeated && escalations < AUTO_ESCALATIONS => Next::StepUp,
        SendBackReason::Correctness => Next::Continue,
    }
}

/// Whether two send-backs' findings name the same failure: most of the
/// shorter one's words (four letters or more, case and punctuation aside)
/// are in the other. Checkers word a recurring failure much the same way;
/// different findings share few such words.
pub fn same_failure(a: &str, b: &str) -> bool {
    fn words(text: &str) -> std::collections::BTreeSet<String> {
        text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 4).map(str::to_lowercase).collect()
    }
    let (a, b) = (words(a), words(b));
    let least = a.len().min(b.len());
    least >= 3 && a.intersection(&b).count() * 2 >= least
}

/// `t` one tier up, after a measured signal that its model is the problem:
/// counted, and never past [`AUTO_CEILING`]. `None` when the person pinned
/// it, when equipe already raised it [`AUTO_ESCALATIONS`] times, or when it
/// is at the ceiling already: it carries on as it is.
pub fn step_up(t: &TicketModel) -> Option<TicketModel> {
    if t.pinned || t.escalations >= AUTO_ESCALATIONS {
        return None;
    }
    let tier = t.tier.map(|now| if now >= AUTO_CEILING { now } else { now.up() });
    if tier == t.tier {
        return None;
    }
    Some(TicketModel { tier, by: if tier.is_some() { TierBy::Escalation } else { t.by }, reason: TierReason::Escalated, escalations: t.escalations + 1, fresh: true, ..t.clone() })
}

/// Whether `t` is a tier equipe's hosted rules put below the table's for
/// being small or settled (standard or light, by the rules, not pinned):
/// such work is raised on its first correctness send-back, or on a second
/// failed self-check, rather than waiting for the same failure twice — the
/// cheaper tier is a bet on the work being small, and coming back wrong says
/// it wasn't (2026-12-03).
pub fn lowered(t: &TicketModel, hosted: bool) -> bool {
    hosted && !t.pinned && t.by == TierBy::Rule && t.escalations < AUTO_ESCALATIONS && t.tier.is_some_and(|tier| tier <= ModelTier::Standard)
}

/// `t` as the person sets it: `tier` for its next lanes, `pinned` against
/// escalation; no tier and not pinned gives it back to the rules.
pub fn set_by_person(t: Option<&TicketModel>, tier: Option<ModelTier>, pinned: bool) -> TicketModel {
    let t = t.cloned().unwrap_or_default();
    // Letting a pin go (or giving the ticket back to equipe) lets a model pick go with it.
    let t = if pinned { t } else { TicketModel { fresh: t.fresh || t.pick.is_some(), pick: None, ..t } };
    match tier {
        Some(tier) => TicketModel { tier: Some(tier), by: TierBy::Person, reason: TierReason::Person, pinned, fresh: t.fresh || t.tier != Some(tier), ..t },
        None if pinned => TicketModel { pinned: true, ..t },
        None => TicketModel { by: TierBy::Rule, pinned: false, tier: if t.by == TierBy::Person { None } else { t.tier }, fresh: t.fresh || t.by == TierBy::Person, ..t },
    }
}

/// `t` with the model the person picks for this ticket alone: `model` (a
/// Claude family or one of its ids), pinned so escalation leaves it be,
/// by `by` at `at`. `None` lets the pick go, and its pin with it. `Err`
/// for a model that isn't Claude's: a pick is a Claude family.
pub fn set_pick(t: Option<&TicketModel>, model: Option<&str>, by: &str, at: i64) -> Result<TicketModel, String> {
    let t = t.cloned().unwrap_or_default();
    Ok(match model {
        Some(model) => {
            let alias = pick_alias(model).ok_or_else(|| format!("{model:?} isn't a Claude model family: pick haiku, sonnet, opus or {PREMIUM_FAMILY}."))?;
            let same = t.pick.as_ref().is_some_and(|p| p.model == alias);
            TicketModel { pick: Some(equipe_protocol::tiers::ModelPick { model: alias.to_owned(), by: by.to_owned(), at }), pinned: true, fresh: t.fresh || !same, ..t }
        }
        None => TicketModel { pinned: t.pinned && t.pick.is_none(), fresh: t.fresh || t.pick.is_some(), pick: None, ..t },
    })
}

/// `t` once its ticket closed: a pick belongs to the ticket's work, and that
/// is over. What was spent on the premium family stays.
pub fn close(t: &TicketModel) -> TicketModel {
    TicketModel { pinned: t.pinned && t.pick.is_none(), pick: None, ..t.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work<'a>(role: &'a str, kind: TicketKind, title: &'a str, body: &'a str) -> Work<'a> {
        Work { role, kind, title, body, label: None, design_qa: false, qa_tier: None, edits: !matches!(role, "qa" | "security" | "data" | "pm"), hosted: false, direct: false, cheap: false }
    }

    fn tier(role: &str, kind: TicketKind, title: &str, body: &str) -> (ModelTier, TierReason, bool) {
        let r = rule(&work(role, kind, title, body)).unwrap();
        (r.tier, r.reason, r.never_lower)
    }

    /// A member on Sonnet that equipe left there (a role's default): nobody chose it.
    const CLAUDE: Member<'static> = Member { engine: Engine::Claude, model: Some("sonnet"), effort: None, catalog: &[], person: false };

    fn codex_catalog() -> Vec<(String, Vec<String>)> {
        let e = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        vec![
            ("gpt-6.1-sol".into(), e(&["low", "medium", "high", "xhigh"])),
            ("gpt-6-astra".into(), e(&["low", "medium", "high"])),
            ("gpt-6-luna".into(), e(&["minimal", "low", "medium"])),
        ]
    }

    fn offers(c: &[(String, Vec<String>)]) -> Vec<Offer<'_>> {
        c.iter().map(|(id, efforts)| Offer { id, efforts, default_effort: Some("medium") }).collect()
    }

    const TESTED: &str = "Run `cargo test -p web` to check.";

    #[test]
    fn the_starter_brand_runs_strong_and_a_deep_step_keeps_the_design_tier() {
        assert_eq!(tier("designer", TicketKind::Task, "Starter brand for Rep Club", "Run starter_brand, then the art-direction turn."), (ModelTier::Strong, TierReason::Design, true));
        assert_eq!(tier("designer", TicketKind::Task, "Deep brand system: tokens, component sheets and guidelines", ""), (ModelTier::Strong, TierReason::Design, false));
        let mut hosted = work("designer", TicketKind::Task, "Starter brand", "");
        hosted.hosted = true;
        assert_eq!(rule(&hosted).unwrap().tier, ModelTier::Strong, "hosted too: never lowered to standard");
    }

    #[test]
    fn routine_code_with_a_narrow_footprint_and_clear_criteria_is_standard() {
        let repro = "Steps to reproduce: export with no rows. Expected: the CSV still has its header row. Run `cargo test -p export`.";
        assert_eq!(tier("backend", TicketKind::Code, "Fix the empty export header", repro), (ModelTier::Standard, TierReason::Small, false));
        assert_eq!(tier("frontend", TicketKind::Code, "Fix a lint warning in the header", TESTED), (ModelTier::Standard, TierReason::Small, false));
        let one_area = "The retry delay in crates/core/src/retry.rs is off by one. Done when `cargo test -p equipe-core retry` passes.";
        assert_eq!(tier("backend", TicketKind::Code, "Fix the retry delay", one_area), (ModelTier::Standard, TierReason::Small, false));
        // Chores: a dependency bump, a config tweak.
        assert_eq!(tier("backend", TicketKind::Code, "Bump the serde dependency", TESTED), (ModelTier::Standard, TierReason::Small, false));
        assert_eq!(tier("backend", TicketKind::Code, "Tweak the config value for retries", TESTED), (ModelTier::Standard, TierReason::Small, false));
    }

    #[test]
    fn features_unclear_specs_and_several_areas_stay_strong() {
        assert_eq!(tier("frontend", TicketKind::Code, "Add a settings page", TESTED), (ModelTier::Strong, TierReason::Code, false), "a feature");
        assert_eq!(tier("mobile", TicketKind::Code, "Fix the pull to refresh", ""), (ModelTier::Strong, TierReason::Code, false), "nothing says what done is");
        assert_eq!(tier("frontend", TicketKind::Code, "Fix a lint warning in the header", "Just fix it."), (ModelTier::Strong, TierReason::Code, false), "small, but nothing checks it");
        let two = "The delay in crates/core/src/retry.rs and the label in crates/desktop/src/views/jobs.rs disagree. Run `cargo test`.";
        assert_eq!(tier("backend", TicketKind::Code, "Fix the retry delay", two).0, ModelTier::Strong, "two areas");
        let spread = "Make the export work across several screens. Run `npm test`.";
        assert_eq!(tier("frontend", TicketKind::Code, "Fix the export", spread).0, ModelTier::Strong, "several areas in words");
        let long = format!("Expected: it works. Run `cargo test`. {}", "Details. ".repeat(120));
        assert_eq!(tier("backend", TicketKind::Code, "Fix the importer", &long).0, ModelTier::Strong, "a long ticket is not a small diff");
        assert_eq!(tier("marketing", TicketKind::Task, "Draft the launch post", ""), (ModelTier::Strong, TierReason::Task, false));
        assert_eq!(tier("marketing", TicketKind::Action, "Reply on the forum", TESTED), (ModelTier::Strong, TierReason::Action, true), "acting in an app is never lowered");
    }

    #[test]
    fn copy_docs_i18n_and_added_tests_are_standard() {
        assert_eq!(tier("backend", TicketKind::Code, "Update the README", ""), (ModelTier::Standard, TierReason::Docs, false));
        assert_eq!(tier("marketing", TicketKind::Task, "Changelog for 1.4", "Check with `npm run lint:md`."), (ModelTier::Standard, TierReason::Docs, false));
        assert_eq!(tier("frontend", TicketKind::Code, "Translate the empty states (i18n)", ""), (ModelTier::Standard, TierReason::Docs, false));
        assert_eq!(tier("frontend", TicketKind::Code, "Fix the wording of the save button", ""), (ModelTier::Standard, TierReason::Docs, false));
        assert_eq!(tier("backend", TicketKind::Code, "Add tests for the export endpoint", TESTED), (ModelTier::Standard, TierReason::Small, false));
        assert_eq!(tier("backend", TicketKind::Code, "Add test coverage for the importer", ""), (ModelTier::Standard, TierReason::Small, false));
    }

    #[test]
    fn read_only_work_is_standard_and_only_trivial_mechanical_work_is_light() {
        assert_eq!(tier("data", TicketKind::Task, "Weekly signups", ""), (ModelTier::Standard, TierReason::ReadOnly, false));
        assert_eq!(tier("data", TicketKind::Task, "Weekly signups", "Verify with the dashboard query test."), (ModelTier::Standard, TierReason::ReadOnly, false), "a query is not trivial");
        assert_eq!(tier("backend", TicketKind::Task, "Investigate the slow export", ""), (ModelTier::Standard, TierReason::ReadOnly, false));
        // Light: a status check, a rename, formatting, links — with a check to run.
        assert_eq!(tier("data", TicketKind::Task, "Status check of the nightly job", "Verify with `make status`."), (ModelTier::Light, TierReason::ReadOnly, false));
        assert_eq!(tier("backend", TicketKind::Code, "Rename the helper", TESTED), (ModelTier::Light, TierReason::Small, false));
        assert_eq!(tier("frontend", TicketKind::Code, "Reformat the stylesheet", "Check with `npm run lint`."), (ModelTier::Light, TierReason::Small, false));
        assert_eq!(tier("backend", TicketKind::Code, "Fix broken links in the guide", "Check with `make links`."), (ModelTier::Light, TierReason::Small, false));
        // Without anything to check it, trivial work is standard, never light.
        assert_eq!(tier("backend", TicketKind::Code, "Rename the helper", ""), (ModelTier::Standard, TierReason::Small, false));
        // A rename everywhere is broad, not trivial.
        assert_eq!(tier("backend", TicketKind::Code, "Rename the job everywhere", TESTED).0, ModelTier::Deep);
    }

    #[test]
    fn deep_is_for_real_risk_and_broad_refactors() {
        assert_eq!(tier("backend", TicketKind::Code, "Retry failed payments", TESTED), (ModelTier::Deep, TierReason::Risk, true));
        assert_eq!(tier("backend", TicketKind::Code, "Add a migration for the orders table", TESTED), (ModelTier::Deep, TierReason::Risk, true));
        assert_eq!(tier("backend", TicketKind::Code, "Fix the race condition in the uploader", TESTED), (ModelTier::Deep, TierReason::Risk, true));
        assert_eq!(tier("backend", TicketKind::Task, "Deploy 1.4", ""), (ModelTier::Deep, TierReason::Risk, true));
        assert_eq!(tier("backend", TicketKind::Code, "Refactor the job queue", TESTED), (ModelTier::Deep, TierReason::Broad, true));
        assert_eq!(tier("frontend", TicketKind::Code, "Use the new token everywhere", TESTED), (ModelTier::Deep, TierReason::Broad, true));
        // Words and docs about risky things are still words.
        let r = rule(&work("frontend", TicketKind::Code, "Fix a typo on the login page", "Run `npm test`.")).unwrap();
        assert_eq!((r.tier, r.reason, r.risk.as_slice()), (ModelTier::Standard, TierReason::Docs, &[RiskTag::Auth][..]), "the risk is still read and shown");
        // Max is never a rule's, nor escalation's: only the person reaches it.
        for w in [work("backend", TicketKind::Code, "Payment migration across the codebase", TESTED), work("security", TicketKind::Task, "Review the secrets storage", "")] {
            assert!(rule(&w).unwrap().tier < ModelTier::Max, "{w:?}");
        }
    }

    #[test]
    fn reviews_design_qa_design_and_the_pm() {
        // QA following a checklist or a check: standard; unclear scope: strong; risk: deep.
        assert_eq!(tier("qa", TicketKind::Task, "Review T-12", TESTED), (ModelTier::Standard, TierReason::Review, false));
        assert_eq!(tier("qa", TicketKind::Task, "Verify T-12 against its checklist", ""), (ModelTier::Standard, TierReason::Review, false));
        assert_eq!(tier("qa", TicketKind::Task, "Review T-9", ""), (ModelTier::Strong, TierReason::Review, false));
        assert_eq!(tier("qa", TicketKind::Task, "Review T-9 across several screens", TESTED).0, ModelTier::Strong, "a wide review");
        assert_eq!(tier("qa", TicketKind::Task, "Review the session token storage", TESTED), (ModelTier::Deep, TierReason::Review, true));
        // A security review is never routine.
        assert_eq!(tier("security", TicketKind::Task, "Review T-5", TESTED), (ModelTier::Strong, TierReason::Review, true));
        assert_eq!(tier("security", TicketKind::Task, "Review the session token storage", ""), (ModelTier::Deep, TierReason::Review, true));
        // Design work: strong, standard when small.
        assert_eq!(tier("designer", TicketKind::Code, "New empty states", TESTED), (ModelTier::Strong, TierReason::Design, false));
        assert_eq!(tier("designer", TicketKind::Code, "Tweak the icon label", TESTED), (ModelTier::Standard, TierReason::Design, false));
        // A logo round: the platform's tool does the work, the designer drives it on the standard tier.
        assert_eq!(tier("designer", TicketKind::Task, "Logo for OnePass", ""), (ModelTier::Standard, TierReason::Design, false));
        assert_eq!(tier("designer", TicketKind::Task, "Tighten the mark", "Design step: logo"), (ModelTier::Standard, TierReason::Design, false));
        assert_eq!(tier("designer", TicketKind::Task, "Starter brand for OnePass", "").0, ModelTier::Strong, "the starter's art direction keeps its tier");
        // Design QA: a checklist over small UI changes, unless the squad's policy says higher.
        let qa = rule(&Work { design_qa: true, ..work("designer", TicketKind::Task, "Design QA of T-4", "") }).unwrap();
        assert_eq!((qa.tier, qa.reason, qa.never_lower), (ModelTier::Standard, TierReason::DesignQa, false));
        let deep = rule(&Work { design_qa: true, qa_tier: Some(QaTier { tier: ModelTier::Deep, below_floor: true }), ..work("designer", TicketKind::Task, "Design QA of T-4", "") }).unwrap();
        assert_eq!(deep.tier, ModelTier::Deep);
        assert!(rule(&work("pm", TicketKind::Task, "Plan the quarter", "")).is_none(), "the PM keeps its own model");
    }

    #[test]
    fn a_footprint_is_the_areas_its_paths_name() {
        assert_eq!(areas("Fix crates/core/src/a.rs and crates/core/tests/b.rs"), 1);
        assert_eq!(areas("Fix `crates/core/src/a.rs` and (crates/desktop/src/b.rs)."), 2);
        assert_eq!(areas("The input/output of the job and https://example.com/a/b.html"), 0, "not paths");
        assert_eq!(areas("docs/GUIDE.md"), 1);
        assert!(narrow("A fix in src/auth/session.rs"));
        assert!(!narrow("A fix in src/a/x.rs and lib/b/y.rs"));
        assert!(!narrow("Change it across the app"));
    }

    #[test]
    fn risk_is_read_from_words_and_paths_and_never_lowered() {
        assert_eq!(risk_tags("Fix the login redirect in src/auth/session.rs"), [RiskTag::Auth]);
        assert_eq!(risk_tags("Stripe webhook retries"), [RiskTag::Payments]);
        assert_eq!(risk_tags("Add a migration for the orders table"), [RiskTag::Migration]);
        assert_eq!(risk_tags("Rotate the leaked secret"), [RiskTag::Security]);
        assert_eq!(risk_tags("Race condition in the uploader"), [RiskTag::Concurrency]);
        assert_eq!(risk_tags("Deploy 1.4 to production"), [RiskTag::Release]);
        assert_eq!(risk_tags("Update auth.rs"), [RiskTag::Auth]);
        assert!(risk_tags("Show the author's name").is_empty(), "author is not auth");
        assert!(risk_tags("Make the button blue").is_empty());
        assert!(risk_tags("Use an atomic design system and purge the cache in production mode").is_empty(), "words that name nothing risky");
        let r = rule(&work("frontend", TicketKind::Code, "Fix the login redirect", "Run `npm test`.")).unwrap();
        assert_eq!((r.tier, r.reason, r.never_lower, r.risk.as_slice()), (ModelTier::Deep, TierReason::Risk, true, &[RiskTag::Auth][..]));
    }

    #[test]
    fn the_premium_family_is_only_ever_picked_by_the_person() {
        assert_eq!(cap_premium(Engine::Claude, Some("fable"), false).as_deref(), Some("opus"));
        assert_eq!(cap_premium(Engine::Claude, Some("claude-fable-5-1[1m]"), false).as_deref(), Some("opus"));
        assert_eq!(cap_premium(Engine::Claude, Some("fable"), true).as_deref(), Some("fable"));
        assert_eq!(cap_premium(Engine::Claude, Some("claude-opus-5-5"), false).as_deref(), Some("claude-opus-5-5"));
        assert_eq!(cap_premium(Engine::Codex, Some("gpt-6.1-sol"), false).as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(cap_premium(Engine::Claude, None, false), None);
        // Tier targets, a member the person put on it, and a step up never give it.
        let fable = Member { engine: Engine::Claude, model: Some("fable"), effort: Some("max"), catalog: &[], person: true };
        for tier in ModelTier::ALL {
            assert_ne!(target(tier, Engine::Claude).0, "fable");
            for kept in [true, false] {
                assert_ne!(resolve(tier, &fable, kept).0.as_deref(), Some("fable"), "{tier:?} {kept}");
            }
        }
        let rule = Rule { tier: ModelTier::Strong, reason: TierReason::Code, never_lower: false, below_floor: false, risk: Vec::new() };
        let prev = TicketModel { tier: Some(ModelTier::Max), by: TierBy::Escalation, ..TicketModel::default() };
        for prev in [None, Some(&prev)] {
            assert_ne!(choose(prev, Some(&rule), &fable, ModelChoice::QualityFirst).model.as_deref(), Some("fable"));
            assert_ne!(choose(prev, None, &fable, ModelChoice::Off).model.as_deref(), Some("fable"));
        }
        let up = step_up(&TicketModel { tier: Some(ModelTier::Strong), ..TicketModel::default() }).unwrap();
        assert_ne!(choose(Some(&up), Some(&rule), &fable, ModelChoice::QualityFirst).model.as_deref(), Some("fable"));
    }

    #[test]
    fn a_ticket_pick_makes_premium_explicit_for_that_ticket_alone() {
        let member = Member { engine: Engine::Claude, model: Some("sonnet"), effort: None, catalog: &[], person: false };
        let rule = Rule { tier: ModelTier::Strong, reason: TierReason::Code, never_lower: false, below_floor: false, risk: Vec::new() };
        let picked = set_pick(None, Some("claude-fable-5-1[1m]"), "you", 7).unwrap();
        let pick = picked.pick.clone().unwrap();
        assert_eq!((pick.model.as_str(), pick.by.as_str(), pick.at, picked.pinned), ("fable", "you", 7, true));
        // Every lane of the picked ticket runs on it, the lane's tier alone aside.
        let a = choose(Some(&picked), Some(&rule), &member, ModelChoice::QualityFirst);
        assert_eq!((a.model.as_deref(), a.ticket.pick.is_some()), (Some("fable"), true));
        let kept = choose(Some(&a.ticket), Some(&rule), &member, ModelChoice::Off);
        assert_eq!(kept.model.as_deref(), Some("fable"), "again, whatever the squad's choice");
        // Another ticket, a follow-up (no model of its own), and the member: capped as before.
        for prev in [None, Some(&TicketModel::default())] {
            assert_eq!(choose(prev, Some(&rule), &member, ModelChoice::QualityFirst).model.as_deref(), Some("opus"));
        }
        let on_fable = Member { model: Some("fable"), person: true, ..member };
        assert_eq!(choose(None, Some(&rule), &on_fable, ModelChoice::QualityFirst).model.as_deref(), Some("opus"), "the member's own fable still gives opus here");
        // An automatic step-up on a picked ticket neither drops nor widens it; on an unpicked one it stays capped.
        let mut up = step_up(&TicketModel { tier: Some(ModelTier::Strong), pinned: false, ..picked.clone() }).unwrap();
        assert!(up.pick.is_some());
        up.pinned = false;
        assert_eq!(choose(Some(&up), Some(&rule), &member, ModelChoice::QualityFirst).model.as_deref(), Some("fable"));
        let plain = step_up(&TicketModel { tier: Some(ModelTier::Strong), ..TicketModel::default() }).unwrap();
        assert_eq!(choose(Some(&plain), Some(&rule), &member, ModelChoice::QualityFirst).model.as_deref(), Some("opus"));
        // Codex lanes ignore a Claude pick.
        let codex = Member { engine: Engine::Codex, model: Some("sol"), ..member };
        assert_ne!(choose(Some(&picked), Some(&rule), &codex, ModelChoice::QualityFirst).model.as_deref(), Some("fable"));
        // Unpin and closing let it go; the spend stays.
        let unpinned = set_by_person(Some(&picked), Some(ModelTier::Strong), false);
        assert!(unpinned.pick.is_none() && !unpinned.pinned);
        assert!(set_by_person(Some(&picked), Some(ModelTier::Strong), true).pick.is_some(), "raising a pinned one keeps it");
        assert!(set_by_person(Some(&picked), None, false).pick.is_none(), "given back to equipe");
        let spent = TicketModel { premium_tokens: 9, ..picked.clone() };
        let closed = close(&spent);
        assert!(closed.pick.is_none() && !closed.pinned);
        assert_eq!(closed.premium_tokens, 9);
        let gone = set_pick(Some(&picked), None, "you", 8).unwrap();
        assert!(gone.pick.is_none() && !gone.pinned);
        assert!(set_pick(None, Some("gpt-6.1-sol"), "you", 1).is_err());
    }

    #[test]
    fn tiers_map_to_each_engines_models() {
        assert_eq!(target(ModelTier::Strong, Engine::Claude), ("opus", "medium"));
        assert_eq!(target(ModelTier::Standard, Engine::Claude), ("sonnet", "medium"));
        assert_eq!(target(ModelTier::Light, Engine::Claude), ("haiku", "medium"));
        assert_eq!(target(ModelTier::Standard, Engine::Codex), ("sol", "low"));
        assert_eq!(model_rank(Engine::Claude, "claude-opus-5-5"), Some(2));
        assert_eq!(model_rank(Engine::Claude, "sonnet"), Some(1));
        assert_eq!(model_rank(Engine::Codex, "gpt-6.1-sol"), Some(1));
        assert_eq!(model_rank(Engine::Codex, "gpt-6-astra"), Some(2));
        assert_eq!(model_rank(Engine::Codex, "gpt-5.6-terra"), None);
        assert_eq!(model_rank(Engine::Claude, "@openrouter/claude-opus"), None, "a provider's model: unknown");
    }

    #[test]
    fn the_members_own_model_and_effort_cover_the_tiers_they_reach() {
        // Sonnet at Claude Code's own effort: standard; Opus there: the top.
        assert_eq!(floor(&CLAUDE), Some(ModelTier::Standard));
        assert_eq!(floor(&Member { model: Some("opus"), ..CLAUDE }), Some(ModelTier::Max));
        assert_eq!(floor(&Member { model: Some("opus"), effort: Some("medium"), ..CLAUDE }), Some(ModelTier::Strong));
        assert_eq!(floor(&Member { model: Some("haiku"), effort: Some("low"), ..CLAUDE }), Some(ModelTier::Light));
        assert_eq!(floor(&Member { model: None, ..CLAUDE }), None);
        let c = codex_catalog();
        let catalog = offers(&c);
        let sol = Member { engine: Engine::Codex, model: Some("gpt-6.1-sol"), effort: None, catalog: &catalog, person: true };
        assert_eq!(floor(&sol), Some(ModelTier::Strong), "Sol at its default, medium");
    }

    #[test]
    fn a_ticket_runs_on_its_own_tier_whatever_model_its_member_came_up_on() {
        let routine = rule(&work("backend", TicketKind::Code, "Bump the serde dependency", TESTED)).unwrap();
        // A member that came up on Opus after an automatic move (nobody chose it): Sonnet, medium.
        let opus = Member { model: Some("claude-opus-5-5"), ..CLAUDE };
        let c = choose(None, Some(&routine), &opus, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.ticket.reason, c.ticket.shadow, c.ticket.by), (Some(ModelTier::Standard), TierReason::Small, None, TierBy::Rule));
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("sonnet"), Some("medium")));
        assert_eq!(c.ticket.classified, Some(TierReason::Small));
        // A member with no model at all gets the tier's, not the engine's default.
        let none = Member { model: None, ..CLAUDE };
        let c = choose(None, Some(&routine), &none, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("sonnet"), Some("medium")));
        // A feature on a Sonnet member: Opus at medium, not the engine's own xhigh.
        let feature = rule(&work("frontend", TicketKind::Code, "Add a settings page", TESTED)).unwrap();
        let c = choose(None, Some(&feature), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.model.as_deref(), c.effort.as_deref()), (Some(ModelTier::Strong), Some("opus"), Some("medium")));
        // Risk: Opus at high; nothing cheaper recorded.
        let risky = rule(&work("backend", TicketKind::Code, "Payment retries", TESTED)).unwrap();
        let c = choose(None, Some(&risky), &opus, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.model.as_deref(), c.effort.as_deref(), c.ticket.reason), (Some(ModelTier::Deep), Some("claude-opus-5-5"), Some("high"), TierReason::Risk));
        assert_eq!((c.ticket.risk.as_slice(), c.ticket.shadow), (&[RiskTag::Payments][..], None));
        // The PM keeps its own model.
        let c = choose(None, None, &opus, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.ticket.reason), (Some("claude-opus-5-5"), TierReason::Pm));
        // A provider's model is the person's: left alone.
        let provider = Member { engine: Engine::Codex, model: Some("@nebius/nemotron-ultra"), effort: None, catalog: &[], person: false };
        let c = choose(None, Some(&routine), &provider, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.ticket.tier, c.ticket.reason), (Some("@nebius/nemotron-ultra"), None, TierReason::MemberOwn));
    }

    #[test]
    fn only_a_model_the_person_chose_is_a_floor() {
        let routine = rule(&work("backend", TicketKind::Code, "Bump the serde dependency", TESTED)).unwrap();
        let opus = Member { model: Some("claude-opus-5-5"), effort: Some("high"), person: true, ..CLAUDE };
        let c = choose(None, Some(&routine), &opus, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("claude-opus-5-5"), Some("high")), "never a weaker model or less thinking than the person chose");
        assert_eq!((c.ticket.tier, c.ticket.reason, c.ticket.shadow), (Some(ModelTier::Deep), TierReason::MemberFloor, Some(ModelTier::Standard)), "the rule's tier recorded beside it");
        assert_eq!(c.ticket.classified, Some(TierReason::Small), "what the rules made of it is kept");
        // A person's Opus at Claude Code's own effort: the top.
        let c = choose(None, Some(&routine), &Member { effort: None, ..opus }, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.effort), (Some(ModelTier::Max), None));
        // A person's Sonnet: a feature still goes to Opus.
        let feature = rule(&work("frontend", TicketKind::Code, "Add a settings page", TESTED)).unwrap();
        let c = choose(None, Some(&feature), &Member { person: true, ..CLAUDE }, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("opus"), None), "raised, at the member's own effort");
    }

    #[test]
    fn off_is_the_members_own_model_and_unknown_models_are_left_alone() {
        let code = rule(&work("frontend", TicketKind::Code, "Add a page", "Run tests.")).unwrap();
        let c = choose(None, Some(&code), &CLAUDE, ModelChoice::Off);
        assert_eq!((c.model.as_deref(), c.effort, c.ticket.reason), (Some("sonnet"), None, TierReason::MemberOwn));
    }

    #[test]
    fn design_qa_runs_at_its_policys_tier_below_the_member_unless_the_person_set_its_model() {
        let opus = Member { model: Some("opus"), effort: Some("high"), ..CLAUDE };
        let qa = |tier, below_floor| rule(&Work { design_qa: true, qa_tier: Some(QaTier { tier, below_floor }), ..work("designer", TicketKind::Task, "Design QA of T-4", "") }).unwrap();
        // Nobody but equipe set the designer's Opus: Sonnet at medium.
        let c = choose(None, Some(&qa(ModelTier::Standard, true)), &opus, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.model.as_deref(), c.effort.as_deref(), c.ticket.reason), (Some(ModelTier::Standard), Some("sonnet"), Some("medium"), TierReason::DesignQa));
        // Escalated by the policy: Opus at high.
        let c = choose(None, Some(&qa(ModelTier::Deep, true)), &opus, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("opus"), Some("high")));
        // The person set the member's model: kept, the cheaper tier only recorded.
        let person = Member { person: true, ..opus };
        let c = choose(None, Some(&qa(ModelTier::Standard, false)), &person, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref(), c.ticket.shadow), (Some("opus"), Some("high"), Some(ModelTier::Standard)));
        // The person's tier on the ticket, and off, win over the policy.
        let pinned = set_by_person(None, Some(ModelTier::Max), false);
        let c = choose(Some(&pinned), Some(&qa(ModelTier::Standard, true)), &opus, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.ticket.reason), (Some(ModelTier::Max), TierReason::Person));
        let c = choose(None, Some(&qa(ModelTier::Standard, true)), &opus, ModelChoice::Off);
        assert_eq!((c.model.as_deref(), c.ticket.reason), (Some("opus"), TierReason::MemberOwn));
        // On Codex the same step is its own engine's.
        let catalog = codex_catalog();
        let offers = offers(&catalog);
        let sol = Member { engine: Engine::Codex, model: Some("gpt-6.1-sol"), effort: Some("high"), catalog: &offers, person: false };
        let c = choose(None, Some(&qa(ModelTier::Standard, true)), &sol, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("gpt-6.1-sol"), Some("low")));
    }

    #[test]
    fn a_ticket_keeps_its_tier_when_its_member_moves_engines() {
        let risky = rule(&work("backend", TicketKind::Code, "Migrate the users table", TESTED)).unwrap();
        let first = choose(None, Some(&risky), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((first.ticket.tier, first.model.as_deref(), first.effort.as_deref()), (Some(ModelTier::Deep), Some("opus"), Some("high")));
        // Moved to Codex on Sol at its default: the same tier, on Codex's model.
        let c = codex_catalog();
        let catalog = offers(&c);
        let codex = Member { engine: Engine::Codex, model: Some("gpt-6.1-sol"), effort: None, catalog: &catalog, person: false };
        let moved = choose(Some(&first.ticket), Some(&risky), &codex, ModelChoice::QualityFirst);
        assert_eq!((moved.ticket.tier, moved.ticket.engine, moved.model.as_deref(), moved.effort.as_deref()), (Some(ModelTier::Deep), Some(Engine::Codex), Some("gpt-6.1-sol"), Some("high")));
        // A raised ticket (an older escalation to max) keeps its tier across the move too.
        let raised = TicketModel { tier: Some(ModelTier::Max), by: TierBy::Escalation, reason: TierReason::Escalated, escalations: 1, fresh: true, ..first.ticket.clone() };
        let moved = choose(Some(&raised), Some(&risky), &codex, ModelChoice::QualityFirst);
        assert_eq!((moved.ticket.tier, moved.ticket.reason, moved.effort.as_deref()), (Some(ModelTier::Max), TierReason::Escalated, Some("xhigh")));
        // A Codex model without xhigh takes its highest below.
        let astra = Member { model: Some("gpt-6-astra"), ..codex };
        assert_eq!(resolve(ModelTier::Max, &astra, true), (Some("gpt-6-astra".into()), Some("high".into())));
        // A person's member on Luna is raised to the account's latest Sol.
        let luna = Member { model: Some("gpt-6-luna"), person: true, ..codex };
        assert_eq!(resolve(ModelTier::Strong, &luna, true).0.as_deref(), Some("gpt-6.1-sol"));
        // A member on Opus after a move to Claude is Sonnet for routine work, not Opus.
        let routine = rule(&work("backend", TicketKind::Code, "Bump the serde dependency", TESTED)).unwrap();
        let back = Member { model: Some("opus"), effort: None, ..CLAUDE };
        assert_eq!(choose(None, Some(&routine), &back, ModelChoice::QualityFirst).model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn a_send_back_continues_and_only_the_same_failure_twice_climbs_once() {
        // A first send-back, or a different one: back to the same conversation, same model.
        assert_eq!(after_send_back(SendBackReason::Correctness, 1, false, 0), Next::Continue);
        assert_eq!(after_send_back(SendBackReason::Correctness, 2, false, 0), Next::Continue);
        // The same failure from the same checker again: one tier up, once.
        assert_eq!(after_send_back(SendBackReason::Correctness, 2, true, 0), Next::StepUp);
        assert_eq!(after_send_back(SendBackReason::Correctness, 2, true, 1), Next::Continue, "raised once already");
        // The third: the PM decides, whatever came back.
        assert_eq!(after_send_back(SendBackReason::Correctness, 3, false, 0), Next::PmDecides);
        assert_eq!(after_send_back(SendBackReason::Correctness, 6, true, 1), Next::PmDecides);
        for n in 1..5 {
            assert_eq!(after_send_back(SendBackReason::Style, n, true, 0), Next::Nothing);
            assert_eq!(after_send_back(SendBackReason::Environment, n, true, 0), Next::Nothing);
        }
    }

    #[test]
    fn the_same_failure_is_told_from_a_different_one() {
        let first = "1. The booking form accepts a date in the past: /api/book returns 200 for 2020-01-01.";
        let again = "Still failing: /api/book accepts a booking date in the past (2020-01-01 returns 200).";
        let other = "The Hold to talk button is pushed off the screen at large text in chat.tsx.";
        assert!(same_failure(first, again));
        assert!(!same_failure(first, other));
        assert!(!same_failure("", first), "nothing said is nothing repeated");
        assert!(!same_failure("Fix it.", "Fix it."), "too few words to tell");
    }

    #[test]
    fn escalation_is_a_capped_safety_net() {
        let routine = rule(&work("backend", TicketKind::Code, "Bump the serde dependency", TESTED)).unwrap();
        let first = choose(None, Some(&routine), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((first.ticket.tier, first.model.as_deref(), first.effort.as_deref()), (Some(ModelTier::Standard), Some("sonnet"), Some("medium")));
        // Raised once: the next lane is Opus at medium, counted.
        let up = step_up(&first.ticket).unwrap();
        assert_eq!((up.tier, up.by, up.reason, up.escalations, up.fresh), (Some(ModelTier::Strong), TierBy::Escalation, TierReason::Escalated, 1, true));
        let next = choose(Some(&up), Some(&routine), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((next.ticket.tier, next.ticket.reason, next.fresh, next.model.as_deref(), next.effort.as_deref()), (Some(ModelTier::Strong), TierReason::Escalated, true, Some("opus"), Some("medium")));
        assert_eq!(next.ticket.classified, Some(TierReason::Small), "what the rules made of it is still kept");
        assert_eq!(next.ticket.shadow, Some(ModelTier::Standard), "and what they asked");
        // Once only: a second raise is refused, and the ticket never comes back down mid-way.
        assert_eq!(step_up(&next.ticket), None);
        let later = choose(Some(&next.ticket), Some(&routine), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(later.ticket.tier, Some(ModelTier::Strong), "a raised ticket never comes back down mid-way");
        // Never past deep by itself: max is the person's.
        let deep = TicketModel { tier: Some(ModelTier::Deep), ..TicketModel::default() };
        assert_eq!(step_up(&deep), None);
        let strong = TicketModel { tier: Some(ModelTier::Strong), ..TicketModel::default() };
        assert_eq!(step_up(&strong).unwrap().tier, Some(ModelTier::Deep));
        // On the member's own model there is nowhere to go: it carries on as it is.
        assert_eq!(step_up(&TicketModel::default()), None);
        // Trivial work escalates to Standard first.
        let light = rule(&work("backend", TicketKind::Code, "Rename the helper", TESTED)).unwrap();
        let c = choose(None, Some(&light), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.model.as_deref()), (Some(ModelTier::Light), Some("haiku")));
        assert_eq!(step_up(&c.ticket).unwrap().tier, Some(ModelTier::Standard));
        // Pinned by the person: escalation leaves it be.
        assert_eq!(step_up(&TicketModel { pinned: true, ..first.ticket.clone() }), None);
        // On a member the person set to Opus, a lane never goes under it — escalation or not.
        let person = Member { model: Some("opus"), effort: Some("medium"), person: true, ..CLAUDE };
        let c = choose(None, Some(&routine), &person, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.tier, c.model.as_deref()), (Some(ModelTier::Strong), Some("opus")));
    }

    #[test]
    fn the_person_raises_lowers_and_pins() {
        let code = rule(&work("backend", TicketKind::Code, "Add an endpoint", "Run tests.")).unwrap();
        let first = choose(None, Some(&code), &CLAUDE, ModelChoice::QualityFirst);
        // Lower: their call, below what the rules ask.
        let lowered = set_by_person(Some(&first.ticket), Some(ModelTier::Light), false);
        let c = choose(Some(&lowered), Some(&code), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.ticket.reason, c.fresh), (Some("haiku"), TierReason::Person, true));
        // Raise and pin: kept even when choice is off, and escalation leaves it.
        let pinned = set_by_person(Some(&c.ticket), Some(ModelTier::Max), true);
        let c = choose(Some(&pinned), Some(&code), &CLAUDE, ModelChoice::Off);
        assert_eq!((c.model.as_deref(), c.effort.as_deref(), c.ticket.pinned), (Some("opus"), Some("xhigh"), true));
        assert_eq!(step_up(&c.ticket), None);
        // Given back: the rules again.
        let auto = set_by_person(Some(&c.ticket), None, false);
        assert_eq!((auto.by, auto.pinned, auto.tier), (TierBy::Rule, false, None));
        let c = choose(Some(&auto), Some(&code), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((c.ticket.by, c.model.as_deref()), (TierBy::Rule, Some("opus")));
    }

    #[test]
    fn nothing_here_depends_on_the_plans_or_parallel_work() {
        // `choose` takes no plan and no parallel mode: Max or a plan running
        // low can only shrink the lanes, never lower a tier.
        let code = rule(&work("frontend", TicketKind::Code, "Add a page", "Run tests.")).unwrap();
        let a = choose(None, Some(&code), &CLAUDE, ModelChoice::QualityFirst);
        let b = choose(None, Some(&code), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(a, b);
    }

    fn hosted_tier(role: &str, kind: TicketKind, title: &str, body: &str) -> (ModelTier, TierReason, bool) {
        let r = rule(&Work { hosted: true, ..work(role, kind, title, body) }).unwrap();
        (r.tier, r.reason, r.never_lower)
    }

    #[test]
    fn who_may_see_or_change_data_is_an_access_rule_and_keeps_the_fuller_path() {
        // The booking-fix scenario of the quality gate: the owner's list of other people's bookings.
        let ask = "People who book a class on my studio site get the \"Booked!\" message, but their booking never shows up in my list of bookings. Can you fix it?";
        let direct = |title: &str, body: &str| rule(&Work { hosted: true, direct: true, ..work("engineer", TicketKind::Code, title, body) }).unwrap();
        let fix = direct("Bookings never show in the owner's list", ask);
        assert!(fix.risk.contains(&RiskTag::Auth), "{:?}", fix.risk);
        assert_eq!(fix.tier, ModelTier::Deep, "the fuller path: deep tier, and QA reads the risk");
        for said in ["Make the admin page show every order", "Only the owner can see the sign-ups", "Keep customers' personal data private", "Decide who can edit the entries"] {
            assert!(risk_tags(said).contains(&RiskTag::Auth), "{said}");
        }
        // A copy or colour edit, a page of classes: no access rule.
        for said in ["Change the heading to Find your class and the Book button to orange", "Add a FAQ section under the classes", "Show the weekly classes on the home page"] {
            assert!(!risk_tags(said).contains(&RiskTag::Auth), "{said}");
        }
        // QA of such a change reads the same risk and stays on the deep tier.
        assert_eq!(hosted_tier("qa", TicketKind::Task, "Test run: Bookings never show in the owner's list", ask).0, ModelTier::Deep);
    }

    #[test]
    fn a_squad_that_builds_directly_runs_on_standard_unless_the_work_is_risky_or_broad() {
        let direct = |role: &str, kind: TicketKind, title: &str, body: &str| rule(&Work { hosted: true, direct: true, ..work(role, kind, title, body) }).unwrap().tier;
        // A new page, a feature, a design: standard (the table had them on strong or deep).
        assert_eq!(hosted_tier("engineer", TicketKind::Code, "Build the dog walking booking page and deploy it", "One page, a form that saves bookings.").0, ModelTier::Deep);
        assert_eq!(direct("engineer", TicketKind::Code, "Build the dog walking booking page and deploy it", "One page, a form that saves bookings."), ModelTier::Standard);
        assert_eq!(direct("engineer", TicketKind::Code, "Add a contact form to the site", ""), ModelTier::Standard);
        assert_eq!(direct("designer", TicketKind::Code, "Design the pricing page", ""), ModelTier::Standard);
        // A few words stay on the cheapest tier.
        assert_eq!(direct("engineer", TicketKind::Code, "Fix a typo in the hero", ""), ModelTier::Light);
        // Risk, a broad change and security keep the table.
        assert_eq!(direct("engineer", TicketKind::Code, "Add sign-in with email", ""), ModelTier::Deep);
        assert_eq!(direct("engineer", TicketKind::Code, "Take payments with Stripe and deploy", ""), ModelTier::Deep);
        assert_eq!(direct("engineer", TicketKind::Code, "Refactor the layout across all pages", ""), ModelTier::Deep);
        // A review runs one focused round on the standard tier, risk or not: risk decides whether it happens.
        assert_eq!(direct("security", TicketKind::Task, "Review the session token storage", ""), ModelTier::Standard);
        assert_eq!(direct("qa", TicketKind::Task, "Test run: take payments with Stripe", ""), ModelTier::Standard);
        // Escalation still reaches Opus: lowered, raised on its first send-back.
        let r = rule(&Work { hosted: true, direct: true, ..work("engineer", TicketKind::Code, "Add a contact form to the site", "") }).unwrap();
        let c = choose(None, Some(&r), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(c.model.as_deref(), Some("sonnet"));
        assert!(lowered(&c.ticket, true));
        let up = step_up(&c.ticket).unwrap();
        assert_eq!(choose(Some(&up), Some(&r), &CLAUDE, ModelChoice::QualityFirst).model.as_deref(), Some("opus"));
    }

    #[test]
    fn the_cheapest_builder_first_starts_risky_work_on_standard_and_raises_it_on_evidence() {
        let cheap = |role: &str, kind: TicketKind, title: &str, body: &str| rule(&Work { hosted: true, direct: true, cheap: true, ..work(role, kind, title, body) }).unwrap();
        // The igeon first version: booking, a health questionnaire and sign-in. Its words still carry the risk
        // (the review reads it), but the builder starts on the standard tier.
        let first = cheap("engineer", TicketKind::Code, "Build the first version: booking, health questionnaire, sign-in and credits", "Clients sign in, book a session and fill in a health questionnaire.");
        assert!(first.risk.contains(&RiskTag::Auth), "{:?}", first.risk);
        assert_eq!(first.tier, ModelTier::Standard);
        assert_eq!(cheap("engineer", TicketKind::Code, "Take payments with Stripe and deploy", "").tier, ModelTier::Standard);
        // Kept above standard (a broad change, the starter brand): the strong tier, medium effort, never deep.
        let broad = cheap("engineer", TicketKind::Code, "Refactor the layout across all pages", "");
        assert_eq!(broad.tier, ModelTier::Strong);
        assert_eq!(target(broad.tier, Engine::Claude), ("opus", "medium"));
        assert_eq!(cheap("designer", TicketKind::Task, "Starter brand for Rep Club", "").tier, ModelTier::Strong);
        // Few words stay light.
        assert_eq!(cheap("engineer", TicketKind::Code, "Fix a typo in the hero", "").tier, ModelTier::Light);
        // The switch off (today's default): risk keeps the builder on the deep tier.
        let off = rule(&Work { hosted: true, direct: true, ..work("engineer", TicketKind::Code, "Take payments with Stripe and deploy", "") }).unwrap();
        assert_eq!(off.tier, ModelTier::Deep);
        // Escalation: started on Sonnet, it is work kept low, and its first send-back (or a second failed
        // self-check) raises it to Opus at medium effort, in the same conversation.
        let c = choose(None, Some(&first), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("sonnet"), Some("medium")));
        assert!(lowered(&c.ticket, true), "a send-back raises it at once");
        assert_eq!(after_send_back(SendBackReason::Correctness, 1, false, 0), Next::Continue, "the runtime turns this into a step up for lowered work");
        let up = step_up(&c.ticket).unwrap();
        let raised = choose(Some(&up), Some(&first), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((raised.model.as_deref(), raised.effort.as_deref()), (Some("opus"), Some("medium")));
        assert_eq!(raised.ticket.reason, TierReason::Escalated);
        // The person's own choices still win: "most careful" keeps strong at least.
        assert!(choose(None, Some(&first), &CLAUDE, ModelChoice::Best).ticket.tier >= Some(ModelTier::Strong));
    }

    #[test]
    fn a_hosted_squads_small_style_edits_run_standard_and_new_things_keep_the_table() {
        // Copy, colour, size and one-line edits of what exists: standard for the engineer too, labeled or not (2026-12-03).
        for title in ["Change the primary button colour to brand blue", "Make the hero heading text smaller", "Darken the footer background", "One-line change: show the price with two decimals", "Round the card corners (radius 12)"] {
            assert_eq!(hosted_tier("engineer", TicketKind::Code, title, "").0, ModelTier::Standard, "{title}");
            assert_ne!(tier("engineer", TicketKind::Code, title, "").0, ModelTier::Light, "self-hosted squads keep the table: {title}");
        }
        // A new thing, polish, a broad change or a risk keeps the table's tier.
        for title in ["Add a colour picker to the editor", "Polish the landing page colours", "Refactor the colour tokens", "Change the checkout button colour and the Stripe payment flow"] {
            assert_ne!(hosted_tier("engineer", TicketKind::Code, title, "").0, ModelTier::Standard, "{title}");
        }
    }

    #[test]
    fn work_put_on_a_cheaper_tier_for_being_small_is_raised_when_it_comes_back() {
        let small = rule(&Work { hosted: true, ..work("engineer", TicketKind::Code, "Make the hero heading text smaller", "") }).unwrap();
        let c = choose(None, Some(&small), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(c.ticket.tier, Some(ModelTier::Standard));
        assert!(lowered(&c.ticket, true), "lowered by the hosted rules");
        assert!(!lowered(&c.ticket, false), "not on a self-hosted squad");
        // Raised once, to a deeper tier, and then no longer "lowered".
        let up = step_up(&c.ticket).unwrap();
        assert!(up.tier > Some(ModelTier::Standard));
        assert!(!lowered(&up, true));
        assert_eq!(choose(Some(&up), Some(&small), &CLAUDE, ModelChoice::QualityFirst).model.as_deref(), Some("opus"), "escalation still reaches Opus");
        // The person's pick and a feature's strong tier are never "lowered".
        let pinned = set_by_person(Some(&c.ticket), Some(ModelTier::Standard), true);
        assert!(!lowered(&pinned, true));
        let feature = rule(&Work { hosted: true, ..work("engineer", TicketKind::Code, "Build the booking page", "A new page with a form") }).unwrap();
        assert!(!lowered(&choose(None, Some(&feature), &CLAUDE, ModelChoice::QualityFirst).ticket, true));
    }

    #[test]
    fn a_hosted_squad_keeps_screens_strong_and_routes_the_rest() {
        // The first-run build: a screen shipped live keeps Opus · high (the A/B's finding).
        let first = hosted_tier("backend", TicketKind::Code, "Build the dog walking booking page and deploy it", "One page, a form that saves bookings. Deploy with the platform tool.");
        assert_eq!(first, (ModelTier::Deep, TierReason::Risk, true));
        assert_eq!(hosted_tier("backend", TicketKind::Code, "Add an endpoint that lists bookings by day and deploy it", "").0, ModelTier::Standard);
        assert_eq!(tier("backend", TicketKind::Code, "Build the dog walking booking page and deploy it", "").0, ModelTier::Deep, "self-hosted squads keep the table");
        // An imported site put live as it is: standard, deploy and all.
        let import = hosted_tier("frontend", TicketKind::Code, "Put the imported site live as it is and deploy it", "A static site that looks and reads exactly like the original. Do not redesign.");
        assert_eq!(import, (ModelTier::Standard, TierReason::Risk, true));
        // Server work with nothing on screen: standard; a screen stays strong.
        assert_eq!(hosted_tier("backend", TicketKind::Code, "Add an endpoint that lists bookings by day", "").0, ModelTier::Standard);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Add a pricing section", "").0, ModelTier::Strong);
        assert_eq!(hosted_tier("backend", TicketKind::Code, "Add a bookings page", "").0, ModelTier::Strong);
        // A foundation, other risks, design, reviews, broad changes and actions keep their tier.
        assert_eq!(hosted_tier("backend", TicketKind::Code, "Set up the data model for bookings", "").0, ModelTier::Strong);
        assert_eq!(hosted_tier("backend", TicketKind::Code, "Add sign-in with email", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("backend", TicketKind::Code, "Take payments with Stripe and deploy", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("designer", TicketKind::Code, "Create the design system", "").0, ModelTier::Strong);
        // QA checks on the standard tier; a risk keeps the deep one, and security keeps the table.
        assert_eq!(hosted_tier("qa", TicketKind::Task, "QA the booking flow", "").0, ModelTier::Standard);
        assert_eq!(tier("qa", TicketKind::Task, "QA the booking flow", "").0, ModelTier::Strong, "self-hosted squads keep the table");
        assert_eq!(hosted_tier("qa", TicketKind::Task, "Test the checkout with Stripe payments", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("security", TicketKind::Task, "Review the booking flow", "").0, tier("security", TicketKind::Task, "Review the booking flow", "").0);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Refactor the layout across all pages", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("marketing", TicketKind::Action, "Reply on the forum", "").0, ModelTier::Strong);
        // A few words or a link: light, checked or not; never on a release.
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix a typo in the hero", ""), (ModelTier::Light, TierReason::Small, false));
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix broken link in the footer", "").0, ModelTier::Light);
        assert!(hosted_tier("frontend", TicketKind::Code, "Fix a typo and deploy", "").0 > ModelTier::Light);
        // The PM keeps its own model.
        assert!(rule(&Work { hosted: true, ..work("pm", TicketKind::Task, "Plan the first version", "") }).is_none());
    }

    #[test]
    fn a_hosted_fix_or_a_finished_asset_runs_standard_and_deploys() {
        // A paying team's real tickets (2026-11-23/24): both ran Opus · high only for the word "deploy" or "everywhere".
        let slips = hosted_tier(
            "frontend",
            TicketKind::Code,
            "Fix three slips on the live pages",
            "1. Capitalise the intro. 2. The Season Plan reads \"$1,450\" everywhere. 3. Point the FAQ link at the Apply page. Once it lands, the site is deployed to the live address.",
        );
        assert_eq!(slips, (ModelTier::Standard, TierReason::Risk, true));
        let logo = hosted_tier("frontend", TicketKind::Code, "Put the vector logo and icons on the site", "Header, favicon and the package cards. Deploy after review.");
        assert_eq!(logo.0, ModelTier::Standard);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix the booking button on phones", "").0, ModelTier::Standard);
        // Self-hosted squads keep the table.
        assert_eq!(tier("frontend", TicketKind::Code, "Fix three slips on the live pages", "Deploy once it lands.").0, ModelTier::Deep);
        // A refactor, a foundation, another risk or a first version keeps its tier.
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix the layout by refactoring it across all pages", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Apply the new design system to the site", "Every page, before and after.").0, tier("frontend", TicketKind::Code, "Apply the new design system to the site", "Every page, before and after.").0);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix the sign-in form", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Build the booking page and deploy it", "").0, ModelTier::Deep);
        // A few words stay light.
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix a typo in the hero", "").0, ModelTier::Light);
    }

    #[test]
    fn a_hosted_small_edit_of_a_screen_runs_standard_and_polish_stays_strong() {
        // The A/B of 2026-11-28's real tickets, by their titles' kind.
        for title in [
            "Apply the picked hero: spacing rhythm, two-line lead, CTA row",
            "Composer controls misaligned and the send button wraps to a second line",
            "The Copy button says nothing when the browser refuses the clipboard",
            "Bottom button row overlaps the time pill on phones",
            "Pricing table overflows at 320px",
        ] {
            assert_eq!(hosted_tier("frontend", TicketKind::Code, title, "").0, ModelTier::Standard, "{title}");
        }
        for title in ["Polish the description panel's 'more' fade", "Refine the hero spacing", "Redesign the pricing page", "Add a pricing section"] {
            assert_eq!(hosted_tier("frontend", TicketKind::Code, title, "").0, ModelTier::Strong, "{title}");
        }
        // A fix that is polish too stays strong; a foundation or a risk keeps its tier.
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix and polish the gallery panel", "").0, ModelTier::Strong);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Fix the spacing in the sign-in form", "").0, ModelTier::Deep);
        assert_eq!(hosted_tier("frontend", TicketKind::Code, "Tweak the design system spacing scale", "").0, tier("frontend", TicketKind::Code, "Tweak the design system spacing scale", "").0);
        // Self-hosted squads keep the table.
        assert_eq!(tier("frontend", TicketKind::Code, "Pricing table overflows at 320px", "").0, tier("frontend", TicketKind::Code, "Pricing table overflows", "").0);
        // The designer never moves.
        assert_eq!(hosted_tier("designer", TicketKind::Code, "Fix the hero spacing", "").0, tier("designer", TicketKind::Code, "Fix the hero spacing", "").0);
    }

    #[test]
    fn a_hosted_lane_runs_at_its_tier_and_escalates_from_there() {
        let api = rule(&Work { hosted: true, ..work("backend", TicketKind::Code, "Add an endpoint that lists bookings by day", "") }).unwrap();
        // Its role's default (Sonnet, set by equipe) is no floor: Sonnet · medium.
        let c = choose(None, Some(&api), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!((c.model.as_deref(), c.effort.as_deref()), (Some("sonnet"), Some("medium")));
        let typo = rule(&Work { hosted: true, ..work("frontend", TicketKind::Code, "Fix a typo in the hero", "") }).unwrap();
        assert_eq!(choose(None, Some(&typo), &CLAUDE, ModelChoice::QualityFirst).model.as_deref(), Some("haiku"));
        // Raised on a measured signal: one tier up, Opus.
        let up = step_up(&c.ticket).unwrap();
        let again = choose(Some(&up), Some(&api), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(again.model.as_deref(), Some("opus"));
    }

    fn labeled_tier(hosted: bool, label: TicketLabel, role: &str, kind: TicketKind, title: &str, body: &str) -> ModelTier {
        rule(&Work { hosted, label: Some(label), ..work(role, kind, title, body) }).unwrap().tier
    }

    #[test]
    fn a_hosted_fix_chore_or_check_label_runs_standard_unless_risk_polish_or_a_new_screen() {
        use TicketLabel::{Check, Chore, Fix};
        // Routine labeled work that no title word catches: standard on a hosted squad, strong without its label.
        for (label, kind, title) in [
            (Fix, TicketKind::Code, "Handle empty rows in the CSV importer"),
            (Chore, TicketKind::Code, "Update the build scripts"),
            (Check, TicketKind::Task, "Confirm the booking emails go out"),
        ] {
            assert_eq!(labeled_tier(true, label, "engineer", kind, title, ""), ModelTier::Standard, "{title}");
            assert_eq!(hosted_tier("engineer", kind, title, "").0, ModelTier::Strong, "{title}: unlabeled keeps the table");
            assert_eq!(labeled_tier(false, label, "engineer", kind, title, ""), ModelTier::Strong, "{title}: self-hosted keeps the table");
        }
        // A fix shipped live is a step: standard; a chore or a check that releases keeps the table.
        assert_eq!(labeled_tier(true, Fix, "engineer", TicketKind::Code, "Handle empty rows in the CSV importer and deploy", ""), ModelTier::Standard);
        assert_eq!(labeled_tier(true, Chore, "engineer", TicketKind::Code, "Bump the version and deploy", ""), ModelTier::Deep);
        // Every other risk keeps the deep tier, whatever the label.
        assert_eq!(labeled_tier(true, Fix, "engineer", TicketKind::Code, "Handle the sign-in redirect", ""), ModelTier::Deep);
        assert_eq!(labeled_tier(true, Chore, "engineer", TicketKind::Code, "Rotate the webhook secret", ""), ModelTier::Deep);
        assert_eq!(labeled_tier(true, Fix, "engineer", TicketKind::Code, "Handle failed Stripe payments", ""), ModelTier::Deep);
        assert_eq!(labeled_tier(true, Check, "engineer", TicketKind::Task, "Confirm the orders migration ran", ""), ModelTier::Deep);
        // Polish, a new screen, a refactor or a foundation keeps the table; light stays light.
        assert_eq!(labeled_tier(true, Fix, "frontend", TicketKind::Code, "Polish the description panel's fade", ""), ModelTier::Strong);
        assert_eq!(labeled_tier(true, Fix, "frontend", TicketKind::Code, "Add a pricing section", ""), ModelTier::Strong);
        assert_eq!(labeled_tier(true, Chore, "engineer", TicketKind::Code, "Refactor the job queue", ""), ModelTier::Deep);
        assert_eq!(labeled_tier(true, Chore, "engineer", TicketKind::Code, "Set up the data model for bookings", ""), ModelTier::Strong);
        assert_eq!(labeled_tier(true, Fix, "frontend", TicketKind::Code, "Fix a typo in the hero", ""), ModelTier::Light);
        // Designers, reviews and actions never move for a label.
        assert_eq!(labeled_tier(true, Fix, "designer", TicketKind::Code, "New empty states", ""), ModelTier::Strong);
        assert_eq!(labeled_tier(true, Check, "security", TicketKind::Task, "Review T-5", TESTED), tier("security", TicketKind::Task, "Review T-5", TESTED).0);
        assert_eq!(labeled_tier(true, Chore, "marketing", TicketKind::Action, "Reply on the forum", ""), ModelTier::Strong);
        // On Sonnet first, and raised to Opus on a measured signal.
        let chore = rule(&Work { hosted: true, label: Some(Chore), ..work("engineer", TicketKind::Code, "Update the build scripts", "") }).unwrap();
        let c = choose(None, Some(&chore), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(c.model.as_deref(), Some("sonnet"));
        assert_eq!(choose(Some(&step_up(&c.ticket).unwrap()), Some(&chore), &CLAUDE, ModelChoice::QualityFirst).model.as_deref(), Some("opus"));
    }

    #[test]
    fn hosted_qa_of_work_that_ships_runs_standard_and_other_risk_stays_deep() {
        // A QA ticket carries its builder's ticket, and building on a hosted squad ends in the deploy tool.
        let body = "What it must do (its ticket):\nThe booking button works on phones. Once it lands, run deploy_site to put the release live.";
        let qa = rule(&Work { hosted: true, ..work("qa", TicketKind::Task, "Review T-12 \"Fix the booking button\"", body) }).unwrap();
        assert_eq!((qa.tier, qa.reason, qa.risk.as_slice()), (ModelTier::Standard, TierReason::Review, &[RiskTag::Release][..]), "the release is still read and shown");
        assert_eq!(tier("qa", TicketKind::Task, "Review T-12 \"Fix the booking button\"", body).0, ModelTier::Deep, "self-hosted squads keep the table");
        // Security, money, sign-in and data loss keep the deep tier, a release beside them or not.
        for title in ["QA the Stripe checkout and deploy", "QA the sign-in flow", "Review the secrets storage", "Verify the orders migration"] {
            assert_eq!(hosted_tier("qa", TicketKind::Task, title, body).0, ModelTier::Deep, "{title}");
        }
        assert_eq!(hosted_tier("security", TicketKind::Task, "Review T-12", body).0, tier("security", TicketKind::Task, "Review T-12", body).0, "security keeps the table");
        // On Sonnet first, and raised to Opus on a measured signal.
        let c = choose(None, Some(&qa), &CLAUDE, ModelChoice::QualityFirst);
        assert_eq!(c.model.as_deref(), Some("sonnet"));
        assert_eq!(choose(Some(&step_up(&c.ticket).unwrap()), Some(&qa), &CLAUDE, ModelChoice::QualityFirst).model.as_deref(), Some("opus"));
    }

    #[test]
    fn most_careful_puts_every_lane_on_strong_at_least() {
        let page = rule(&Work { hosted: true, ..work("backend", TicketKind::Code, "Add an endpoint that lists bookings by day", "") }).unwrap();
        let typo = rule(&Work { hosted: true, ..work("frontend", TicketKind::Code, "Fix a typo in the hero", "") }).unwrap();
        for r in [&page, &typo] {
            let c = choose(None, Some(r), &CLAUDE, ModelChoice::Best);
            assert_eq!((c.ticket.tier, c.model.as_deref()), (Some(ModelTier::Strong), Some("opus")));
        }
        let risky = rule(&Work { hosted: true, ..work("backend", TicketKind::Code, "Add sign-in with email", "") }).unwrap();
        assert_eq!(choose(None, Some(&risky), &CLAUDE, ModelChoice::Best).ticket.tier, Some(ModelTier::Deep), "never lowers a higher rule");
        let qa = rule(&Work { design_qa: true, qa_tier: Some(QaTier { tier: ModelTier::Standard, below_floor: true }), ..work("designer", TicketKind::Task, "Design QA of T-4", "") }).unwrap();
        assert_eq!(choose(None, Some(&qa), &CLAUDE, ModelChoice::Best).model.as_deref(), Some("opus"), "design QA's economy tier too");
        assert_eq!(ModelChoice::parse("best"), Some(ModelChoice::Best));
        assert_eq!(ModelChoice::parse("careful"), Some(ModelChoice::Best));
        assert_eq!(ModelChoice::parse(ModelChoice::Best.code()), Some(ModelChoice::Best));
    }
}
