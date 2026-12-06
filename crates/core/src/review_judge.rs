//! The platform's review judgment: a small model reads a change — its ticket, the facts of what it changed, and its
//! diff — and tags its risk, in place of the word rules on the ticket ([`crate::review_gate::lean`] composes it).
//! Pure: the request built from a change, the answer read, the decision composed. The runtime sends the request
//! (`Platform::judge_review`) and waits for the answer only where it can change a review (`runtime::review_gate`).
//!
//! The answer is one of three, and only a judgment can take a review away:
//!
//! - `judged`: the facts still force the security review; otherwise its tags decide (auth, payments, migration,
//!   security or concurrency, or personal data adds it; none leaves it out);
//! - `unjudged` (it timed out, was not taken, broke, ran out of its hour…) or `blocked` (switched off): the security
//!   review is added, "reviewed to be safe". Never back to the word rules.
//!
//! Off unless the team's switch is on ([`crate::cost_levers::review_judge`]): with it off, nothing here runs, no diff
//! is read, nothing is sent.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::review_gate::{LeanAsk, Reviewer, monitor_made, product_file, screen_file, server_or_data_file};

/// The most of a diff sent, in characters: server and data files first.
pub const DIFF_CAP: usize = 24_000;
/// The most changed files listed.
pub const FILES_CAP: usize = 200;
/// The longest the engine waits for an answer: the platform answers within its own 15 s call.
pub const WAIT_SECS: u64 = 30;

/// The tags that add the security review when judged.
const RISKY: [&str; 5] = ["auth", "payments", "migration", "security", "concurrency"];
/// Every tag the platform may answer: any other makes the answer unjudged.
const TAGS: [&str; 6] = ["auth", "payments", "migration", "security", "concurrency", "release"];
/// The reasons the platform gives for no judgment, and for one switched off: any other is outside the contract.
const UNJUDGED: [&str; 13] = ["not_taken", "lost", "timeout", "truncated", "refused", "unparsed", "no_fixture", "budget", "busy", "superseded", "too_large", "bad_input", "storage"];
const BLOCKED: [&str; 4] = ["off", "team_off", "bad_backend", "no_key"];
/// The largest answer read: a judgment is a few hundred bytes.
pub const ANSWER_CAP: usize = 16 * 1024;

/// The platform's answer for one change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judgment {
    /// Its tags (from [`TAGS`]), whether it stores, shows or sends personal or health data, whether it is broad; and
    /// who judged it ("<backend> <model> <prompt version>"), as the platform's answer names it.
    Judged { risk: Vec<String>, personal: bool, broad: bool, by: String },
    /// No judgment, and why: the platform's reason, or the engine's own (no answer, a broken one, lost on restart).
    Unjudged(String),
    /// Switched off on the platform (or this team not on its list), and why.
    Blocked(String),
}

impl Judgment {
    /// Why it makes the change risky, or `None` (judged with no risky tag and no personal data).
    pub fn risk(&self) -> Option<String> {
        match self {
            Judgment::Judged { risk, personal, by, .. } => {
                let tags: Vec<&str> = risk.iter().map(String::as_str).filter(|t| RISKY.contains(t)).collect();
                match (tags.is_empty(), personal) {
                    (true, false) => None,
                    (true, true) => Some(format!("judged personal or health data ({by})")),
                    (false, _) => Some(format!("judged {} ({by})", tags.join(", "))),
                }
            }
            Judgment::Unjudged(why) | Judgment::Blocked(why) => Some(format!("no judgment ({why}): reviewed to be safe")),
        }
    }

    /// For the ticket's record: what came back, never the change itself.
    pub fn record(&self) -> (&'static str, String) {
        match self {
            Judgment::Judged { risk, personal, broad, by } => {
                let tags = if risk.is_empty() { "no risk tags".to_owned() } else { risk.join(", ") };
                ("review judged", format!("{tags}{}{} — {by}", if *personal { ", personal data" } else { "" }, if *broad { ", broad" } else { "" }))
            }
            Judgment::Unjudged(why) => ("review unjudged", format!("no judgment ({why}): the security review is added")),
            Judgment::Blocked(why) => ("review unjudged", format!("judgment switched off ({why}): the security review is added")),
        }
    }
}

