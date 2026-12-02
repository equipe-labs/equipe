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
    /// `390/150%`, in the order measured.
    pub at: Vec<String>,
    pub styles: BTreeMap<String, String>,
}

/// `390/150%`: a width and a text size as said.
fn at(width: u32, text: u32) -> String {
    format!("{width}/{text}%")
}

/// What the measures say is wrong, the same offender at several conditions
/// said once. `taken` pairs each measure with its page, width and text size.
pub fn offenders(taken: &[(String, u32, u32, Taken)]) -> Vec<Offender> {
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
    for (page, width, text, t) in taken {
        let Some(dom) = &t.dom else { continue };
        let here = vec![at(*width, *text)];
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
    let sizes = format!(
        "{} wide × text {}",
        widths.iter().map(u32::to_string).collect::<Vec<_>>().join(", "),
        text.iter().map(|t| format!("{t}%")).collect::<Vec<_>>().join(", ")
    );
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

pub async fn layout_check_command(a: LayoutCheckArgs) -> Result<(), String> {
    let out = std::env::temp_dir().join(format!("equipe-layout-check-{}", std::process::id()));
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let base = a.url.trim_end_matches('/').to_owned();
    let mut pages = vec!["/".to_owned()];
    pages.extend(a.paths.iter().map(|p| if p.starts_with('/') { p.clone() } else { format!("/{p}") }).filter(|p| p != "/"));
    let mut plan = Vec::new();
    let mut meta = Vec::new();
    for page in &pages {
        for &width in &a.widths {
            for &text in &a.text {
                let variant = if text == 100 { "normal".to_owned() } else { format!("text-{text}") };
                let i = plan.len();
                plan.push(json!({
                    "key": page, "condition": format!("{width}.{}.{variant}", a.scheme), "url": format!("{base}{page}"),
                    "path": out.join(format!("{i}.png")), "width": width, "scheme": a.scheme, "variant": variant,
                }));
                meta.push((page.clone(), width, text));
            }
        }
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
    let paired: Vec<(String, u32, u32, Taken)> = meta.into_iter().zip(taken).map(|((p, w, t), taken)| (p, w, t, taken)).collect();
    let found = offenders(&paired);
    let _ = std::fs::remove_dir_all(&out);
    if a.json {
        println!("{}", serde_json::to_string_pretty(&json!({ "offenders": found, "failed": failed })).unwrap_or_default());
    } else {
        println!("{}", said(&found, &a.widths, &a.text));
        for f in &failed {
            println!("not measured: {f}");
        }
    }
    Ok(())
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
}
