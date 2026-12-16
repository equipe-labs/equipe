//! Independent review before a builder's work lands — the rules, with no
//! runtime in them (the runtime's side is `runtime::review_gate`).
//!
//! One engineer builds a change end to end; reviewers who don't write code
//! check it before it lands, each in a fresh run of its own that never saw
//! it being built:
//!
//! - **The security reviewer** reads every change that touches a server or
//!   data — validation of every write, rate limits, sign-in and ownership,
//!   secrets — and runs the project's static checks and a scan.
//! - **QA** drives the real app against the ticket's acceptance criteria
//!   (agreed when it was planned), skeptically, with pictures as evidence;
//!   where the squad has the platform, `qa_check` must pass.
//!
//! A reviewer that finds a real defect sends the work back to its builder
//! with the findings; one that passes it says what it ran and what it saw.
//! "Done" is never the builder's own word: a pass without evidence — what
//! was run, pictures of a screen it checked, a passing `qa_check` — is
//! refused ([`read`]). Reviews go at most [`ROUNDS`] rounds a change: after
//! that it goes on to the PM with what is still open, rather than round and
//! round (a reviewer asked to find problems always finds one).
//!
//! The research behind it: docs/research and the 2026-11-28 architecture
//! report — one writer per coupled change, reviewers in a fresh context,
//! done decided by tools and evidence.

use equipe_protocol::TicketKind;
use equipe_protocol::tiers::RiskTag;
use serde_json::{Value, json};

use crate::board;

/// The reviewer's tool: its verdict on the change it reviewed.
pub const REVIEW_VERDICT: &str = "review_verdict";

/// How many rounds of review a change goes through at most.
pub const ROUNDS: u32 = 2;

/// Who reviews a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reviewer {
    /// The backend and security reviewer: server and data changes.
    Security,
    /// The QA evaluator: the app driven against what it must do.
    Qa,
}

impl Reviewer {
    pub const ALL: [Reviewer; 2] = [Reviewer::Security, Reviewer::Qa];

    /// The role that reviews.
    pub fn role(self) -> &'static str {
        match self {
            Reviewer::Security => crate::roles::SECURITY,
            Reviewer::Qa => "qa",
        }
    }

    /// How it is kept.
    pub fn code(self) -> &'static str {
        self.role()
    }

    pub fn parse(code: &str) -> Option<Reviewer> {
        Self::ALL.into_iter().find(|r| r.code() == code)
    }

    /// What it is, in a few English words: for the PM and the record.
    pub fn what(self) -> &'static str {
        match self {
            Reviewer::Security => "security review",
            Reviewer::Qa => "QA",
        }
    }
}

/// Whether `path`, changed, is server or data code: an API, a worker, a
/// function, a database, its schema and migrations, sign-in, or the
/// configuration a server runs with.
pub fn server_or_data_file(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    let dirs = [
        "api/", "server/", "servers/", "backend/", "worker/", "workers/", "functions/", "netlify/functions/", "supabase/", "prisma/",
        "migrations/", "migration/", "db/", "database/", "schema/", "auth/", "middleware/", "routes/api/", "app/api/", "pages/api/",
        "src/server/", "src/api/", "src/db/", "src/lib/server/", "edge/", "lambda/",
    ];
    let segment = |d: &str| p.starts_with(d) || p.contains(&format!("/{d}"));
    let names = [
        "wrangler.toml", "wrangler.json", "wrangler.jsonc", "schema.prisma", "schema.sql", "firestore.rules", "storage.rules", "middleware.ts",
        "middleware.js", "server.js", "server.ts", "server.mjs", "worker.js", "worker.ts", "_worker.js", "hooks.server.ts", "hooks.server.js",
    ];
    dirs.iter().any(|d| segment(d))
        || names.contains(&name)
        || name.ends_with(".sql")
        || name.contains("+server.")
        || name.contains(".server.")
        || name == "route.ts"
        || name == "route.js"
        || name.starts_with("actions.")
}

/// Whether `path` is part of the product people use — anything but notes,
/// docs, tests and the repository's own housekeeping.
pub fn product_file(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    let aside = p.starts_with("docs/")
        || p.starts_with("design/")
        || p.starts_with(".github/")
        || p.starts_with(".equipe/")
        || p.contains("/__tests__/")
        || p.starts_with("test/")
        || p.starts_with("tests/")
        || p.starts_with("e2e/")
        || name.ends_with(".md")
        || name.contains(".test.")
        || name.contains(".spec.")
        || matches!(name, "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "bun.lockb" | ".gitignore" | "license");
    !aside
}

/// Whether `path` changes how a screen looks or behaves.
pub fn screen_file(path: &str) -> bool {
    [".tsx", ".jsx", ".css", ".scss", ".html", ".vue", ".svelte", ".astro", ".swift", ".kt"].iter().any(|x| path.to_ascii_lowercase().ends_with(x))
}

/// The reviews a change needs before it lands: a builder's code change, by
/// what its branch changed and the reviewers the squad has. The security
/// reviewer on anything touching a server or data; QA on anything of the
/// product people use. A squad without the reviewer goes on without it.
pub fn needed(builder_role: &str, kind: TicketKind, changed: &[String], has_reviewer: impl Fn(Reviewer) -> bool) -> Vec<Reviewer> {
    if kind != TicketKind::Code || !crate::roles::builds(builder_role) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if has_reviewer(Reviewer::Security) && changed.iter().any(|f| server_or_data_file(f)) {
        out.push(Reviewer::Security);
    }
    if has_reviewer(Reviewer::Qa) && changed.iter().any(|f| product_file(f)) {
        out.push(Reviewer::Qa);
    }
    out
}

/// What the platform's scripted flow run saw of the work: the `flows` part of a
/// `qa_check` answer (equipe-cloud `mcp/scenario.mjs`) — the change's own
/// acceptance scenarios from `e2e/scenarios.json`, run by plain code at phone
/// and desktop width on the deployed copy, with console errors, failed
/// requests and a zoom scan. `missing`: no scenario file, only the home page
/// was opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowsSeen {
    pub scenarios: u32,
    pub ran: u32,
    pub failed: u32,
    /// Failures that may be the script's (a target never appeared, a step timed out).
    pub ambiguous: u32,
    pub missing: bool,
    /// Reads the product answered with the same data when asked again without sign-in: the platform's access probe,
    /// which replays the JSON reads a signed-in scenario made, with no cookie (only on squads with the cheap builder).
    pub open: u32,
}

impl FlowsSeen {
    /// The scripts are the evidence: the change's own scenarios ran and every one passed.
    pub fn passed(&self) -> bool {
        !self.missing && self.scenarios > 0 && self.ran > 0 && self.failed == 0 && self.ambiguous == 0
    }
}

/// The scripted flow run in a `qa_check` answer (`{ ..., flows: { scenarios, ran, failed, ambiguous, missing?, open? } }`), if any.
pub fn read_flows(ok_call: bool, output: &str) -> Option<FlowsSeen> {
    if !ok_call {
        return None;
    }
    let v = answer_object(output)?;
    let f = v.get("flows").filter(|f| f.is_object())?;
    let num = |k: &str| f.get(k).and_then(Value::as_u64).map_or(0, |n| n.min(u64::from(u32::MAX)) as u32);
    // An `open` the engine cannot read counts as one: a probe that saw something is never taken for one that saw nothing.
    let open = match f.get("open") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_u64().map_or(1, |n| n.min(u64::from(u32::MAX)) as u32),
    };
    Some(FlowsSeen { scenarios: num("scenarios"), ran: num("ran"), failed: num("failed"), ambiguous: num("ambiguous"), missing: f.get("missing").and_then(Value::as_bool) == Some(true), open })
}

/// How many screen files changed make a change a new flow rather than a fix of one.
pub const NEW_FLOW_SCREENS: usize = 6;

/// Why a change still needs QA's own run on a squad whose flows are checked by
/// scripts (the platform's `qa_check` runs the change's acceptance scenarios),
/// or `None`: the scripts that passed are the evidence and QA's run is skipped.
/// QA runs for what a script cannot settle (owner's call, 2026-12-03: QA cost
/// $49 a week for 5 real defects, 4 of them found only by running the flows):
///
/// - payments, sign-in and accounts, data written or deleted on a server, a
///   migration or a secret — read from the ticket's words (English) and from
///   the changed paths, in any language;
/// - a new flow: many screens at once ([`NEW_FLOW_SCREENS`]);
/// - no scripted evidence: no scenario file, a run that failed, or a failure
///   that may be the script's (ambiguous).
pub fn qa_reason(title: &str, body: &str, changed: &[String], flows: Option<&FlowsSeen>) -> Option<&'static str> {
    use crate::tiers::risk_tags;
    use equipe_protocol::tiers::RiskTag;
    let risky = |tags: Vec<RiskTag>| tags.iter().any(|t| matches!(t, RiskTag::Auth | RiskTag::Payments | RiskTag::Migration | RiskTag::Security));
    if risky(risk_tags(&format!("{title}\n{body}"))) {
        return Some("payments, sign-in or data");
    }
    let path_risk = |p: &str| {
        let p = p.to_ascii_lowercase();
        ["pay", "checkout", "stripe", "billing", "subscription", "auth", "login", "signin", "sign-in", "session", "account", "password", "passkey"].iter().any(|w| p.contains(w))
    };
    if changed.iter().any(|f| server_or_data_file(f) || path_risk(f)) {
        return Some("server, data, payments or sign-in code changed");
    }
    if changed.iter().filter(|f| screen_file(f)).count() >= NEW_FLOW_SCREENS {
        return Some("a new flow (many screens)");
    }
    match flows {
        None => Some("no scripted run of its flows"),
        Some(f) if f.missing => Some("no acceptance scenarios (e2e/scenarios.json)"),
        Some(f) if f.ambiguous > 0 => Some("a scripted step failed in a way only a look can settle"),
        Some(f) if !f.passed() => Some("its scripted flows did not pass"),
        Some(_) => None,
    }
}

/// Whether a change's ticket says it is risky enough for QA's own run when the squad builds directly: any risk tag
/// but shipping it ([`crate::tiers::risk_tags`]: sign-in and access rules, payments, data changes, security,
/// concurrency).
pub fn risky_for_qa(title: &str, body: &str) -> bool {
    crate::tiers::risk_tags(&format!("{title}\n{body}")).iter().any(|t| *t != crate::protocol::tiers::RiskTag::Release)
}

/// The mark the platform's monitor leaves in a ticket it opened by itself (a slow site, a broken page):
/// `(equipe monitor, signal #12)` at the end of its body (equipe-cloud `platform/src/signals.js`, `ticketFor`).
pub const MONITOR_MARK: &str = "(equipe monitor, signal #";

/// Whether a ticket is work the platform's monitor opened by itself.
pub fn monitor_made(body: &str) -> bool {
    body.contains(MONITOR_MARK)
}