/// What forces the security review whatever a judgment says: checks that kept failing, a large server change, and on a
/// cheap builder's squad data the product answered without sign-in.
pub fn facts(a: &LeanAsk<'_>) -> Option<&'static str> {
    if a.escalated {
        return Some("its checks kept failing");
    }
    if a.changed.iter().filter(|f| server_or_data_file(f)).count() >= crate::review_gate::LARGE_SERVER_CHANGE {
        return Some("a large server or data change");
    }
    if a.cheap && a.flows.is_some_and(|f| f.open > 0) {
        return Some("data the product reads answered without sign-in");
    }
    None
}

/// Whether a judgment could change `who`'s reviews of this change, so is worth asking for: the security reviewer is a
/// candidate, the work is not the monitor's own, and no fact forces the review already.
pub fn wanted(who: &[Reviewer], a: &LeanAsk<'_>) -> bool {
    who.contains(&Reviewer::Security) && !monitor_made(a.body) && facts(a).is_none()
}

/// How a changed file counts, for the judge: `server`, `screen`, `product` or `aside`.
pub fn kind(path: &str) -> &'static str {
    if server_or_data_file(path) {
        "server"
    } else if screen_file(path) {
        "screen"
    } else if product_file(path) {
        "product"
    } else {
        "aside"
    }
}

/// The diff cut to [`DIFF_CAP`] characters, its server and data files first (each file's part whole where it fits),
/// and whether anything was left out.
pub fn cut_diff(diff: &str) -> (String, bool) {
    // A patch is one part per file, each starting at "diff --git a/<path> b/<path>".
    let mut parts: Vec<&str> = Vec::new();
    let mut start = None;
    for (i, _) in diff.match_indices("diff --git ") {
        if i == 0 || diff.as_bytes()[i - 1] == b'\n' {
            if let Some(s) = start {
                parts.push(&diff[s..i]);
            }
            start = Some(i);
        }
    }
    match start {
        Some(s) => parts.push(&diff[s..]),
        None if !diff.is_empty() => parts.push(diff),
        None => {}
    }
    let path_of = |part: &str| part.lines().next().and_then(|l| l.rsplit_once(" b/")).map(|(_, p)| p.to_owned()).unwrap_or_default();
    // Stable: server and data files first, each group in the patch's own order.
    parts.sort_by_key(|p| !server_or_data_file(&path_of(p)));
    let mut out = String::new();
    let mut cut = false;
    let mut used = 0;
    for part in parts {
        let n = part.chars().count();
        if used + n <= DIFF_CAP {
            out.push_str(part);
            used += n;
        } else {
            cut = true;
            let room = DIFF_CAP - used;
            if room > 0 {
                out.extend(part.chars().take(room));
                used = DIFF_CAP;
            }
        }
    }
    (out, cut)
}

/// The packages a change added: dependency names in a changed `package.json` that its base did not have. `files` is
/// each changed `package.json` as (base, branch) contents; a file it cannot read as JSON adds none.
pub fn deps_added(files: &[(Option<String>, Option<String>)]) -> Vec<String> {
    let names = |text: &Option<String>| -> std::collections::BTreeSet<String> {
        let Some(v) = text.as_deref().and_then(|t| serde_json::from_str::<Value>(t).ok()) else { return Default::default() };
        ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_object))
            .flat_map(|o| o.keys().cloned())
            .collect()
    };
    let mut out: Vec<String> = Vec::new();
    for (base, now) in files {
        let before = names(base);
        out.extend(names(now).into_iter().filter(|n| !before.contains(n)));
    }
    out.sort();
    out.dedup();
    out
}

/// The request for `POST /v1/review/judge`: the ticket and the facts of the change, no team, ticket or project id
/// (the team is the key's). The same change gives the same bytes, so the platform answers it from its cache.
pub fn request(title: &str, body: &str, changed: &[String], sql: &BTreeMap<String, String>, deps: &[String], flows_open: u32, diff: &str) -> Value {
    let (diff, diff_cut) = cut_diff(diff);
    let mut files: Vec<&String> = changed.iter().collect();
    files.sort_by_key(|p| !server_or_data_file(p));
    let files: Vec<Value> = files.iter().take(FILES_CAP).map(|p| json!({ "path": p, "kind": kind(p) })).collect();
    let sql: Vec<Value> = sql.iter().map(|(path, text)| json!({ "path": path, "adds_only": crate::migrations::classify(text).is_additive() })).collect();
    json!({
        "v": 1,
        "ticket": { "title": title, "body": body },
        "change": {
            "files": files,
            "sql": sql,
            "deps_added": deps,
            "flows_open": flows_open,
            "diff": diff,
            "diff_cut": diff_cut || changed.len() > FILES_CAP,
        },
    })
}

/// The platform's answer, as status and body, read: never anything but one of the three. A failed call, an error
/// status, a body that is not exactly one of the shapes (every field it must have, none it may not, each of its type,
/// a tag or a reason from the contract): unjudged, with the engine's own reason — nothing of an answer outside the
/// contract is repeated into the record.
pub fn parse(status: u16, body: &str) -> Judgment {
    if status != 200 {
        return Judgment::Unjudged(format!("the platform answered {status}"));
    }
    read_answer(body).unwrap_or_else(|| Judgment::Unjudged("an answer outside the contract".to_owned()))
}

