//! `equipe design layout-check`: one headless pass over a running page at
//! every width and text size asked, and the exact offenders — what scrolls
//! the page sideways, what its box cuts off, what is drawn over other text —
//! each with how many px, at which width and size, and the computed styles
//! that decide its width. Made so a fix is one edit from a list, then one
//! more run, rather than an edit, a rebuild and a look in the browser per
//! guess (gogaegi's T-3, 2026-11-28: seven such rounds for one header).
//!
//! The page is measured by the design precheck's own probe (`precheck.mjs`),
//! so what this says clean the self-check says clean too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use clap::Args;
use equipe_core::design::precheck::{self, Taken};
use serde::Serialize;
use serde_json::json;

#[derive(Debug, Args)]
pub struct LayoutCheckArgs {
    /// The running page, `http://localhost:<port>/` (a dev server or `vite preview`)
    #[arg(long)]
    pub url: String,
    /// Other paths of the same site to check too, `/en/,/book`
    #[arg(long, value_delimiter = ',')]
    pub paths: Vec<String>,
    /// Widths in px
    #[arg(long, value_delimiter = ',', default_values_t = [390u32, 768, 1280])]
    pub widths: Vec<u32>,
    /// Text sizes in percent: 100 as it is, 200 every text twice its size
    #[arg(long, value_delimiter = ',', default_values_t = [100u32, 150, 200])]
    pub text: Vec<u32>,
    /// `light` or `dark`
    #[arg(long, default_value = "light")]
    pub scheme: String,
    /// Several color schemes in one pass, `light,dark` (over --scheme)
    #[arg(long, value_delimiter = ',')]
    pub schemes: Vec<String>,
    /// Keep the screenshots and `measured.json` in this folder (else they go when the check ends)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Print the offenders as JSON
    #[arg(long)]
    pub json: bool,
}

/// One thing wrong, at every condition it shows in.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Offender {
    /// `overflow` (the page scrolls sideways), `clipped`, `overlap`.
    pub kind: String,
    pub page: String,
    pub selector: String,
    pub text: String,
    /// The most px past the edge or cut off, over its conditions.
    pub px: f64,
    /// `390/150%` (`390/dark/150%` when several schemes are checked), in the order measured.
    pub at: Vec<String>,
    pub styles: BTreeMap<String, String>,
}

/// `390/150%`: a width and a text size as said; `390/dark/150%` with the
/// scheme, when more than one is checked.
fn at(width: u32, scheme: Option<&str>, text: u32) -> String {
    match scheme {
        Some(scheme) => format!("{width}/{scheme}/{text}%"),
        None => format!("{width}/{text}%"),
    }
}

/// What the measures say is wrong, the same offender at several conditions
/// said once. `taken` pairs each measure with its page, width and text size
/// (one color scheme).
pub fn offenders(taken: &[(String, u32, u32, Taken)]) -> Vec<Offender> {
    collect(taken.iter().map(|(page, width, text, t)| (page.as_str(), at(*width, None, *text), t)))
}

/// [`offenders`] over several color schemes: each measure with its page,
/// width, scheme and text size, the scheme said in each offender's `at`.
pub fn offenders_by_scheme(taken: &[(String, u32, String, u32, Taken)]) -> Vec<Offender> {
    collect(taken.iter().map(|(page, width, scheme, text, t)| (page.as_str(), at(*width, Some(scheme), *text), t)))
}