/// Personal or health data, as a ticket says it: what makes a change risky even where no sign-in or payment word is
/// in it (a questionnaire about someone's health, their date of birth).
fn personal_data(text: &str) -> bool {
    let t = text.to_lowercase();
    ["health", "medical", "patient", "symptom", "diagnos", "allerg", "medication", "date of birth", "birth date", "passport", "social security", "id number", "personal information", "personal details"]
        .iter()
        .any(|w| t.contains(w))
}

/// How many server or data files changed make a change large enough for the security reviewer whatever its words.
pub const LARGE_SERVER_CHANGE: usize = 8;

/// What the lean review rule reads of a change ([`lean`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct LeanAsk<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub changed: &'a [String],
    /// The squad works with the platform: its scripted flows (`qa_check`) are the QA evidence.
    pub platform: bool,
    /// What the scripted flow run saw of this change, if it ran.
    pub flows: Option<&'a FlowsSeen>,
    /// equipe raised the builder's tier already: a check kept failing, or a reviewer sent it back.
    pub escalated: bool,
    /// Its title is a tiny change: a few words, a colour, a speed tweak, a chore ([`crate::tiers::tiny_change`]).
    pub small: bool,
    /// The squad runs the cheapest builder first ([`crate::cost_levers::cheap_builder`], read when the change is handed
    /// in): risk no longer raises a builder's model there, so a server or data change is never left to the deterministic
    /// checks alone.
    pub cheap: bool,
    /// The platform's judgment of the change, where the team's switch asked for one and it could change a review
    /// ([`crate::review_judge::wanted`]); `None` elsewhere: the rule is then exactly what it was without it.
    pub judgment: Option<&'a crate::review_judge::Judgment>,
}

/// Why [`lean`] left a reviewer out, for the ticket's `reviews skipped` line. Read from the old rule alone
/// ([`risk_said`]): the cheap builder's floor only ever keeps the security review, so it never explains a skip.
pub fn skipped_why(a: &LeanAsk<'_>) -> String {
    if monitor_made(a.body) {
        return "work the monitor opened".to_owned();
    }
    if let Some(j) = a.judgment {
        return match judged_risk(a, j) {
            None if a.small => format!("a small change, {}", judged_none(j)),
            None => judged_none(j),
            Some(r) => format!("risky ({r}), and its scripted flows passed"),
        };
    }
    match risk_said(a) {
        None if a.small => "a small change".to_owned(),
        None => "not risky".to_owned(),
        // Risky work leaves QA out only on the platform with its scripted flows passed (`lean`).
        Some(r) => format!("risky ({r}), and its scripted flows passed"),
    }
}

/// What makes a change risky on any squad: the ticket's words, a large server change, checks that kept failing.
fn risk_said(a: &LeanAsk<'_>) -> Option<&'static str> {
    let text = format!("{}\n{}", a.title, a.body);
    if crate::tiers::risk_tags(&text).iter().any(|t| matches!(t, RiskTag::Auth | RiskTag::Payments | RiskTag::Migration | RiskTag::Security)) {
        return Some("payments, sign-in or accounts, a migration or a secret");
    }
    if personal_data(&text) {
        return Some("personal or health data");
    }
    if a.changed.iter().filter(|f| server_or_data_file(f)).count() >= LARGE_SERVER_CHANGE {
        return Some("a large server or data change");
    }
    if a.escalated {
        return Some("its checks kept failing");
    }
    None
}

/// What makes a change risky where the platform's judgment decides in place of the ticket's words: the facts first
/// ([`crate::review_judge::facts`]), then the judgment (no judgment: always risky, never back to the words).
fn judged_risk(a: &LeanAsk<'_>, j: &crate::review_judge::Judgment) -> Option<String> {
    crate::review_judge::facts(a).map(str::to_owned).or_else(|| j.risk())
}

fn judged_none(j: &crate::review_judge::Judgment) -> String {
    match j {
        crate::review_judge::Judgment::Judged { by, .. } => format!("judged no risk ({by})"),
        _ => "not risky".to_owned(),
    }
}

/// Why a cheap builder's change gets the security review whatever its words ([`LeanAsk::cheap`]); `None` on other
/// squads. It decides the security review only: QA's own run is decided as before.
pub fn cheap_floor(a: &LeanAsk<'_>) -> Option<&'static str> {
    // With the cheap builder, risk no longer buys a stronger builder, so what the change did decides instead of the
    // ticket's words: data the product serves to anyone, or any server or data change at all. Whether such a change
    // really touches access or money is a question of meaning, not of file names: a narrower list of "risky" paths would
    // miss an owner's list made public by an ordinary API file.
    if a.cheap {
        if a.flows.is_some_and(|f| f.open > 0) {
            return Some("data the product reads answered without sign-in");
        }
        if a.changed.iter().any(|f| server_or_data_file(f)) {
            return Some("a server or data change built without a stronger model");
        }
    }
    None
}

/// The reviews a change gets on a hosted squad that builds directly (2026-12-06, the owner's "reviews only where they
/// earn their cost"), out of those [`needed`] names:
///
/// - none for work the monitor opened by itself, whatever it changed (its own fix of a slow or broken page), or a small
///   change (a speed tweak, a line of copy): the checks decide — but a cheap builder's small change to a server or data
///   file still gets the security review;
/// - the security reviewer only for risky work ([`lean_risk`]: money, sign-in, personal or health data, a migration
///   or deletion, a large server change, or checks that kept failing; with the cheap builder, also any server or data
///   change, and data the product answers without sign-in ([`cheap_floor`]: the security review only);
/// - QA's own model run only where the deterministic scenarios could not settle it: on the platform, when its
///   scripted flows did not run or did not pass; elsewhere, for risky work.
///
/// One round, on the standard tier (`crate::tiers::rule`); a later round only for the reviewer that sent it back,
/// on its own points.
pub fn lean(who: &[Reviewer], a: &LeanAsk<'_>) -> Vec<Reviewer> {
    if monitor_made(a.body) {
        return Vec::new();
    }
    // A judgment, where there is one, decides in place of the words and the cheap builder's floor; the facts still force
    // the review, and no judgment at all is risky ([`judged_risk`]).
    let (risk, floor) = match a.judgment {
        Some(j) => (judged_risk(a, j), false),
        None => (risk_said(a).map(str::to_owned), cheap_floor(a).is_some()),
    };
    let quiet = a.small && risk.is_none();
    let scripted = a.flows.is_some_and(FlowsSeen::passed);
    who.iter()
        .copied()
        .filter(|r| match r {
            Reviewer::Security => floor || risk.is_some(),
            Reviewer::Qa if quiet => false,
            Reviewer::Qa if a.platform => !scripted,
            Reviewer::Qa => risk.is_some(),
        })
        .collect()
}

/// The reviewers a builder's change is a candidate for ([`needed`]), and on a cheap builder's squad the security
/// reviewer too when its scripted run found data the product answers without sign-in, even where no server file
/// changed (a screen reading a data store the platform serves).
pub fn candidates(builder_role: &str, kind: TicketKind, changed: &[String], cheap: bool, flows: Option<&FlowsSeen>, has_reviewer: impl Fn(Reviewer) -> bool) -> Vec<Reviewer> {
    let mut out = needed(builder_role, kind, changed, &has_reviewer);
    let open = cheap && flows.is_some_and(|f| f.open > 0);
    if open && kind == TicketKind::Code && crate::roles::builds(builder_role) && has_reviewer(Reviewer::Security) && !out.contains(&Reviewer::Security) {
        out.insert(0, Reviewer::Security);
    }
    out
}

/// What QA's run saw of the platform's `qa_check`: the last call's word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QaSeen {
    /// Every check passed (review findings may stand beside it).
    Passed,
    /// These checks failed: key and what is wrong.
    Failed(Vec<String>),
    /// It could not run: the app has no deployed copy yet, or the tool failed.
    Unavailable(String),
}

impl QaSeen {
    pub fn failed(&self) -> bool {
        matches!(self, QaSeen::Failed(_))
    }
}

/// Whether a tool the engine reports is the platform's `qa_check`.
pub fn is_qa_check(tool: &str) -> bool {
    tool == "qa_check" || tool.ends_with("__qa_check")
}

/// Whether a tool the engine reports is the platform's `deploy_site`.
pub fn is_deploy(tool: &str) -> bool {
    tool == "deploy_site" || tool.ends_with("__deploy_site")
}

/// The JSON object in a tool's answer, which may come wrapped in text.
fn answer_object(output: &str) -> Option<Value> {
    let start = output.find('{')?;
    serde_json::from_str::<Value>(output[start..].trim())
        .ok()
        .or_else(|| {
            let end = output.rfind('}').filter(|&end| end >= start)?;
            serde_json::from_str(&output[start..=end]).ok()
        })
        .filter(Value::is_object)
}

/// A checklist verdict the platform gave, `{ ok, checks: [{ key, ok, review?, detail }] }`,
/// as [`QaSeen::Passed`] only on `ok: true`, else [`QaSeen::Failed`] with its
/// failed checks — a review finding never fails it. Shared by `qa_check` and
/// the verdict bound to a `deploy_site`, so the two never read it differently.
fn checklist_verdict(qa: &Value) -> QaSeen {
    if qa.get("ok").and_then(Value::as_bool) == Some(true) {
        return QaSeen::Passed;
    }
    let failed: Vec<String> = qa
        .get("checks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(false) && c.get("review").and_then(Value::as_bool) != Some(true))
        .map(|c| {
            let key = c.get("key").and_then(Value::as_str).unwrap_or("check");
            let detail = c.get("detail").and_then(Value::as_str).unwrap_or("");
            if detail.is_empty() { key.to_owned() } else { format!("{key}: {}", detail.chars().take(160).collect::<String>()) }
        })
        .collect();
    QaSeen::Failed(if failed.is_empty() { vec!["qa_check: not ok".to_owned()] } else { failed })
}

/// What a `qa_check` answer says: `{ ok, url, checks: [{ key, ok, review?, detail }] }`.
/// A call that errored, or an answer that can't be read, is [`QaSeen::Unavailable`].
pub fn read_qa_check(ok_call: bool, output: &str) -> QaSeen {
    let Some(v) = answer_object(output).filter(|v| v.get("ok").is_some()) else {
        let first = output.lines().find(|l| !l.trim().is_empty()).unwrap_or("no answer").trim();
        return QaSeen::Unavailable(first.chars().take(200).collect());
    };
    if !ok_call {
        return QaSeen::Unavailable(v.get("error").and_then(Value::as_str).unwrap_or("the check could not run").chars().take(200).collect());
    }
    checklist_verdict(&v)
}

/// The checklist verdict a successful `deploy_site` carries for the version
/// it put up: `{ url, version_id, live_check, qa: { ok, live, url, version_id, checks } }`.
/// A pass counts only when the platform checked the live address serving
/// this build (`qa.live`): a files-only pass, or one beside a live check that
/// failed, is no evidence. A failure counts wherever it was found. `None`
/// when the answer carries no verdict (an older platform, a clean preview):
/// `qa_check` is still needed then.
pub fn read_deploy_qa(ok_call: bool, output: &str) -> Option<QaSeen> {
    if !ok_call {
        return None;
    }
    let v = answer_object(output)?;
    let qa = v.get("qa").filter(|q| q.get("ok").is_some_and(Value::is_boolean))?;
    let seen = checklist_verdict(qa);
    let live_failed = v.get("live_check").and_then(|c| c.get("ok")).and_then(Value::as_bool) == Some(false);
    let live = qa.get("live").and_then(Value::as_bool) == Some(true);
    match seen {
        QaSeen::Passed if live && !live_failed => Some(QaSeen::Passed),
        QaSeen::Passed => None,
        failed => Some(failed),
    }
}

/// Where a `deploy_site` put the build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeployTo {
    /// The live address (a product's first version always goes there).
    Live,
    /// The product's private preview (`preview: true`): never live, so it
    /// carries no passing verdict ([`read_deploy_qa`]), and a plain
    /// `qa_check` checks the live copy, which lacks this change.
    Preview,
}

/// Where a successful `deploy_site` answer says the build went: a preview
/// only when it says `preview: true` and wasn't put live as a first version.
pub fn deploy_to(output: &str) -> DeployTo {
    let preview = answer_object(output).is_some_and(|v| v.get("preview").and_then(Value::as_bool) == Some(true) && v.get("first_public").is_none());
    if preview { DeployTo::Preview } else { DeployTo::Live }
}

/// What the review gate reads in a member's finished platform call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateSeen {
    /// A `deploy_site` that went up, where it went, and the checklist verdict
    /// it carries for its version ([`read_deploy_qa`]), if any.
    Deployed(DeployTo, Option<QaSeen>),
    /// A `qa_check`'s word ([`read_qa_check`]).
    Checked(QaSeen),
    /// The scripted flow run a passing or failing `qa_check` carried ([`read_flows`]).
    Flows(FlowsSeen),
    /// A product's first version went live at this address, its checklist passed on the live copy ([`first_live`]).
    FirstLive(String),
}