fn read_answer(body: &str) -> Option<Judgment> {
    if body.len() > ANSWER_CAP {
        return None;
    }
    let Ok(Value::Object(v)) = serde_json::from_str::<Value>(body) else { return None };
    let keys = |allowed: &[&str]| v.len() == allowed.len() && allowed.iter().all(|k| v.contains_key(*k));
    let why = |list: &[&str]| v.get("why").and_then(Value::as_str).filter(|w| list.contains(w)).map(str::to_owned);
    match v.get("state")?.as_str()? {
        "judged" if keys(&["state", "risk", "personal", "broad", "by", "input"]) => {
            let tags = v.get("risk")?.as_array()?;
            let mut risk: Vec<String> = Vec::new();
            for t in tags {
                let t = t.as_str().filter(|t| TAGS.contains(t))?;
                if risk.iter().any(|r| r == t) {
                    return None;
                }
                risk.push(t.to_owned());
            }
            let (personal, broad) = (v.get("personal")?.as_bool()?, v.get("broad")?.as_bool()?);
            let input = v.get("input")?.as_str()?;
            if input.len() != 16 || !input.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)) {
                return None;
            }
            let by = v.get("by")?.as_object()?;
            if by.len() != 3 {
                return None;
            }
            let part = |k: &str| by.get(k).and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 60 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)));
            let (backend, model, prompt) = (part("backend")?, part("model")?, part("prompt")?);
            Some(Judgment::Judged { risk, personal, broad, by: format!("{backend} {model} {prompt}") })
        }
        "unjudged" if keys(&["state", "why"]) => why(&UNJUDGED).map(Judgment::Unjudged),
        "blocked" if keys(&["state", "why"]) => why(&BLOCKED).map(Judgment::Blocked),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged(risk: &[&str], personal: bool) -> String {
        json!({ "state": "judged", "risk": risk, "personal": personal, "broad": false, "by": { "backend": "fixture", "model": "fixture", "prompt": "rj-v1" }, "input": "a1b2c3d4e5f60718" }).to_string()
    }

    #[test]
    fn every_answer_reads_as_one_of_the_three_and_anything_odd_as_unjudged() {
        assert_eq!(parse(200, &judged(&["auth"], false)), Judgment::Judged { risk: vec!["auth".into()], personal: false, broad: false, by: "fixture fixture rj-v1".into() });
        assert_eq!(parse(200, r#"{"state":"unjudged","why":"timeout"}"#), Judgment::Unjudged("timeout".into()));
        assert_eq!(parse(200, r#"{"state":"blocked","why":"team_off"}"#), Judgment::Blocked("team_off".into()));
        for (status, body) in [
            (500, judged(&[], false)),
            (401, r#"{"error":{"code":"unauthorized"}}"#.to_owned()),
            (200, String::new()),
            (200, "not json".to_owned()),
            (200, "[]".to_owned()),
            (200, r#"{"risk":[],"personal":false,"broad":false}"#.to_owned()),
            (200, r#"{"state":"maybe"}"#.to_owned()),
            (200, judged(&["Auth"], false)),
            (200, judged(&["auth", "weather"], false)),
            (200, r#"{"state":"judged","risk":[],"personal":"false","broad":false,"by":{"backend":"a","model":"b","prompt":"c"}}"#.to_owned()),
            (200, r#"{"state":"judged","risk":null,"personal":false,"broad":false,"by":{"backend":"a","model":"b","prompt":"c"}}"#.to_owned()),
            (200, r#"{"state":"judged","risk":[],"personal":false,"broad":false}"#.to_owned()),
        ] {
            assert!(matches!(parse(status, &body), Judgment::Unjudged(_)), "{status} {body}");
        }
        // Outside the contract: an extra field anywhere, a missing input, an empty or odd source, a reason or a tag it
        // does not know, a tag twice, an answer too large. Nothing of it is repeated into the record.
        let outside = Judgment::Unjudged("an answer outside the contract".into());
        let ok: Value = serde_json::from_str(&judged(&[], false)).unwrap();
        let with = |f: &dyn Fn(&mut Value)| { let mut v = ok.clone(); f(&mut v); v.to_string() };
        for body in [
            with(&|v| { v["extra"] = json!(1); }),
            with(&|v| { v.as_object_mut().unwrap().remove("input"); }),
            with(&|v| { v["input"] = json!("A1B2C3D4E5F60718"); }),
            with(&|v| { v["input"] = json!("a1b2"); }),
            with(&|v| { v["by"]["model"] = json!(""); }),
            with(&|v| { v["by"]["extra"] = json!("x"); }),
            with(&|v| { v["by"]["model"] = json!("a model"); }),
            with(&|v| { v["risk"] = json!(["auth", "auth"]); }),
            r#"{"state":"unjudged","why":"<script>"}"#.to_owned(),
            r#"{"state":"blocked","why":"synthetic_ticket_text"}"#.to_owned(),
            r#"{"state":"unjudged"}"#.to_owned(),
            r#"{"state":"unjudged","why":"timeout","extra":1}"#.to_owned(),
            format!(r#"{{"state":"unjudged","why":"timeout","pad":"{}"}}"#, "x".repeat(ANSWER_CAP)),
        ] {
            assert_eq!(parse(200, &body), outside, "{body:.200}");
        }
        assert_eq!(parse(200, &with(&|v| { v["risk"] = json!(["release", "auth"]); })), Judgment::Judged { risk: vec!["release".into(), "auth".into()], personal: false, broad: false, by: "fixture fixture rj-v1".into() });
    }

    #[test]
    fn only_a_judgment_without_risk_or_personal_data_is_no_risk() {
        assert_eq!(Judgment::Judged { risk: vec![], personal: false, broad: true, by: "x".into() }.risk(), None);
        assert_eq!(Judgment::Judged { risk: vec!["release".into()], personal: false, broad: false, by: "x".into() }.risk(), None);
        for risky in ["auth", "payments", "migration", "security", "concurrency"] {
            assert!(Judgment::Judged { risk: vec![risky.into()], personal: false, broad: false, by: "x".into() }.risk().is_some(), "{risky}");
        }
        assert!(Judgment::Judged { risk: vec![], personal: true, broad: false, by: "x".into() }.risk().is_some());
        assert!(Judgment::Unjudged("timeout".into()).risk().unwrap().contains("reviewed to be safe"));
        assert!(Judgment::Blocked("off".into()).risk().is_some());
    }

    #[test]
    fn the_request_has_no_ids_puts_server_files_first_cuts_the_diff_and_is_the_same_each_time() {
        let part = |path: &str, n: usize| format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n+{}\n", "x".repeat(n));
        let diff = format!("{}{}{}", part("src/App.tsx", 10_000), part("api/bookings.ts", 9_000), part("styles.css", 9_000));
        let changed: Vec<String> = ["src/App.tsx", "api/bookings.ts", "styles.css"].map(String::from).to_vec();
        let mut sql = BTreeMap::new();
        sql.insert("migrations/0007_bookings.sql".to_owned(), "CREATE TABLE bookings (id INTEGER);".to_owned());
        sql.insert("migrations/0008_drop.sql".to_owned(), "DROP TABLE seats;".to_owned());
        let r = request("Owners see their bookings", "UNIQUE-BODY", &changed, &sql, &["stripe".to_owned()], 1, &diff);
        assert_eq!(r, request("Owners see their bookings", "UNIQUE-BODY", &changed, &sql, &["stripe".to_owned()], 1, &diff), "the same change, the same bytes");
        let text = r.to_string();
        for id in ["team", "ticket\":{\"id", "squad", "project"] {
            assert!(!text.contains(&format!("\"{id}")), "{id}");
        }
        assert_eq!(r["v"], 1);
        assert_eq!(r["change"]["files"][0], json!({ "path": "api/bookings.ts", "kind": "server" }));
        assert_eq!(r["change"]["sql"], json!([{ "path": "migrations/0007_bookings.sql", "adds_only": true }, { "path": "migrations/0008_drop.sql", "adds_only": false }]));
        let d = r["change"]["diff"].as_str().unwrap();
        assert!(d.starts_with("diff --git a/api/bookings.ts"), "server first");
        assert_eq!(d.chars().count(), DIFF_CAP);
        assert_eq!(r["change"]["diff_cut"], true);
        assert_eq!(r["change"]["flows_open"], 1);
        let (small, cut) = cut_diff(&part("a.ts", 10));
        assert!(!cut && small.starts_with("diff --git a/a.ts"));
        assert_eq!(cut_diff(""), (String::new(), false));
    }

    #[test]
    fn added_packages_are_the_dependencies_the_base_did_not_have() {
        let base = Some(r#"{"name":"shop","dependencies":{"react":"19"},"scripts":{"build":"vite"}}"#.to_owned());
        let now = Some(r#"{"name":"shop","dependencies":{"react":"19","stripe":"17"},"devDependencies":{"vitest":"3"},"scripts":{"build":"vite","test":"vitest"}}"#.to_owned());
        assert_eq!(deps_added(&[(base, now.clone())]), vec!["stripe".to_owned(), "vitest".to_owned()]);
        assert_eq!(deps_added(&[(None, now)]), vec!["react".to_owned(), "stripe".to_owned(), "vitest".to_owned()], "a new package.json adds all it names");
        assert!(deps_added(&[(None, Some("not json".into()))]).is_empty());
    }
}