/// The schemes to check: `--schemes` (each once, in order), else `--scheme`;
/// each `light` or `dark`.
pub fn schemes_of(scheme: &str, schemes: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let asked: Vec<String> = if schemes.is_empty() { vec![scheme.to_owned()] } else { schemes.iter().map(|s| s.trim().to_owned()).collect() };
    for s in asked {
        if !matches!(s.as_str(), "light" | "dark") {
            return Err(format!("layout-check: unknown color scheme `{s}`: use light or dark (--scheme light, --schemes light,dark)"));
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
    Ok(out)
}

/// Each page's part of its screenshots' names, in the order given: readable
/// (`/` is `root`, `/a/b` is `a-b`) and never the same for two pages — one
/// that would be (`/a-b` after `/a/b`, `/en` after `/en/`) gets `-2`, `-3`.
pub fn page_slugs(pages: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for page in pages {
        let mut slug = String::new();
        for c in page.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
        }
        let slug = slug.trim_end_matches('-');
        let slug = if slug.is_empty() { "root" } else { slug };
        let mut name = slug.to_owned();
        let mut n = 2;
        while out.contains(&name) {
            name = format!("{slug}-{n}");
            n += 1;
        }
        out.push(name);
    }
    out
}

/// A screenshot's name in `--out`: `<page>-<width>-<scheme>-<variant>.png`.
/// The last three parts never hold a `-` of their own, so two different
/// conditions never share a name.
fn shot_name(slug: &str, width: u32, scheme: &str, variant: &str) -> String {
    format!("{slug}-{width}-{scheme}-{}.png", variant.replace('-', ""))
}

fn collect<'a>(taken: impl Iterator<Item = (&'a str, String, &'a Taken)>) -> Vec<Offender> {
    let mut out: Vec<Offender> = Vec::new();
    let mut add = |o: Offender| match out.iter_mut().find(|x| x.kind == o.kind && x.page == o.page && x.selector == o.selector) {
        Some(x) => {
            x.px = x.px.max(o.px);
            for a in o.at {
                if !x.at.contains(&a) {
                    x.at.push(a);
                }
            }
            if x.styles.is_empty() {
                x.styles = o.styles;
            }
        }
        None => out.push(o),
    };
    for (page, here, t) in taken {
        let Some(dom) = &t.dom else { continue };
        let page = page.to_owned();
        let here = vec![here];
        if dom.scroll_width > dom.client_width + 1. {
            // The widest thing that isn't inside another one past the edge: where a fix goes.
            let first = dom.wide.first();
            add(Offender {
                kind: "overflow".into(),
                page: page.clone(),
                selector: first.map_or("html".into(), |w| w.selector.clone()),
                text: first.map(|w| w.text.clone()).unwrap_or_default(),
                px: first.map_or(dom.scroll_width - dom.client_width, |w| if w.over > 0. { w.over } else { dom.scroll_width - dom.client_width }),
                at: here.clone(),
                styles: first.map(|w| w.styles.clone()).unwrap_or_default(),
            });
        }
        for c in dom.clipped.iter().filter(|c| !c.decorative && !(c.ellipsis && c.labelled)) {
            add(Offender {
                kind: if c.ellipsis { "ellipsized".into() } else { "clipped".into() },
                page: page.clone(),
                selector: c.selector.clone(),
                text: c.text.clone(),
                px: c.over,
                at: here.clone(),
                styles: c.styles.clone(),
            });
        }
        for o in dom.overlaps.iter().filter(|o| o.both_text) {
            add(Offender {
                kind: "overlap".into(),
                page: page.clone(),
                selector: format!("{} over {}", o.a, o.b),
                text: format!("{} / {}", o.text_a, o.text_b),
                px: 0.,
                at: here.clone(),
                styles: BTreeMap::new(),
            });
        }
    }
    out
}

/// The offenders as a builder reads them: one line each, the fix's facts first.
pub fn said(offenders: &[Offender], widths: &[u32], text: &[u32]) -> String {
    said_in(offenders, widths, &[], text)
}