/// What a finished call tells the review gate, read from its whole answer —
/// never the screens' cut copy, whose tail of a long pretty-printed answer
/// starts inside it and parses as nothing. `None`: not the gate's (another
/// tool, or a deploy that failed and changed nothing).
pub fn gate_seen(tool: &str, ok_call: bool, output: &str) -> Option<GateSeen> {
    if is_deploy(tool) {
        return ok_call.then(|| GateSeen::Deployed(deploy_to(output), read_deploy_qa(ok_call, output)));
    }
    is_qa_check(tool).then(|| GateSeen::Checked(read_qa_check(ok_call, output)))
}

/// A `deploy_site` that put a product's first version live (`first_public`), its checklist passed on the live copy:
/// where it is. The person can hear it is live while its builder goes on finishing; `None` for anything else.
pub fn first_live(tool: &str, ok_call: bool, output: &str) -> Option<GateSeen> {
    if !is_deploy(tool) || !ok_call {
        return None;
    }
    let v = answer_object(output)?;
    v.get("first_public")?;
    let url = v.get("url").and_then(Value::as_str).filter(|u| u.starts_with("https://"))?;
    (read_deploy_qa(ok_call, output) == Some(QaSeen::Passed)).then(|| GateSeen::FirstLive(url.to_owned()))
}

/// The scripted flow run a finished `qa_check` carried, for the review gate
/// beside its verdict ([`gate_seen`]); `None` for any other call or an answer without one.
pub fn flows_seen(tool: &str, ok_call: bool, output: &str) -> Option<GateSeen> {
    is_qa_check(tool).then(|| read_flows(ok_call, output)).flatten().map(GateSeen::Flows)
}

/// Why a builder's hand-in can't go in yet for want of evidence: it put the
/// app on the platform in this work (`deployed`: where its last deploy went),
/// and the platform's checklist hasn't passed on it since. After a preview,
/// it says to check the preview: a plain `qa_check` checks the live copy.
/// `None`: nothing holds it.
pub fn hand_in_refused(deployed: Option<DeployTo>, qa: Option<&QaSeen>) -> Option<String> {
    let to = deployed?;
    match (qa, to) {
        (Some(QaSeen::Passed) | Some(QaSeen::Unavailable(_)), _) => None,
        (Some(QaSeen::Failed(failed)), DeployTo::Live) => Some(format!(
            "Not handed in: the app's last `qa_check` failed — {}. Fix each, deploy again and run `qa_check` again; the work is \
done only when it passes.",
            failed.join("; ")
        )),
        (Some(QaSeen::Failed(failed)), DeployTo::Preview) => Some(format!(
            "Not handed in: the app's last `qa_check` failed — {}. Fix each, deploy the preview again and run `qa_check` with \
`where: \"preview\"` again; the work is done only when it passes.",
            failed.join("; ")
        )),
        (None, DeployTo::Live) => Some(
            "Not handed in: you deployed this work, and \"done\" needs evidence from the deployed copy. Run `qa_check` on the app \
(with `rename_to`/`rename_from` when this renames it), fix what fails, then hand in again."
                .to_owned(),
        ),
        (None, DeployTo::Preview) => Some(
            "Not handed in: you deployed this work to its preview, and \"done\" needs evidence from that copy; a preview deploy \
carries no passing checklist. Run `qa_check` on the app with `where: \"preview\"` (a plain `qa_check` checks the live copy, \
which doesn't have this change; add `rename_to`/`rename_from` when this renames it), fix what fails, then hand in again."
                .to_owned(),
        ),
    }
}

/// The reviewer's `review_verdict`, as an MCP tool definition.
pub fn verdict_tool() -> Value {
    json!({
        "name": REVIEW_VERDICT,
        "description": "Finish the review you are on: your verdict on the change, with your evidence. `pass` only when every \
acceptance criterion and check you ran held; `changes` when you found a real defect — it goes back to its engineer with your \
findings. You never fix it yourself. Findings are the defects only, the worst first, each with where it is, how to reproduce \
it and the fix in a sentence; leave style preferences out. `ran` lists what you actually ran or did — commands, checks, the \
flows you clicked through — and a QA pass of a change people see carries your own pictures of it in `images`.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "verdict": { "type": "string", "enum": ["pass", "changes"] },
                "findings": { "type": "string", "description": "The defects found, worst first; for a pass, a line or two on what holds." },
                "ran": { "type": "array", "items": { "type": "string" }, "description": "What you ran or did, one item each: `npm run lint` passed, `semgrep --config auto` 0 findings, booking flow at 390px, …" },
                "criteria": { "type": "array", "items": { "type": "string" }, "description": "QA: each acceptance criterion with pass or fail and what you saw." },
                "images": { "type": "array", "items": { "type": "string" }, "description": "Pictures you took of what you checked: paths in your folder." },
                "qa_check_unavailable": { "type": "string", "description": "QA: only when the platform's `qa_check` isn't among your tools or errors before it checks anything — what happened, in a line. The criteria you checked yourself still decide." },
                "after_landing": { "type": "array", "items": { "type": "string" }, "description": "QA: each criterion that can only hold once the change is live (put it live, check it on the live site), which you checked as far as your copy allows. Never a reason to send it back: equipe puts it live after it lands and checks the live address." },
            },
            "required": ["verdict", "findings", "ran"],
        },
    })
}

/// A reviewer's verdict, read and judged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub passed: bool,
    /// The findings, then what it ran and the criteria it checked.
    pub findings: String,
    /// QA: the criteria that can only hold once the change is live, left to the deploy after landing ([`after_landing`]).
    pub after_landing: Vec<String>,
}

/// What a `review_verdict` call says, refused when its evidence is missing:
/// a verdict and findings, what was run; for QA's pass of a change people
/// see, pictures of its own; where the squad has the platform, a `qa_check`
/// that passed (or could not run) in QA's run.
pub fn read(args: &Value, reviewer: Reviewer, own_pictures: usize, screens: bool, platform: bool, qa: Option<&QaSeen>, after_landing: bool) -> Result<Verdict, String> {
    let verdict = board::arg_str(args, "verdict").map(|v| v.trim().to_ascii_lowercase());
    let passed = match verdict.as_deref() {
        Some("pass" | "passed") => true,
        Some("changes" | "changes_requested" | "fail" | "failed") => false,
        _ => return Err("Give `verdict`: `pass` or `changes`.".into()),
    };
    let findings = board::arg_str(args, "findings").map(str::trim).filter(|f| !f.is_empty()).ok_or("Give `findings`: the defects found, worst first (for a pass, a line on what holds).")?;
    let ran: Vec<String> = board::arg_strs(args, "ran").into_iter().map(|r| r.trim().to_owned()).filter(|r| !r.is_empty()).collect();
    if ran.is_empty() {
        return Err("Give `ran`: what you actually ran or did — the commands and checks with their result, the flows you clicked through. A verdict without it is only a claim.".into());
    }
    let criteria: Vec<String> = board::arg_strs(args, "criteria").into_iter().map(|c| c.trim().to_owned()).filter(|c| !c.is_empty()).collect();
    let later = if after_landing && reviewer == Reviewer::Qa { read_after_landing(args)? } else { Vec::new() };
    // A check tool that is down is said so, never a deadlock: the review's own criteria and pictures still decide.
    let down = board::arg_str(args, "qa_check_unavailable").map(str::trim).filter(|w| !w.is_empty()).map(|w| QaSeen::Unavailable(w.chars().take(200).collect()));
    let qa = qa.or(down.as_ref());
    if passed && reviewer == Reviewer::Qa {
        if criteria.is_empty() {
            return Err("A QA pass names each acceptance criterion with pass or fail and what you saw, in `criteria`.".into());
        }
        if screens && own_pictures == 0 {
            return Err("A QA pass of a change people see carries your own pictures of it, in `images`: take them as you click through, then finish again.".into());
        }
        if platform {
            match qa {
                Some(QaSeen::Failed(failed)) => {
                    return Err(format!("Not a pass: `qa_check` failed in your run — {}. Send it back with `changes` and these as findings.", failed.join("; ")));
                }
                None => {
                    return Err("Run `qa_check` on the app first (with `rename_to`/`rename_from` when the work renames it): a pass needs it to pass. \
If it isn't among your tools or errors before checking anything, say what happened in `qa_check_unavailable` and finish again."
                        .into());
                }
                Some(QaSeen::Passed | QaSeen::Unavailable(_)) => {}
            }
        }
    }
    let mut text = findings.to_owned();
    text.push_str(&format!("\n\nRan: {}", ran.join("; ")));
    if !criteria.is_empty() {
        text.push_str(&format!("\nCriteria: {}", criteria.join("; ")));
    }
    if let Some(QaSeen::Unavailable(why)) = qa.filter(|_| reviewer == Reviewer::Qa && platform) {
        text.push_str(&format!("\nqa_check couldn't run: {why}"));
    }
    if !later.is_empty() {
        text.push_str(&format!("\nAfter landing (checked once it is live): {}", later.join("; ")));
    }
    Ok(Verdict { passed, findings: text, after_landing: later })
}