/// [`said`], the color schemes named too when more than one was checked.
pub fn said_in(offenders: &[Offender], widths: &[u32], schemes: &[String], text: &[u32]) -> String {
    let widths = widths.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
    let text = text.iter().map(|t| format!("{t}%")).collect::<Vec<_>>().join(", ");
    let sizes = if schemes.len() > 1 { format!("{widths} wide × {} × text {text}", schemes.join(", ")) } else { format!("{widths} wide × text {text}") };
    if offenders.is_empty() {
        return format!("layout-check: clean at {sizes} — nothing scrolls sideways, nothing is cut off, no text over text.");
    }
    let mut lines = vec![format!("layout-check: {} offender(s) at {sizes}. Fix them all, then run this once more.", offenders.len())];
    for o in offenders {
        let what = match o.kind.as_str() {
            "overflow" => format!("overflows the window by {:.0}px", o.px),
            "clipped" => format!("cut off by its box by {:.0}px", o.px),
            "ellipsized" => format!("cut short with an ellipsis ({:.0}px hidden)", o.px),
            _ => "text drawn over text".to_owned(),
        };
        let text = if o.text.is_empty() { String::new() } else { format!(" “{}”", o.text.chars().take(40).collect::<String>()) };
        lines.push(format!("- {} {}{text} {what} at {} on {}{}", o.kind, o.selector, o.at.join(", "), o.page, precheck::styles_said(&o.styles)));
    }
    lines.join("\n")
}

/// One screenshot planned: its page, width, scheme and text size, and where it goes.
struct Planned {
    page: String,
    width: u32,
    scheme: String,
    text: u32,
    path: PathBuf,
}

pub async fn layout_check_command(a: LayoutCheckArgs) -> Result<(), String> {
    let schemes = schemes_of(&a.scheme, &a.schemes)?;
    // Kept where asked (`--out`), else a folder of its own removed when done.
    let (out, keep) = match &a.out {
        Some(dir) => (std::path::absolute(dir).unwrap_or_else(|_| dir.clone()), true),
        None => (std::env::temp_dir().join(format!("equipe-layout-check-{}", std::process::id())), false),
    };
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let base = a.url.trim_end_matches('/').to_owned();
    let mut pages = vec!["/".to_owned()];
    pages.extend(a.paths.iter().map(|p| if p.starts_with('/') { p.clone() } else { format!("/{p}") }).filter(|p| p != "/"));
    let slugs = page_slugs(&pages);
    let mut plan = Vec::new();
    let mut meta: Vec<Planned> = Vec::new();
    for (page, slug) in pages.iter().zip(&slugs) {
        for &width in &a.widths {
            for scheme in &schemes {
                for &text in &a.text {
                    let variant = if text == 100 { "normal".to_owned() } else { format!("text-{text}") };
                    let path = if keep { out.join(shot_name(slug, width, scheme, &variant)) } else { out.join(format!("{}.png", plan.len())) };
                    plan.push(json!({
                        "key": page, "condition": format!("{width}.{scheme}.{variant}"), "url": format!("{base}{page}"),
                        "path": path, "width": width, "scheme": scheme, "variant": variant,
                    }));
                    meta.push(Planned { page: page.clone(), width, scheme: scheme.clone(), text, path });
                }
            }
        }
    }
    if keep {
        clear_planned(meta.iter().map(|m| m.path.as_path()));
    }
    let plan_file = out.join("plan.json");
    let results = out.join("measured.json");
    std::fs::write(&plan_file, serde_json::to_string(&plan).unwrap_or_default()).map_err(|e| e.to_string())?;
    let kit = crate::design::ensure_kit().await?;
    let (node, _) = crate::design::node_tools()?;
    let status = tokio::process::Command::new(&node)
        .arg(kit.join("precheck.mjs"))
        .arg("--plan")
        .arg(&plan_file)
        .arg("--json")
        .arg(&results)
        .args(["--jobs", "3"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .await
        .map_err(|e| format!("node: {e}"))?;
    if !status.success() {
        return Err(format!("the layout probe stopped ({status})"));
    }
    let taken: Vec<Taken> = serde_json::from_str(&std::fs::read_to_string(&results).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let failed: Vec<String> = taken.iter().filter_map(|t| t.error.as_ref().map(|e| format!("{} at {}: {e}", t.key, t.condition))).collect();
    let shots: Vec<serde_json::Value> = meta
        .iter()
        .zip(&taken)
        .filter(|(m, t)| t.error.is_none() && m.path.is_file())
        .map(|(m, _)| json!({ "page": m.page, "width": m.width, "scheme": m.scheme, "text": m.text, "path": m.path }))
        .collect();
    let found = if schemes.len() > 1 {
        offenders_by_scheme(&meta.into_iter().zip(taken).map(|(m, t)| (m.page, m.width, m.scheme, m.text, t)).collect::<Vec<_>>())
    } else {
        offenders(&meta.into_iter().zip(taken).map(|(m, t)| (m.page, m.width, m.text, t)).collect::<Vec<_>>())
    };
    if keep {
        let _ = std::fs::remove_file(&plan_file);
    } else {
        let _ = std::fs::remove_dir_all(&out);
    }
    if a.json {
        let mut said = json!({ "offenders": found, "failed": failed });
        if keep {
            said["out"] = json!(out);
            said["shots"] = json!(shots);
        }
        println!("{}", serde_json::to_string_pretty(&said).unwrap_or_default());
    } else {
        println!("{}", if schemes.len() > 1 { said_in(&found, &a.widths, &schemes, &a.text) } else { said(&found, &a.widths, &a.text) });
        for f in &failed {
            println!("not measured: {f}");
        }
        if keep {
            println!("{}", kept_said(&out, shots.len()));
        }
    }
    Ok(())
}

/// Each planned screenshot's file from an earlier run in the same `--out`
/// removed, so a shot that fails this time leaves no stale picture behind.
fn clear_planned<'a>(paths: impl Iterator<Item = &'a Path>) {
    for path in paths {
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Where `--out` kept the screenshots, and how they are named.
fn kept_said(out: &Path, shots: usize) -> String {
    format!("screenshots kept: {shots} in {} (<page>-<width>-<scheme>-<variant>.png), the measures in measured.json", out.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use equipe_core::design::precheck::{Clip, Dom, Placed};

    fn taken(dom: Dom) -> Taken {
        Taken { dom: Some(dom), ..Taken::default() }
    }

    #[test]
    fn one_offender_at_several_sizes_is_said_once_with_its_px_and_styles() {
        let styles: BTreeMap<String, String> = [("white-space".to_owned(), "nowrap".to_owned()), ("flex-shrink".to_owned(), "0".to_owned())].into();
        let wide = |over: f64| Dom {
            scroll_width: 390. + over,
            client_width: 390.,
            wide: vec![Placed { selector: "div.flex.shrink-0".into(), text: "Book EN".into(), over, styles: styles.clone(), ..Placed::default() }],
            ..Dom::default()
        };
        let clip = Dom {
            scroll_width: 390.,
            client_width: 390.,
            clipped: vec![Clip { selector: "a.flex.min-w-7".into(), text: "Book now".into(), axis: "x".into(), interactive: true, over: 12., ..Clip::default() }],
            ..Dom::default()
        };
        let found = offenders(&[
            ("/".into(), 390, 150, taken(wide(10.))),
            ("/".into(), 390, 200, taken(wide(38.))),
            ("/".into(), 390, 200, taken(clip)),
            ("/".into(), 1280, 100, taken(Dom { scroll_width: 1280., client_width: 1280., ..Dom::default() })),
        ]);
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].kind.as_str(), found[0].px, found[0].at.clone()), ("overflow", 38., vec!["390/150%".to_owned(), "390/200%".to_owned()]));
        let text = said(&found, &[390, 1280], &[100, 150, 200]);
        assert!(text.contains("overflows the window by 38px at 390/150%, 390/200% on / (flex-shrink: 0; white-space: nowrap)"), "{text}");
        assert!(text.contains("clipped a.flex.min-w-7 “Book now” cut off by its box by 12px at 390/200%"), "{text}");
        assert!(said(&[], &[390], &[100]).starts_with("layout-check: clean"));
    }

    fn overflowing(width: f64) -> Taken {
        taken(Dom { scroll_width: width + 20., client_width: width, wide: vec![Placed { selector: "nav".into(), over: 20., ..Placed::default() }], ..Dom::default() })
    }

    #[test]
    fn one_scheme_says_conditions_as_before_and_several_name_the_scheme() {
        let one = offenders(&[("/".into(), 390, 150, overflowing(390.))]);
        assert_eq!(one[0].at, ["390/150%"]);
        assert_eq!(said_in(&one, &[390], &["light".into()], &[150]), said(&one, &[390], &[150]), "one scheme: the header as before");
        assert!(said(&one, &[390], &[150]).starts_with("layout-check: 1 offender(s) at 390 wide × text 150%."));
        let both = offenders_by_scheme(&[("/".into(), 390, "light".into(), 150, overflowing(390.)), ("/".into(), 390, "dark".into(), 150, overflowing(390.)), ("/".into(), 390, "dark".into(), 200, overflowing(390.))]);
        assert_eq!(both.len(), 1, "the same offender in both schemes is said once");
        assert_eq!(both[0].at, ["390/light/150%", "390/dark/150%", "390/dark/200%"]);
        let text = said_in(&both, &[390], &["light".into(), "dark".into()], &[150, 200]);
        assert!(text.starts_with("layout-check: 1 offender(s) at 390 wide × light, dark × text 150%, 200%."), "{text}");
        assert!(text.contains("at 390/light/150%, 390/dark/150%, 390/dark/200% on /"), "{text}");
    }

    #[test]
    fn schemes_are_light_or_dark_each_once_with_scheme_as_the_default() {
        assert_eq!(schemes_of("light", &[]).unwrap(), ["light"]);
        assert_eq!(schemes_of("dark", &[]).unwrap(), ["dark"]);
        assert_eq!(schemes_of("light", &["dark".into(), "light".into(), "dark".into()]).unwrap(), ["dark", "light"], "--schemes over --scheme, deduped in order");
        let err = schemes_of("light", &["light".into(), "sepia".into()]).unwrap_err();
        assert!(err.contains("`sepia`") && err.contains("light or dark"), "{err}");
        assert!(schemes_of("Dark", &[]).is_err());
    }

    #[test]
    fn every_page_gets_a_screenshot_name_of_its_own() {
        let pages: Vec<String> = ["/", "/en/", "/a/b", "/a-b", "/en", "/root", "/A-B/"].iter().map(|p| (*p).to_owned()).collect();
        let slugs = page_slugs(&pages);
        assert_eq!(slugs, ["root", "en", "a-b", "a-b-2", "en-2", "root-2", "a-b-3"]);
        let mut names: Vec<String> = Vec::new();
        for slug in &slugs {
            for width in [390, 768] {
                for scheme in ["light", "dark"] {
                    for variant in ["normal", "text-150", "text-200"] {
                        names.push(shot_name(slug, width, scheme, variant));
                    }
                }
            }
        }
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "no two screenshots share a name");
        assert_eq!(shot_name("en", 390, "dark", "text-150"), "en-390-dark-text150.png");
        assert_eq!(page_slugs(&pages), slugs, "the same pages, the same names");
    }

    #[test]
    fn an_earlier_runs_picture_of_a_planned_shot_is_removed_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("equipe-layout-check-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (planned, other) = (dir.join("root-390-light-normal.png"), dir.join("en-390-light-normal.png"));
        std::fs::write(&planned, b"old").unwrap();
        std::fs::write(&other, b"other page").unwrap();
        let unplanned_yet = dir.join("root-390-dark-normal.png");
        clear_planned([planned.as_path(), unplanned_yet.as_path()].into_iter());
        assert!(!planned.exists(), "a planned shot's old picture goes");
        assert!(other.is_file(), "a picture this run doesn't plan stays");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn layout_check_takes_schemes_and_out() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            a: LayoutCheckArgs,
        }
        let plain = Cli::try_parse_from(["x", "--url", "http://localhost:5173/"]).unwrap().a;
        assert_eq!((plain.scheme.as_str(), plain.schemes.len(), plain.out), ("light", 0, None));
        let both = Cli::try_parse_from(["x", "--url", "http://localhost:5173/", "--schemes", "light,dark", "--out", "shots"]).unwrap().a;
        assert_eq!((both.schemes, both.out), (vec!["light".to_owned(), "dark".to_owned()], Some(PathBuf::from("shots"))));
    }
}