/// The criteria a QA verdict leaves for after landing (`after_landing`): each must read as one about going
/// live (`crate::flow::is_live_step`, the same words that keep a checklist item open until the deploy after
/// landing ticks it). Anything else is checked on the reviewer's copy, never deferred: only "is it live" waits.
fn read_after_landing(args: &Value) -> Result<Vec<String>, String> {
    let later: Vec<String> = board::arg_strs(args, "after_landing").into_iter().map(|c| c.trim().chars().take(300).collect::<String>()).filter(|c| !c.is_empty()).collect();
    if let Some(not_live) = later.iter().find(|c| !crate::flow::is_live_step(c)) {
        return Err(format!(
            "`after_landing` is only for criteria about the change being live (put live, checked on the live site). \"{not_live}\" can be \
checked on your own copy or the preview: check it there and give it in `criteria` with pass or fail."
        ));
    }
    Ok(later)
}

/// The ticket event that keeps what QA left for after landing on the change's record.
pub const AFTER_LANDING_EVENT: &str = "after landing";

/// The switch for QA leaving go-live criteria to after landing ([`after_landing`]): `1` or `0`.
pub const AFTER_LANDING_ENV: &str = "EQUIPE_QA_AFTER_LANDING";
/// The same switch for one team, in the team machine's home folder (`1` or `0`); it wins over the environment.
pub const AFTER_LANDING_FILE: &str = ".equipe-qa-after-landing";

/// Whether QA checks a change on the copy that has it (its own copy, the preview) and leaves the criteria that
/// can only hold once it is live to after landing, instead of failing the change because it isn't live yet. A
/// change under review is never live: it lands only after its reviews pass, and the deploy after landing puts it
/// live and checks the live address serves that build (`crate::go_live`; equipe-cloud `mcp/deploy-main.mjs`).
/// Before this, QA was told to check "the deployed copy" a ticket named and ran `qa_check` on the live copy,
/// which still runs main: every round failed, on a stronger model, until the work stopped on its cost (a paying
/// team, 2026-12-16). On unless said off: the team's own file, else the fleet's environment.
pub fn after_landing() -> bool {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    switch_on(home.and_then(|h| std::fs::read_to_string(h.join(AFTER_LANDING_FILE)).ok()).as_deref(), std::env::var(AFTER_LANDING_ENV).ok().as_deref())
}

/// A switch that is on unless its file, else its environment, says off.
fn switch_on(file: Option<&str>, env: Option<&str>) -> bool {
    let off = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no");
    match file.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => !off(v),
        None => !env.is_some_and(off),
    }
}

/// What the reviewer is given to do: the change, where it is, what it must
/// do, and how to finish — in English, for the member.
/// The change a review is of: its ticket, who built it, and where its work is.
pub struct Change<'a> {
    pub ticket: crate::protocol::TicketId,
    pub title: &'a str,
    pub body: &'a str,
    pub builder: &'a str,
    pub worktree: Option<&'a str>,
    pub branch: Option<&'a str>,
}

pub fn brief(reviewer: Reviewer, change: &Change<'_>, round: u32, platform: bool, after_landing: bool) -> String {
    let Change { ticket, title, body, builder, worktree, branch } = *change;
    let place = match (worktree, branch) {
        (Some(w), Some(b)) => format!("Its work is on branch `{b}`, checked out at `{w}`: read the diff there (`git -C {w} diff main...HEAD`) and the code around it."),
        (Some(w), None) => format!("Its work is checked out at `{w}`: read the diff there (`git -C {w} diff main...HEAD`)."),
        (None, Some(b)) => format!("Its work is on branch `{b}` of the project: read its diff against main."),
        (None, None) => "Read its diff against main in the project.".to_owned(),
    };
    let again = if round > 1 { format!(" This is round {round}: its engineer fixed what the last review found — check those first, then the rest.") } else { String::new() };
    let how = match reviewer {
        Reviewer::Security => "Review it as the squad's backend and security reviewer, from scratch — not from its engineer's account of it. Check \
every write the change accepts is validated on the server (lengths, formats, ranges, dates that may not be in the past), writes are \
rate-limited, sign-in and ownership are checked where they are needed, no visitor can read or change another's data, secrets stay in \
the server's environment, and errors leak nothing. Run the project's own linters and type check, and a security scan where one is \
installed (`semgrep --config auto`, `npm audit --omit=dev`); read their findings."
            .to_owned(),
        Reviewer::Qa => {
            let qa_check = if platform && after_landing {
                " Run the platform's `qa_check` on a copy that has this change: `where: \"preview\"` and `dir` your own copy of \
the change (with `rename_to`/`rename_from` when the work renames it), and carry its result: a failed check is a failure. Never run \
it on the live copy for this change: the live copy runs main, which won't have this change until it lands, so a check there finds \
the old version, not a defect. When it answers that there is no preview, say so in `qa_check_unavailable`: your own checks and \
pictures decide. Drive the flows with the platform's `qa_flow` (on the preview when it has one, else the build from your copy): \
write each criterion as a scenario (its steps and what must then be true) and run them in one call — it runs each at phone and \
desktop width and answers with the failed step, console errors, failed requests and pictures — instead of one browser call per \
click; fix a script that is wrong and run it again. Use the browser tools only for what a script cannot judge."
            } else if platform {
                " Run the platform's `qa_check` on the app (with `rename_to`/`rename_from` when the work renames it) and carry its \
result: a failed check is a failure. Drive the flows with the platform's `qa_flow`: write each criterion as a scenario (its \
steps and what must then be true) and run them in one call — it runs each at phone and desktop width and answers with the \
failed step, console errors, failed requests and pictures — instead of one browser call per click; fix a script that is \
wrong and run it again. Use the browser tools only for what a script cannot judge."
            } else {
                ""
            };
            let later = if after_landing {
                "\n\nThis change is not live, and can't be: it lands only after your pass, then equipe puts it live and checks that \
the live address serves it. So a criterion that can only hold once it is live (\"put it live\", \"check it on the live site\" or \
\"on the deployed copy\") is not one you pass or fail: check what it asks for on your copy or the preview, and list the criterion \
in `after_landing`. Never send the work back because it isn't live yet; send it back only for what is wrong in the change itself."
            } else {
                ""
            };
            format!(
                "Evaluate it as the squad's QA, skeptically: drive the real app in a browser — its preview link in the hand-in, or \
the build run from its worktree — and check each acceptance criterion below one by one, with good, empty, too long and wrong input, at \
phone and desktop width. Each is pass or fail with what you saw and a picture; one you couldn't run is said so, never passed.{qa_check}{later}"
            )
        }
    };
    format!(
        "Review T-{ticket} \"{title}\", which {builder} built and handed in.{again} {place}\n\n{how}\n\nYou don't change any file. Finish \
with `{REVIEW_VERDICT}`: `pass` with what you ran, or `changes` with the defects — only real ones against what the work must do, \
worst first, each with where and how to fix it; no style preferences. Its engineer fixes them.\n\nWhat it must do (its ticket):\n{body}"
    )
}

/// Where a review's own copy of the change it checks is made: beside the
/// squad's journal, one per review ticket. The reviewer builds, tests and
/// runs the product there; a change to the copy never reaches the product.
/// It goes once its review is over (`crate::disk::clear_review_copy`).
pub fn copy_dir(squad_dir: &std::path::Path, review: crate::protocol::TicketId) -> std::path::PathBuf {
    squad_dir.join(COPIES).join(format!("T-{review}"))
}

/// The folder in a squad's folder that holds its reviews' copies ([`copy_dir`]).
pub const COPIES: &str = "review-copies";

/// What a reviewer is never let do, whatever the mode: publish or roll back
/// the product, push, or touch the squad's secrets. Read-only means it
/// can't change the product; it still verifies — runs tests, builds, the
/// browser and `qa_check`, fetches the product's pages, and writes its
/// copy, its notes and its pictures.
pub fn reviewer_blocked(engine_server: &str) -> Vec<String> {
    let platform = |t: &str| format!("mcp__{}__{t}", crate::build_ahead::PLATFORM_SERVER);
    // Its own list, not `stops::GOES_LIVE`: `deploy_main` there isn't one a reviewer's turn names yet.
    let mut out: Vec<String> = ["deploy_site", "promote_version", "rollback_site"].iter().map(|t| platform(t)).collect();
    out.extend(["Bash(git push:*)", "Bash(git commit:*)"].map(str::to_owned));
    out.extend([crate::squad_secrets::SAVE, crate::squad_secrets::USE, crate::squad_secrets::WRITE, crate::secrets::ASK_SECRET].map(|t| format!("mcp__{engine_server}__{t}")));
    out
}

/// What a reviewer may do without asking: fetch the product's own pages —
/// its preview and live addresses on the platform, and a local build.
pub const REVIEWER_FETCH: [&str; 5] = ["WebFetch(domain:equipe.page)", "WebFetch(domain:*.equipe.page)", "WebFetch(domain:*.workers.dev)", "WebFetch(domain:localhost)", "WebFetch(domain:127.0.0.1)"];

/// The note its builder reads when a review sends the work back.
pub fn sent_back_note(reviewer: Reviewer, by: &str, findings: &str) -> String {
    format!("Sent back by {by}'s {}: fix each finding, then hand in again.\n{findings}", reviewer.what())
}

#[cfg(test)]
mod tests {

    #[test]
    fn building_directly_qa_runs_only_for_risky_changes() {
        assert!(!risky_for_qa("Heading says Find your class, orange Book button", "Change the heading and the button colour, then deploy."));
        assert!(risky_for_qa("Bookings never show in the owner's list", "People book but the booking never shows up in my list of bookings."));
        assert!(risky_for_qa("Take payments with Stripe", ""));
        assert!(!risky_for_qa("Add a FAQ section", "Deploy it live when done."), "a release alone isn't a risk for QA");
    }
    use super::*;

    #[test]
    fn building_directly_a_model_review_runs_only_where_it_earns_its_cost() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        let both = [Reviewer::Security, Reviewer::Qa];
        let passed = FlowsSeen { scenarios: 3, ran: 6, ..FlowsSeen::default() };
        let server = s(&["functions/api/bookings.ts", "src/pages/book.tsx"]);
        let ask = |title: &'static str, body: &'static str, changed: &'static [String], flows: Option<&'static FlowsSeen>| LeanAsk { title, body, changed, platform: true, flows, escalated: false, small: crate::tiers::tiny_change(title), cheap: false, judgment: None };
        let server: &'static [String] = Box::leak(server.into_boxed_slice());
        let passed: &'static FlowsSeen = Box::leak(Box::new(passed));
        // A plain booking page whose scripts passed: no model review at all.
        assert!(lean(&both, &ask("Build the booking page", "A form that saves bookings.", server, Some(passed))).is_empty());
        // Money, sign-in, health data: the security review, once; QA's own run only without passing scripts.
        assert_eq!(lean(&both, &ask("Take deposits with Stripe and refund cancellations", "", server, Some(passed))), [Reviewer::Security]);
        assert_eq!(lean(&both, &ask("Add sign-in so clients see their bookings", "", server, None)), [Reviewer::Security, Reviewer::Qa]);
        assert_eq!(lean(&both, &ask("Health questionnaire before the first session", "Clients answer questions about their health.", server, Some(passed))), [Reviewer::Security]);
        // A risky product's first version (igeon): the security review stays.
        assert_eq!(lean(&both, &ask("Build the first version", "Booking, a health questionnaire, sign-in and credits.", server, Some(passed))), [Reviewer::Security]);
        // A speed fix the monitor opened, or a small change: none, whatever the files.
        let monitor = "Make the home page load faster.\n\nWhat the monitor saw on \"site\": {}\n\n(equipe monitor, signal #41)";
        assert!(lean(&both, &ask("Speed up the home page", monitor, server, None)).is_empty());
        assert!(lean(&both, &ask("Change the button colour", "", server, None)).is_empty());
        assert!(lean(&both, &ask("Make the home page load faster", "", server, None)).is_empty());
        assert!(!lean(&both, &ask("Add a colour picker to the editor", "", server, None)).is_empty(), "new behaviour isn't tiny");
        // A small change that touches money keeps its review.
        assert_eq!(lean(&both, &ask("Small fix to the refund button", "", server, Some(passed))), [Reviewer::Security]);
        // Scripts that did not run or did not pass: QA's own run.
        let failed: &'static FlowsSeen = Box::leak(Box::new(FlowsSeen { scenarios: 2, ran: 2, failed: 1, ..FlowsSeen::default() }));
        assert_eq!(lean(&both, &ask("Build the booking page", "", server, Some(failed))), [Reviewer::Qa]);
        // Checks that kept failing (the ticket was raised): the security review joins.
        let raised = LeanAsk { escalated: true, ..ask("Build the booking page", "", server, Some(passed)) };
        assert_eq!(lean(&both, &raised), [Reviewer::Security]);
        // Off the platform there are no scripts: QA for risky work only.
        let off = LeanAsk { platform: false, ..ask("Take payments with Stripe", "", server, None) };
        assert_eq!(lean(&both, &off), [Reviewer::Security, Reviewer::Qa]);
        assert!(lean(&both, &LeanAsk { platform: false, ..ask("Add a FAQ section", "", server, None) }).is_empty());
        // A large server change is risky whatever its words.
        let many: &'static [String] = Box::leak((0..LARGE_SERVER_CHANGE).map(|i| format!("functions/api/f{i}.ts")).collect::<Vec<_>>().into_boxed_slice());
        assert_eq!(lean(&both, &ask("Build the admin tools", "", many, Some(passed))), [Reviewer::Security]);
    }

    /// `lean` as it was before the cheap builder's floor (v0.103.256), kept to prove the floor changes nothing on a
    /// squad without the cheap builder and only ever adds a review on one with it.
    fn lean_before(who: &[Reviewer], a: &LeanAsk<'_>) -> Vec<Reviewer> {
        let text = format!("{}\n{}", a.title, a.body);
        let risk = crate::tiers::risk_tags(&text).iter().any(|t| matches!(t, RiskTag::Auth | RiskTag::Payments | RiskTag::Migration | RiskTag::Security))
            || personal_data(&text)
            || a.changed.iter().filter(|f| server_or_data_file(f)).count() >= LARGE_SERVER_CHANGE
            || a.escalated;
        if monitor_made(a.body) || (a.small && !risk) {
            return Vec::new();
        }
        let scripted = a.flows.is_some_and(FlowsSeen::passed);
        who.iter()
            .copied()
            .filter(|r| match r {
                Reviewer::Security => risk,
                Reviewer::Qa if a.platform => !scripted,
                Reviewer::Qa => risk,
            })
            .collect()
    }

    /// Every combination of words, files, scripted runs and squad, with and without the cheap builder.
    fn lean_grid(mut each: impl FnMut(&[Reviewer], &LeanAsk<'_>)) {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        let monitor = "Make the home page load faster.\n\n(equipe monitor, signal #41)";
        let words: [(&str, &str); 8] = [
            ("Build the booking page", "A form that saves bookings."),
            ("Take deposits with Stripe", ""),
            ("Two people can book the last seat at once", "Fix the race condition when they do."),
            ("Change the button colour", ""),
            ("Health questionnaire before the first session", "Clients answer questions about their health."),
            ("Speed up the home page", monitor),
            ("Bookings never show in my list", "People book but the booking never shows up in my list of bookings."),
            ("예약이 내 목록에 안 보여요", "손님이 예약해도 목록에 안 나와요."),
        ];
        let many: Vec<String> = (0..LARGE_SERVER_CHANGE).map(|i| format!("functions/api/f{i}.ts")).collect();
        let files = [s(&[]), s(&["src/pages/book.tsx"]), s(&["functions/api/bookings.ts", "src/pages/book.tsx"]), s(&["docs/notes.md"]), many];
        let flows = [
            None,
            Some(FlowsSeen { scenarios: 2, ran: 4, ..FlowsSeen::default() }),
            Some(FlowsSeen { scenarios: 2, ran: 4, failed: 1, ..FlowsSeen::default() }),
            Some(FlowsSeen { missing: true, ..FlowsSeen::default() }),
            Some(FlowsSeen { scenarios: 2, ran: 4, open: 1, ..FlowsSeen::default() }),
            Some(FlowsSeen { scenarios: 2, ran: 4, failed: 1, open: 2, ..FlowsSeen::default() }),
        ];
        let squads: [&[Reviewer]; 4] = [&[Reviewer::Security, Reviewer::Qa], &[Reviewer::Security], &[Reviewer::Qa], &[]];
        for (title, body) in words {
            for changed in &files {
                for flow in &flows {
                    for who in squads {
                        for (platform, escalated, cheap) in (0..8).map(|b| (b & 1 == 1, b & 2 == 2, b & 4 == 4)) {
                            let ask = LeanAsk { title, body, changed, platform, flows: flow.as_ref(), escalated, small: crate::tiers::tiny_change(title), cheap, judgment: None };
                            each(who, &ask);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn without_the_cheap_builder_the_reviews_are_what_they_were() {
        let mut n = 0;
        lean_grid(|who, a| {
            if !a.cheap {
                assert_eq!(lean(who, a), lean_before(who, a), "{:?} / {:?} / {:?}", a.title, a.changed, a.flows);
                n += 1;
            }
        });
        assert!(n > 1000, "the grid covers {n} cases");
    }

    #[test]
    fn the_cheap_builder_only_ever_adds_the_security_review() {
        lean_grid(|who, a| {
            let before = lean_before(who, a);
            let now = lean(who, a);
            assert!(before.iter().all(|r| now.contains(r)), "{:?} lost a review: {before:?} -> {now:?}", a.title);
            // QA's own run is decided exactly as before, with or without the switch.
            assert_eq!(now.contains(&Reviewer::Qa), before.contains(&Reviewer::Qa), "{:?} / {:?} / {:?}: QA changed", a.title, a.changed, a.flows);
        });
    }

    #[test]
    fn only_a_judgment_ever_takes_a_review_away_and_the_facts_still_force_it() {
        use crate::review_judge::{Judgment, facts, wanted};
        let judged = |risk: &[&str], personal: bool| Judgment::Judged { risk: risk.iter().map(|t| (*t).to_owned()).collect(), personal, broad: false, by: "fixture fixture rj-v1".into() };
        let all = [
            Judgment::Unjudged("timeout".into()),
            Judgment::Unjudged("lost on restart".into()),
            Judgment::Blocked("off".into()),
            judged(&[], false),
            judged(&["release"], false),
            judged(&["auth"], false),
            judged(&["concurrency"], false),
            judged(&[], true),
        ];
        let mut cases = 0;
        lean_grid(|who, a| {
            let off = lean(who, a);
            let security = who.contains(&Reviewer::Security) && !monitor_made(a.body);
            for j in &all {
                let on = lean(who, &LeanAsk { judgment: Some(j), ..*a });
                cases += 1;
                let what = format!("{:?} / {:?} / {:?} / {j:?}", a.title, a.changed, a.flows);
                match j {
                    // No judgment: never fewer reviews than without asking, and always the security review.
                    Judgment::Unjudged(_) | Judgment::Blocked(_) => {
                        assert!(off.iter().all(|r| on.contains(r)), "{what}: {off:?} -> {on:?}");
                        assert_eq!(on.contains(&Reviewer::Security), security, "{what}");
                    }
                    Judgment::Judged { .. } => {
                        let risky = j.risk().is_some() || facts(a).is_some();
                        assert_eq!(on.contains(&Reviewer::Security), security && risky, "{what}");
                    }
                }
                let why = skipped_why(&LeanAsk { judgment: Some(j), ..*a });
                if who.iter().any(|r| !on.contains(r)) && why.ends_with("its scripted flows passed") {
                    assert!(a.platform && a.flows.is_some_and(FlowsSeen::passed), "{what}: {why}");
                }
            }
            // Asked for only where it could change a review: never where a fact or the monitor decides already.
            if wanted(who, a) {
                assert!(who.contains(&Reviewer::Security) && facts(a).is_none() && !monitor_made(a.body));
            }
        });
        assert!(cases > 10_000, "{cases}");
        // A judgment with no risk leaves the security review out, said as such.
        let changed = ["functions/api/bookings.ts".to_owned()];
        let none = judged(&[], false);
        let a = LeanAsk { title: "Two people can book the last seat at once", body: "", changed: &changed, platform: true, flows: None, escalated: false, small: false, cheap: true, judgment: Some(&none) };
        assert_eq!(lean(&[Reviewer::Security, Reviewer::Qa], &a), [Reviewer::Qa]);
        assert_eq!(skipped_why(&a), "judged no risk (fixture fixture rj-v1)");
        let race = judged(&["concurrency"], false);
        assert_eq!(lean(&[Reviewer::Security], &LeanAsk { judgment: Some(&race), title: "Make booking faster", ..a }), [Reviewer::Security], "the race the words missed");
    }

    #[test]
    fn a_skipped_review_is_told_by_what_actually_left_it_out() {
        lean_grid(|who, a| {
            if who.iter().all(|r| lean(who, a).contains(r)) {
                return;
            }
            let why = skipped_why(a);
            // The ticket never says the scripts passed when they did not run, failed, or were not on the platform.
            if why.ends_with("its scripted flows passed") {
                assert!(a.platform && a.flows.is_some_and(FlowsSeen::passed), "{:?} / {:?} / {:?}: {why}", a.title, a.changed, a.flows);
            }
            // The switch changes no line: what was left out is decided by the old rule.
            assert_eq!(why, skipped_why(&LeanAsk { cheap: !a.cheap, ..*a }), "{:?}", a.title);
        });
        // The cheap builder keeps the security review on a small server change it built; QA is left out as before,
        // because the change is small, not because any script passed.
        let changed = ["functions/api/bookings.ts".to_owned()];
        let a = LeanAsk { title: "Change the button colour", body: "", changed: &changed, platform: true, flows: None, escalated: false, small: true, cheap: true, judgment: None };
        assert_eq!(lean(&[Reviewer::Security, Reviewer::Qa], &a), vec![Reviewer::Security]);
        assert_eq!(skipped_why(&a), "a small change");
    }

    #[test]
    fn the_candidates_are_needed_s_and_only_grow_with_the_cheap_builder() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        let files = [s(&[]), s(&["src/App.tsx"]), s(&["functions/api/bookings.ts"]), s(&["docs/notes.md"])];
        let flows = [None, Some(FlowsSeen { scenarios: 1, ran: 2, ..FlowsSeen::default() }), Some(FlowsSeen { scenarios: 1, ran: 2, open: 1, ..FlowsSeen::default() })];
        let squads: [&[Reviewer]; 4] = [&[Reviewer::Security, Reviewer::Qa], &[Reviewer::Security], &[Reviewer::Qa], &[]];
        for changed in &files {
            for flow in &flows {
                for squad in squads {
                    for (role, kind) in [("engineer", TicketKind::Code), ("engineer", TicketKind::Task), ("designer", TicketKind::Code), ("pm", TicketKind::Code)] {
                        let has = |r: Reviewer| squad.contains(&r);
                        let base = needed(role, kind, changed, has);
                        assert_eq!(candidates(role, kind, changed, false, flow.as_ref(), has), base, "off: exactly needed");
                        let cheap = candidates(role, kind, changed, true, flow.as_ref(), has);
                        assert!(base.iter().all(|r| cheap.contains(r)));
                        let added: Vec<_> = cheap.iter().filter(|r| !base.contains(r)).collect();
                        let may = flow.is_some_and(|f| f.open > 0) && kind == TicketKind::Code && crate::roles::builds(role) && squad.contains(&Reviewer::Security);
                        assert!(added.is_empty() || (may && added == [&Reviewer::Security]), "{role} {kind:?} {changed:?} {flow:?} {squad:?}: {added:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_cheap_builder_never_leaves_a_server_change_to_the_checks_alone() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        let both = [Reviewer::Security, Reviewer::Qa];
        let passed = FlowsSeen { scenarios: 2, ran: 4, ..FlowsSeen::default() };
        let server = s(&["functions/api/bookings.ts", "src/pages/book.tsx"]);
        let ask = |title: &'static str, changed: &'static [String], cheap: bool| LeanAsk { title, body: "", changed, platform: true, flows: None, escalated: false, small: crate::tiers::tiny_change(title), cheap, judgment: None };
        let server: &'static [String] = Box::leak(server.into_boxed_slice());
        let race = "Two people can book the last seat at once: fix the race condition";
        // Concurrency alone was no reason for a security review: a cheap builder's change went out unreviewed.
        assert_eq!(crate::tiers::risk_tags(race), [RiskTag::Concurrency]);
        assert!(!lean(&both, &LeanAsk { flows: Some(&passed), ..ask(race, server, false) }).contains(&Reviewer::Security));
        assert_eq!(lean(&both, &LeanAsk { flows: Some(&passed), ..ask(race, server, true) }), [Reviewer::Security]);
        // Whatever the words say, in any language: the change touched the server.
        assert_eq!(lean(&both, &LeanAsk { flows: Some(&passed), ..ask("예약이 내 목록에 안 보여요", server, true) }), [Reviewer::Security]);
        // A title that sounds tiny does not outweigh a server change.
        assert_eq!(lean(&both, &LeanAsk { flows: Some(&passed), ..ask("Change the button colour", server, true) }), [Reviewer::Security]);
        // A screen-only change with nothing read open has nothing for the security reviewer, cheap or not (`needed`
        // never names it, and neither do the candidates without `open`).
        let screens: &'static [String] = Box::leak(s(&["src/pages/book.tsx"]).into_boxed_slice());
        assert!(lean(&[Reviewer::Qa], &LeanAsk { flows: Some(&passed), ..ask("Build the booking page", screens, true) }).is_empty());
        // The monitor's own work (a fix of a slow or broken page it opened by itself) still goes by its checks alone, as
        // before: kept on purpose, it is the platform's own repair, not work a person asked for.
        let monitor = LeanAsk { body: "Make the home page load faster.\n\n(equipe monitor, signal #41)", ..ask("Speed up the home page", server, true) };
        assert!(lean(&both, &monitor).is_empty());
        // Data the product served without sign-in: the security review, even when no server file changed — from the
        // candidates on, for a squad with both reviewers and for one with the security reviewer alone.
        let open = FlowsSeen { open: 1, ..passed };
        let page: &'static [String] = Box::leak(s(&["src/App.tsx"]).into_boxed_slice());
        for squad in [&both[..], &[Reviewer::Security][..]] {
            let has = |r: Reviewer| squad.contains(&r);
            let gate = |cheap: bool| lean(&candidates("engineer", TicketKind::Code, page, cheap, Some(&open), has), &LeanAsk { flows: Some(&open), ..ask("Build the booking page", page, cheap) });
            assert_eq!(gate(true), [Reviewer::Security], "{squad:?}");
            assert!(gate(false).is_empty(), "only with the cheap builder");
        }
        assert_eq!(cheap_floor(&LeanAsk { flows: Some(&open), ..ask("Build the booking page", page, true) }), Some("data the product reads answered without sign-in"));
        // The floor adds the security review only: off the platform, a server change does not bring QA along.
        let off = LeanAsk { platform: false, flows: Some(&passed), ..ask("Build the booking page", server, true) };
        assert_eq!(lean(&both, &off), [Reviewer::Security]);
        assert!(lean(&both, &LeanAsk { cheap: false, ..off }).is_empty());
        // A small change on the platform whose scripts did not run: the security review, still no QA run.
        assert_eq!(lean(&both, &ask("Change the button colour", server, true)), [Reviewer::Security]);
    }

    #[test]
    fn the_access_probe_is_read_from_the_flows_when_the_platform_sends_it() {
        let flows = |out: &str| read_flows(true, out).unwrap();
        assert_eq!(flows(r#"{"ok":true,"flows":{"scenarios":2,"ran":4,"failed":0,"ambiguous":0}}"#).open, 0, "an older platform says nothing");
        assert_eq!(flows(r#"{"ok":true,"flows":{"scenarios":2,"ran":4,"open":3}}"#).open, 3);
        assert_eq!(flows(r#"{"ok":true,"flows":{"scenarios":2,"ran":4,"open":null}}"#).open, 0);
        // A shape the engine does not know is read on the safe side: something was seen.
        for odd in [r#""many""#, "-1", "1.5", "true", r#"["/api/x"]"#, "{}"] {
            let f = flows(&format!(r#"{{"ok":true,"flows":{{"scenarios":2,"ran":4,"open":{odd}}}}}"#));
            assert_eq!((f.open, f.scenarios, f.ran), (1, 2, 4), "{odd}");
        }
    }

    #[test]
    fn a_first_version_live_with_its_checks_passed_is_news_for_the_person() {
        let live = r#"{"url":"https://hero.example.app","first_public":"First version: public.","version_id":"v1","qa":{"ok":true,"live":true,"checks":[]}}"#;
        assert_eq!(first_live("mcp__platform__deploy_site", true, live), Some(GateSeen::FirstLive("https://hero.example.app".into())));
        // Not the first version, a check that failed, a files-only pass, or a failed call: nothing to tell yet.
        assert_eq!(first_live("deploy_site", true, &live.replace(r#""first_public":"First version: public.","#, "")), None);
        assert_eq!(first_live("deploy_site", true, &live.replace(r#""ok":true"#, r#""ok":false"#)), None);
        assert_eq!(first_live("deploy_site", true, &live.replace(r#""live":true"#, r#""live":false"#)), None);
        assert_eq!(first_live("deploy_site", false, live), None);
        assert_eq!(first_live("qa_check", true, live), None);
    }

    /// The five real defects AI QA found in the week of 2026-11-26 – 12-02, as
    /// the gate now routes them on a hosted squad: the scripts catch four of
    /// them on their own (equipe-cloud `mcp/test/qa-replay.test.js`), and the
    /// ones touching sign-in or saved data still get QA's own run.
    #[test]
    fn qa_runs_only_for_risky_changes_or_without_passing_scripts() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        let passed = FlowsSeen { scenarios: 2, ran: 4, ..FlowsSeen::default() };
        // A screen fix whose scripts passed: no QA run.
        assert_eq!(qa_reason("Keep the section menu clear of the header", "", &s(&["src/pages/deal.tsx", "src/app.css"]), Some(&passed)), None);
        // Sake T-4: notes saved by a signed-in person (server code, sign-in).
        assert!(qa_reason("Build the first version", "", &s(&["worker/index.ts", "src/pages/write.tsx"]), Some(&passed)).is_some());
        // Aman T-141: invite codes and names on join (server code).
        assert!(qa_reason("Join with an invite code", "", &s(&["functions/api/games.ts"]), Some(&passed)).is_some());
        // Words in any language: a path says sign-in or payments.
        assert!(qa_reason("결제 붙이기", "", &s(&["src/components/checkout-button.tsx"]), Some(&passed)).is_some());
        assert!(qa_reason("Parents can sign in with Google", "", &s(&["src/pages/home.tsx"]), Some(&passed)).is_some());
        assert!(qa_reason("Delete data of old accounts", "", &s(&["src/pages/settings.tsx"]), Some(&passed)).is_some(), "a deletion");
        // "deploy" in the words is no risk of its own (it was what put QA on the top tier).
        assert_eq!(qa_reason("Fix the footer and deploy", "Check it on the deployed copy", &s(&["src/footer.tsx"]), Some(&passed)), None);
        // A new flow: many screens at once.
        let screens: Vec<String> = (0..NEW_FLOW_SCREENS).map(|i| format!("src/pages/p{i}.tsx")).collect();
        assert!(qa_reason("New onboarding", "", &screens, Some(&passed)).is_some());
        // No scripted evidence, or a failure only a look can settle.
        assert!(qa_reason("Fix the hero", "", &s(&["src/hero.tsx"]), None).is_some());
        assert!(qa_reason("Fix the hero", "", &s(&["src/hero.tsx"]), Some(&FlowsSeen { missing: true, ran: 2, scenarios: 1, ..FlowsSeen::default() })).is_some());
        assert!(qa_reason("Fix the hero", "", &s(&["src/hero.tsx"]), Some(&FlowsSeen { ambiguous: 1, failed: 1, ..passed })).is_some());
    }

    #[test]
    fn the_flows_of_a_qa_check_are_read_from_its_answer() {
        let qa = "mcp__equipe-platform__qa_check";
        let out = r#"{"ok":true,"checks":[],"flows":{"file":"e2e/scenarios.json","ran":4,"scenarios":2,"passed":4,"failed":0,"clear":0,"ambiguous":0,"widths":[390,1280]}}"#;
        assert_eq!(flows_seen(qa, true, out), Some(GateSeen::Flows(FlowsSeen { scenarios: 2, ran: 4, failed: 0, ambiguous: 0, missing: false, open: 0 })));
        assert!(matches!(flows_seen(qa, true, out), Some(GateSeen::Flows(f)) if f.passed()));
        let smoke = r#"{"ok":true,"flows":{"ran":2,"scenarios":1,"failed":0,"ambiguous":0,"missing":true}}"#;
        assert!(matches!(flows_seen(qa, true, smoke), Some(GateSeen::Flows(f)) if !f.passed()), "the home page alone is no evidence");
        assert_eq!(flows_seen(qa, true, r#"{"ok":true,"checks":[]}"#), None, "an older platform");
        assert_eq!(flows_seen(qa, false, out), None);
        assert_eq!(flows_seen("mcp__equipe-platform__deploy_site", true, out), None);
    }

    fn files(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_long_pretty_printed_answer_is_read_whole_where_the_screens_tail_reads_nothing() {
        use crate::flow::{Evidence, evidences_of};
        let tail = |text: &str| equipe_protocol::ToolOutcome::tail(text).0;
        let pretty = |v: Value| {
            let text = serde_json::to_string_pretty(&v).unwrap();
            assert!(text.lines().count() > 250, "{} lines", text.lines().count());
            text
        };
        let deploy = "mcp__equipe-platform__deploy_site";
        let look: Vec<Value> = (0..50).map(|n| serde_json::json!({ "key": format!("look_{n}"), "ok": true, "detail": "as designed" })).collect();
        let deployed = |qa: Value| {
            pretty(serde_json::json!({ "url": "https://hero.example.app", "version_id": "v7", "live_check": { "ok": true }, "look_check": { "ok": true, "checks": look }, "qa": qa }))
        };

        let passed = deployed(serde_json::json!({ "ok": true, "live": true, "checks": [{ "key": "legal_pages", "ok": true }] }));
        assert_eq!(gate_seen(deploy, true, &passed), Some(GateSeen::Deployed(DeployTo::Live, Some(QaSeen::Passed))));
        assert_eq!(evidences_of(deploy, true, &passed), [Evidence::Live, Evidence::Passed], "flow reads the same answer alike");
        assert_eq!(gate_seen(deploy, true, &tail(&passed)), Some(GateSeen::Deployed(DeployTo::Live, None)), "its tail: the verdict lost");

        let failed = deployed(serde_json::json!({ "ok": false, "live": true, "checks": [{ "key": "legal_pages", "ok": false, "detail": "no /privacy" }] }));
        assert_eq!(gate_seen(deploy, true, &failed), Some(GateSeen::Deployed(DeployTo::Live, Some(QaSeen::Failed(vec!["legal_pages: no /privacy".into()])))));
        assert_eq!(evidences_of(deploy, true, &failed), [Evidence::Live]);

        let mut checks = vec![serde_json::json!({ "key": "legal_pages", "ok": false, "detail": "no /privacy" })];
        checks.extend((0..70).map(|n| serde_json::json!({ "key": format!("check_{n}"), "ok": true })));
        let qa = "mcp__equipe-platform__qa_check";
        let check_failed = pretty(serde_json::json!({ "ok": false, "checks": checks }));
        assert_eq!(gate_seen(qa, true, &check_failed), Some(GateSeen::Checked(QaSeen::Failed(vec!["legal_pages: no /privacy".into()]))));
        assert!(evidences_of(qa, true, &check_failed).is_empty());
        assert!(matches!(gate_seen(qa, true, &tail(&check_failed)), Some(GateSeen::Checked(QaSeen::Unavailable(_)))), "its tail: \"could not run\", which lets a hand-in through");

        assert_eq!(gate_seen(deploy, false, &passed), None, "a failed deploy changes nothing");
        assert_eq!(gate_seen("mcp__equipe-platform__query_database", true, &passed), None);
    }

    #[test]
    fn server_and_data_changes_get_the_security_review_and_product_changes_get_qa() {
        let both = |_: Reviewer| true;
        assert_eq!(needed("engineer", TicketKind::Code, &files(&["src/api/meetings.ts", "src/App.tsx"]), both), [Reviewer::Security, Reviewer::Qa]);
        assert_eq!(needed("frontend", TicketKind::Code, &files(&["src/pages/Home.tsx"]), both), [Reviewer::Qa], "a frontend is the engineer");
        assert_eq!(needed("backend", TicketKind::Code, &files(&["migrations/0003_add_slots.sql"]), both), [Reviewer::Security, Reviewer::Qa]);
        assert_eq!(needed("engineer", TicketKind::Code, &files(&["worker.js"]), both), [Reviewer::Security, Reviewer::Qa]);
        assert!(needed("engineer", TicketKind::Code, &files(&["README.md", "docs/plan.md"]), both).is_empty(), "notes need no review");
        assert!(needed("designer", TicketKind::Code, &files(&["src/App.tsx"]), both).is_empty(), "the designer's own work has design QA");
        assert!(needed("engineer", TicketKind::Task, &files(&["src/App.tsx"]), both).is_empty());
        assert_eq!(needed("engineer", TicketKind::Code, &files(&["src/api/x.ts"]), |r| r == Reviewer::Qa), [Reviewer::Qa], "no security reviewer on the squad");
    }

    #[test]
    fn server_files_are_told_from_screens() {
        for f in ["app/api/book/route.ts", "src/routes/api/+server.ts", "functions/send.js", "supabase/migrations/1.sql", "prisma/schema.prisma", "wrangler.toml", "src/lib/server/db.ts", "pages/api/x.js"] {
            assert!(server_or_data_file(f), "{f}");
        }
        for f in ["src/components/Button.tsx", "src/styles.css", "index.html", "src/pages/Apiary.tsx"] {
            assert!(!server_or_data_file(f), "{f}");
        }
    }

    #[test]
    fn a_qa_check_answer_is_read_as_its_failures() {
        let ok = r#"{"ok":true,"url":"https://x","checks":[{"key":"past_dates","ok":false,"review":true,"detail":"may accept past"}]}"#;
        assert_eq!(read_qa_check(true, ok), QaSeen::Passed, "a review finding never fails it");
        let bad = r#"{"ok":false,"url":"https://x","checks":[{"key":"legal_pages","ok":false,"detail":"no /privacy"},{"key":"rename","ok":false,"detail":"\"Settle\" still shows 14 time(s)"},{"key":"copy_numbers","ok":false,"review":true}]}"#;
        assert_eq!(read_qa_check(true, bad), QaSeen::Failed(vec!["legal_pages: no /privacy".into(), "rename: \"Settle\" still shows 14 time(s)".into()]));
        assert!(matches!(read_qa_check(false, "Error: \"app\" has no deployed copy yet"), QaSeen::Unavailable(_)));
        assert!(is_qa_check("mcp__equipe-platform__qa_check") && is_deploy("mcp__equipe-platform__deploy_site") && !is_qa_check("qa_checks_list"));
    }

    #[test]
    fn a_deploys_bound_verdict_counts_only_when_it_checked_the_live_build() {
        let deploy = |qa: &str| format!(r#"Deployed. {{"url":"https://x.equipe.page","version_id":"v7","live_check":{{"ok":true}}{qa}}}"#);
        let pass = deploy(r#","qa":{"ok":true,"live":true,"url":"https://x.equipe.page","version_id":"v7","checks":[{"key":"legal_pages","ok":true,"detail":"found"}]}"#);
        assert_eq!(read_deploy_qa(true, &pass), Some(QaSeen::Passed));
        let review_only = deploy(r#","qa":{"ok":true,"live":true,"checks":[{"key":"past_dates","ok":false,"review":true,"detail":"may accept past"}]}"#);
        assert_eq!(read_deploy_qa(true, &review_only), Some(QaSeen::Passed), "a review finding never fails it");
        let live_fail = deploy(r#","qa":{"ok":false,"live":true,"checks":[{"key":"legal_pages","ok":false,"detail":"no /privacy"},{"key":"copy_numbers","ok":false,"review":true}]}"#);
        assert_eq!(read_deploy_qa(true, &live_fail), Some(QaSeen::Failed(vec!["legal_pages: no /privacy".into()])));
        let files_fail = deploy(r#","qa":{"ok":false,"live":false,"checks":[{"key":"rename","ok":false,"detail":"\"Settle\" still shows"}]}"#);
        assert_eq!(read_deploy_qa(true, &files_fail), Some(QaSeen::Failed(vec!["rename: \"Settle\" still shows".into()])), "a failure counts wherever it was found");
        assert_eq!(read_deploy_qa(true, &deploy(r#","qa":{"ok":true,"live":false}"#)), None, "a files-only pass is no live evidence");
        assert_eq!(read_deploy_qa(true, &deploy(r#","qa":{"ok":true}"#)), None, "nor one that doesn't say it was live");
        assert_eq!(read_deploy_qa(true, &deploy("")), None, "an older platform, or a clean preview: qa_check is still needed");
        assert_eq!(read_deploy_qa(true, &deploy(r#","qa":{"ok":"yes","live":true}"#)), None);
        let not_served = r#"{"url":"https://x.equipe.page","live_check":{"ok":false},"qa":{"ok":true,"live":true,"checks":[]}}"#;
        assert_eq!(read_deploy_qa(true, not_served), None, "the live address didn't serve this build: never a pass");
        let not_served_failed = r#"{"url":"https://x.equipe.page","live_check":{"ok":false},"qa":{"ok":false,"live":false,"checks":[{"key":"legal_pages","ok":false}]}}"#;
        assert_eq!(read_deploy_qa(true, not_served_failed), Some(QaSeen::Failed(vec!["legal_pages".into()])));
        assert_eq!(read_deploy_qa(false, &pass), None, "a deploy that errored shows nothing");
        for odd in ["", "no json here", "} then {", "{\"qa\":"] {
            assert_eq!(read_deploy_qa(true, odd), None, "{odd:?}");
            let _ = read_qa_check(true, odd);
        }
    }

    #[test]
    fn a_deployed_change_hands_in_only_after_its_checklist_passed() {
        let live = Some(DeployTo::Live);
        assert!(hand_in_refused(None, None).is_none(), "nothing deployed in this work: the reviewers check it");
        assert!(hand_in_refused(live, None).unwrap().contains("Run `qa_check`"));
        assert!(!hand_in_refused(live, None).unwrap().contains("preview"), "a live deploy's plain qa_check checks it");
        assert!(hand_in_refused(live, Some(&QaSeen::Failed(vec!["rename: \"Settle\" still shows".into()]))).unwrap().contains("Settle"));
        assert!(hand_in_refused(live, Some(&QaSeen::Passed)).is_none());
        assert!(hand_in_refused(live, Some(&QaSeen::Unavailable("no deployed copy".into()))).is_none());
    }

    #[test]
    fn a_preview_deploy_is_never_its_own_evidence_and_the_hand_in_says_to_check_the_preview() {
        let deploy = "mcp__equipe-platform__deploy_site";
        // The platform's preview answer: no live address checked, so no bound pass, whatever its qa says.
        let preview = r#"{"app":"hero","preview":true,"version_id":null,"preview_url":"https://review--hero.example.app","production_url":"https://hero.example.app"}"#;
        assert_eq!(gate_seen(deploy, true, preview), Some(GateSeen::Deployed(DeployTo::Preview, None)));
        let files_pass = r#"{"app":"hero","preview":true,"preview_url":"https://review--hero.example.app","qa":{"ok":true,"live":false,"version_id":"v8","checks":[{"key":"past_dates","ok":false,"review":true}]}}"#;
        assert_eq!(gate_seen(deploy, true, files_pass), Some(GateSeen::Deployed(DeployTo::Preview, None)), "a files-only pass on a preview is no evidence");
        let files_fail = r#"{"app":"hero","preview":true,"qa":{"ok":false,"live":false,"checks":[{"key":"legal_pages","ok":false,"detail":"no /privacy"}]}}"#;
        assert_eq!(gate_seen(deploy, true, files_fail), Some(GateSeen::Deployed(DeployTo::Preview, Some(QaSeen::Failed(vec!["legal_pages: no /privacy".into()])))), "a failure counts wherever it was found");
        // A first version always goes live, preview asked for or not.
        let first = r#"{"url":"https://hero.example.app","preview":true,"first_public":"First version: public.","version_id":"v1"}"#;
        assert_eq!(deploy_to(first), DeployTo::Live);
        assert_eq!(deploy_to(r#"{"url":"https://hero.example.app","version_id":"v7"}"#), DeployTo::Live);
        assert_eq!(deploy_to("Deployed, no json"), DeployTo::Live);

        let preview = Some(DeployTo::Preview);
        let why = hand_in_refused(preview, None).unwrap();
        assert!(why.contains("`qa_check`") && why.contains(r#"`where: "preview"`"#), "{why}");
        let why = hand_in_refused(preview, Some(&QaSeen::Failed(vec!["legal_pages: no /privacy".into()]))).unwrap();
        assert!(why.contains("legal_pages: no /privacy") && why.contains(r#"`where: "preview"`"#), "{why}");
        assert!(hand_in_refused(preview, Some(&QaSeen::Passed)).is_none(), "a qa_check that passed after the preview lets it in");
        assert!(hand_in_refused(preview, Some(&QaSeen::Unavailable("platform down".into()))).is_none());
    }

    #[test]
    fn a_pass_without_evidence_is_refused() {
        let pass = json!({ "verdict": "pass", "findings": "All criteria hold.", "ran": ["booking flow at 390px and 1440px"], "criteria": ["past dates refused: pass"] });
        assert!(read(&json!({ "verdict": "pass", "findings": "Looks good." }), Reviewer::Security, 0, false, false, None, true).unwrap_err().contains("`ran`"));
        assert!(read(&json!({ "verdict": "pass", "findings": "ok", "ran": ["clicked"] }), Reviewer::Qa, 1, true, false, None, true).unwrap_err().contains("criterion"));
        assert!(read(&pass, Reviewer::Qa, 0, true, false, None, true).unwrap_err().contains("pictures"));
        assert!(read(&pass, Reviewer::Qa, 2, true, true, None, true).unwrap_err().contains("qa_check_unavailable"));
        // The platform's tools down: said so, and the review's own evidence decides — never a hand-back over it.
        let down = json!({ "verdict": "pass", "findings": "All criteria hold.", "ran": ["booking flow at 390px"], "criteria": ["past dates refused: pass"], "qa_check_unavailable": "equipe-platform isn't running" });
        let ok = read(&down, Reviewer::Qa, 2, true, true, None, true).unwrap();
        assert!(ok.passed && ok.findings.contains("qa_check couldn't run: equipe-platform isn't running"), "{}", ok.findings);
        assert!(read(&down, Reviewer::Qa, 2, true, true, Some(&QaSeen::Failed(vec!["legal_pages".into()])), true).is_err(), "a check that ran and failed still decides");
        assert!(read(&pass, Reviewer::Qa, 2, true, true, Some(&QaSeen::Failed(vec!["legal_pages".into()])), true).unwrap_err().contains("legal_pages"));
        let ok = read(&pass, Reviewer::Qa, 2, true, true, Some(&QaSeen::Passed), true).unwrap();
        assert!(ok.passed && ok.findings.contains("Ran: booking flow") && ok.findings.contains("Criteria: past dates refused"));
        let changes = read(&json!({ "verdict": "changes", "findings": "POST /api/meetings takes a date in the past.", "ran": ["read the diff"] }), Reviewer::Security, 0, false, true, None, true).unwrap();
        assert!(!changes.passed, "a send-back needs no pictures or checklist");
    }

    #[test]
    fn a_reviewer_verifies_but_never_publishes_pushes_commits_or_touches_secrets() {
        let blocked = reviewer_blocked("equipe");
        for rule in ["mcp__equipe-platform__deploy_site", "mcp__equipe-platform__promote_version", "mcp__equipe-platform__rollback_site", "Bash(git push:*)", "Bash(git commit:*)", "mcp__equipe__secret_write", "mcp__equipe__secret_save", "mcp__equipe__ask_secret"] {
            assert!(blocked.iter().any(|b| b == rule), "{rule}: {blocked:?}");
        }
        assert!(!blocked.iter().any(|b| b.starts_with("Bash(npm") || b == "Bash" || b.starts_with("WebFetch") || b.contains("qa_check")), "tests, builds, fetches and qa_check stay open: {blocked:?}");
        assert!(REVIEWER_FETCH.iter().all(|r| r.starts_with("WebFetch(domain:")));
        assert_eq!(copy_dir(std::path::Path::new("/h/squads/acme"), 12), std::path::PathBuf::from("/h/squads/acme/review-copies/T-12"));
    }

    #[test]
    fn qa_leaves_only_going_live_to_after_landing_and_a_broken_change_still_fails() {
        let base = json!({ "verdict": "pass", "findings": "The new logo shows in the header.", "ran": ["header at 390px and 1440px on the preview"], "criteria": ["new logo in the header: pass"] });
        let with = |later: Value| {
            let mut a = base.clone();
            a["after_landing"] = later;
            a
        };
        // A criterion about going live waits for the deploy after landing, said on the record; nothing else does.
        let ok = read(&with(json!(["Put it live and check the logo on the live site"])), Reviewer::Qa, 2, true, true, Some(&QaSeen::Passed), true).unwrap();
        assert!(ok.passed && ok.after_landing == ["Put it live and check the logo on the live site"], "{ok:?}");
        assert!(ok.findings.contains("After landing (checked once it is live): Put it live"), "{}", ok.findings);
        let refused = read(&with(json!(["The logo is centred on phones"])), Reviewer::Qa, 2, true, true, Some(&QaSeen::Passed), true).unwrap_err();
        assert!(refused.contains("The logo is centred on phones") && refused.contains("your own copy"), "{refused}");
        // A broken change slips through nowhere: a failed `qa_check`, a missing criterion, missing pictures still refuse a pass.
        let later = with(json!(["Deploy it to production"]));
        assert!(read(&later, Reviewer::Qa, 2, true, true, Some(&QaSeen::Failed(vec!["rename: \"Settle\" still shows".into()])), true).unwrap_err().contains("Settle"));
        assert!(read(&later, Reviewer::Qa, 0, true, true, Some(&QaSeen::Passed), true).unwrap_err().contains("pictures"));
        let mut no_criteria = later.clone();
        no_criteria.as_object_mut().unwrap().remove("criteria");
        assert!(read(&no_criteria, Reviewer::Qa, 2, true, true, Some(&QaSeen::Passed), true).unwrap_err().contains("criterion"));
        // A send-back with go-live items left for later is still a send-back.
        let mut back = later.clone();
        back["verdict"] = json!("changes");
        assert!(!read(&back, Reviewer::Qa, 0, true, true, None, true).unwrap().passed);
        // Switched off: the field is ignored, as before.
        let off = read(&with(json!(["The logo is centred on phones"])), Reviewer::Qa, 2, true, true, Some(&QaSeen::Passed), false).unwrap();
        assert!(off.after_landing.is_empty() && !off.findings.contains("After landing"));
        // Only QA leaves anything for later.
        let sec = json!({ "verdict": "pass", "findings": "ok", "ran": ["semgrep: 0"], "after_landing": ["The logo is centred"] });
        assert!(read(&sec, Reviewer::Security, 0, false, true, None, true).unwrap().after_landing.is_empty());
    }

    #[test]
    fn qa_checks_the_copy_that_has_the_change_never_the_live_one() {
        let change = Change { ticket: 7, title: "New logo", body: "Put the new logo in the header, deploy and check it on the live site.", builder: "engineer", worktree: Some("/w/t7"), branch: Some("equipe/engineer-t7") };
        let on = brief(Reviewer::Qa, &change, 1, true, true);
        assert!(on.contains(r#"`where: "preview"`"#) && on.contains("Never run it on the live copy") && on.contains("`after_landing`") && on.contains("isn't live yet"), "{on}");
        let off = brief(Reviewer::Qa, &change, 1, true, false);
        assert!(!off.contains("after_landing") && !off.contains("Never run it on the live copy") && off.contains("qa_check"), "off: as before");
        // Off the platform the go-live rule still holds; the platform's tools aren't named.
        let local = brief(Reviewer::Qa, &change, 1, false, true);
        assert!(local.contains("`after_landing`") && !local.contains("qa_check"));
        assert!(!brief(Reviewer::Security, &change, 1, true, true).contains("after_landing"));
    }

    #[test]
    fn the_after_landing_switch_is_on_unless_said_off_and_a_teams_file_wins() {
        assert!(switch_on(None, None));
        assert!(!switch_on(None, Some("0")) && !switch_on(None, Some(" off ")));
        assert!(switch_on(None, Some("1")));
        assert!(switch_on(Some("1\n"), Some("0")), "the team's file wins");
        assert!(!switch_on(Some("0"), Some("1")));
        assert!(!switch_on(Some(""), Some("no")), "an empty file says nothing");
    }

    #[test]
    fn the_reviewer_is_told_where_the_change_is_and_that_it_changes_nothing() {
        let change = Change { ticket: 49, title: "First version of Settle", body: "Accept: no past dates.", builder: "engineer", worktree: Some("/w/t49"), branch: Some("equipe/engineer-t49") };
        let b = brief(Reviewer::Qa, &change, 2, true, true);
        assert!(b.contains("git -C /w/t49 diff main...HEAD") && b.contains("round 2") && b.contains("qa_check") && b.contains("You don't change any file") && b.contains("no past dates"));
        assert!(!brief(Reviewer::Security, &Change { ticket: 1, title: "t", body: "b", builder: "e", worktree: None, branch: None }, 1, false, true).contains("qa_check"));
    }
}
