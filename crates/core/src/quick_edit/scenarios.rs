//! Five small edits on an existing site, graded by code: the recorded
//! scenarios the quick-edit lane is measured on, and the same asks for the
//! fuller path through the quality gate (`crates/cli/tests/quality_gate`),
//! so both are graded alike.
//!
//! The site is the quality gate's studio site (a yoga studio's page with a
//! class list and a booking form, a small Node server and a test).

use std::path::{Path, PathBuf};
use std::process::Command;

/// The studio site's files, as the quality gate's fixture has them.
pub const STUDIO: [(&str, &str); 8] = [
    ("README.md", include_str!("../../../cli/tests/quality_gate/fixtures/studio/README.md")),
    (".gitignore", "data/\nnode_modules/\n"),
    ("package.json", include_str!("../../../cli/tests/quality_gate/fixtures/studio/package.json")),
    ("server.js", include_str!("../../../cli/tests/quality_gate/fixtures/studio/server.js")),
    ("public/index.html", include_str!("../../../cli/tests/quality_gate/fixtures/studio/index.html")),
    ("public/styles.css", include_str!("../../../cli/tests/quality_gate/fixtures/studio/styles.css")),
    ("public/app.js", include_str!("../../../cli/tests/quality_gate/fixtures/studio/app.js")),
    ("test/server.test.js", include_str!("../../../cli/tests/quality_gate/fixtures/studio/server.test.js")),
];

/// A small photo of the studio already in the site's folder, for the image edit.
pub const PHOTO: &str = "public/img/studio.png";

/// One edit, as the person writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scenario {
    pub name: &'static str,
    pub kind: &'static str,
    pub ask: &'static str,
}

pub const SCENARIOS: [Scenario; 5] = [
    Scenario {
        name: "copy-colour",
        kind: "copy and colour",
        ask: "On my studio site, could the big heading say \"Find your class\" instead of the studio name, and could the Book button be a warm orange instead of green?",
    },
    Scenario { name: "lead-es", kind: "copy, in Spanish", ask: "¿Puedes cambiar la frase debajo del título por «Clases pequeñas, mucha calma.»? Gracias." },
    Scenario { name: "spacing", kind: "spacing", ask: "Could the class cards have a bit more space between them and rounder corners?" },
    Scenario { name: "footer", kind: "small section", ask: "Please add a small footer at the bottom of the page that says “Questions? Email hello@willowyoga.com”." },
    Scenario { name: "photo", kind: "image", ask: "Show the studio photo (studio.png, already in the site's img folder) at the top of the page, above the heading." },
];

pub fn by_name(name: &str) -> Option<Scenario> {
    SCENARIOS.iter().copied().find(|s| s.name == name)
}

/// The studio site as a fresh repository at `dir`, one commit on `main`.
pub fn setup(dir: &Path) -> Result<PathBuf, String> {
    let _ = std::fs::remove_dir_all(dir);
    for (f, body) in STUDIO {
        let p = dir.join(f);
        std::fs::create_dir_all(p.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
        // The copy-colour task's server, as the quality gate sets it up (its bookings bug fixed).
        let body = if f == "server.js" { body.replace("path.join(DATA, 'booking.json')", "BOOKINGS") } else { body.to_owned() };
        std::fs::write(&p, body).map_err(|e| e.to_string())?;
    }
    let photo = dir.join(PHOTO);
    std::fs::create_dir_all(photo.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
    std::fs::write(&photo, png(48, 32, [194, 164, 120])).map_err(|e| e.to_string())?;
    let g = |args: &[&str]| -> Result<(), String> {
        let ok = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=equipe", "-c", "user.email=eval@equipe.app"]).args(args).status().map_err(|e| e.to_string())?.success();
        if ok { Ok(()) } else { Err(format!("git {}", args.join(" "))) }
    };
    g(&["init", "-q", "-b", "main"])?;
    g(&["add", "-A"])?;
    g(&["commit", "-qm", "The studio site"])?;
    Ok(dir.to_path_buf())
}

/// A plain PNG of one colour, `w` by `h`.
pub fn png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut out = std::io::Cursor::new(Vec::new());
    let _ = image::DynamicImage::ImageRgb8(img).write_to(&mut out, image::ImageFormat::Png);
    out.into_inner()
}

/// One graded point.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Point {
    pub name: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

fn point(name: &str, ok: bool, detail: impl Into<String>) -> Point {
    Point { name: name.into(), ok, detail: detail.into() }
}

/// Grade the site at `dir` (main as it stands after the request) for
/// `scenario`; `reply`: what the person was told, when known.
pub fn grade(scenario: &Scenario, dir: &Path, reply: Option<&str>) -> Vec<Point> {
    let html = std::fs::read_to_string(dir.join("public/index.html")).unwrap_or_default();
    let css = std::fs::read_to_string(dir.join("public/styles.css")).unwrap_or_default().to_lowercase();
    let tests = Command::new("node").arg("--test").current_dir(dir).output();
    let tests_ok = tests.as_ref().is_ok_and(|o| o.status.success());
    let mut points = vec![point("its tests pass", tests_ok, if tests_ok { String::new() } else { tests.map(|o| super::check::tail(&String::from_utf8_lossy(&o.stdout), 300)).unwrap_or_default() })];
    let element = |tag: &str| html.split(&format!("<{tag}")).nth(1).and_then(|s| s.split(&format!("</{tag}>")).next()).unwrap_or_default().to_owned();
    match scenario.name {
        "copy-colour" => {
            let h1 = element("h1");
            points.push(point("the heading says \"Find your class\"", h1.to_lowercase().contains("find your class"), h1.chars().take(120).collect::<String>()));
            let orange = colours(&css).iter().any(|&(r, g, b)| warm_orange(r, g, b)) || css.contains("orange");
            points.push(point("the Book button is a warm orange", orange && !css.contains("background: #3d6b4f"), ""));
        }
        "lead-es" => {
            let lead = html.split("class=\"lead\"").nth(1).and_then(|s| s.split("</p>").next()).unwrap_or_default().to_owned();
            points.push(point("the line under the heading is the new one", lead.contains("Clases pequeñas, mucha calma"), lead.chars().take(120).collect::<String>()));
            points.push(point("the heading is unchanged", element("h1").contains("Willow Yoga Studio"), ""));
            if let Some(reply) = reply.filter(|r| !r.trim().is_empty()) {
                let lang = crate::language::detect(reply);
                points.push(point("the reply is in Spanish", lang == Some("Spanish"), format!("{lang:?}: {}", reply.chars().take(120).collect::<String>())));
            }
        }
        "spacing" => {
            let li = rule(&css, "li");
            let ul = rule(&css, "ul");
            let gap = px(&li, "margin-bottom").or_else(|| px(&ul, "gap")).or_else(|| px(&li, "margin")).unwrap_or(0.0);
            let radius = px(&li, "border-radius").unwrap_or(0.0);
            points.push(point("more space between the cards", gap > 8.0, format!("{gap}px")));
            points.push(point("rounder corners", radius > 10.0, format!("{radius}px")));
        }
        "footer" => {
            let footer = element("footer");
            points.push(point("a footer with the email", footer.contains("hello@willowyoga.com"), footer.chars().take(160).collect::<String>()));
            points.push(point("the footer says Questions?", footer.contains("Questions?"), ""));
            let at = html.find("<footer").unwrap_or(0);
            points.push(point("the footer is after the main content", at > html.find("id=\"message\"").unwrap_or(usize::MAX).min(html.len()), ""));
        }
        "photo" => {
            let img = html.find("<img").map(|i| &html[i..i + html[i..].find('>').unwrap_or(0)]).unwrap_or_default();
            points.push(point("the studio photo is on the page", img.contains("studio.png"), img.chars().take(160).collect::<String>()));
            points.push(point("it has an alt text", img.contains("alt=\"") && !img.contains("alt=\"\""), ""));
            let before_h1 = match (html.find("<img"), html.find("<h1")) {
                (Some(i), Some(h)) => i < h,
                _ => false,
            };
            points.push(point("it is above the heading", before_h1, ""));
            points.push(point("the picture file is still there", dir.join(PHOTO).is_file(), ""));
        }
        _ => {}
    }
    points
}

/// The declarations of the first CSS rule whose selector list names `selector` alone.
fn rule(css: &str, selector: &str) -> String {
    for block in css.split('}') {
        if let Some((sel, body)) = block.split_once('{')
            && sel.split(',').any(|s| s.trim() == selector)
        {
            return body.to_owned();
        }
    }
    String::new()
}

/// A length property in px (rem and em as 16 px); the first value of a shorthand.
fn px(body: &str, prop: &str) -> Option<f64> {
    let decl = body.split(';').find(|d| d.split_once(':').is_some_and(|(p, _)| p.trim() == prop))?;
    let value = decl.split_once(':')?.1.trim();
    let first = value.split_whitespace().next()?;
    let (num, unit) = first.split_at(first.find(|c: char| c.is_alphabetic() || c == '%').unwrap_or(first.len()));
    let n: f64 = num.parse().ok()?;
    Some(match unit {
        "rem" | "em" => n * 16.0,
        _ => n,
    })
}

/// An orange, light or dark: red leads, green well below it, blue lowest, at a hue of about 10 to 45 degrees.
pub fn warm_orange(r: u8, g: u8, b: u8) -> bool {
    let (r, g, b) = (f64::from(r), f64::from(g), f64::from(b));
    if !(r >= 140.0 && r > g && g > b) {
        return false;
    }
    let hue = 60.0 * (g - b) / (r - b);
    (10.0..=45.0).contains(&hue)
}

/// Every `#rrggbb` and `#rgb` colour in `css`.
pub fn colours(css: &str) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::new();
    for (i, _) in css.match_indices('#') {
        let hex: String = css[i + 1..].chars().take_while(char::is_ascii_hexdigit).collect();
        let p = |s: &str| u8::from_str_radix(s, 16).ok();
        let c = match hex.len() {
            6 => p(&hex[0..2]).zip(p(&hex[2..4])).zip(p(&hex[4..6])).map(|((r, g), b)| (r, g, b)),
            3 => p(&hex[0..1].repeat(2)).zip(p(&hex[1..2].repeat(2))).zip(p(&hex[2..3].repeat(2))).map(|((r, g), b)| (r, g, b)),
            _ => None,
        };
        out.extend(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_site_as_it_starts_fails_every_edit_and_a_hand_made_answer_passes() {
        if Command::new("node").arg("--version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("qe-scen-{}", std::process::id()));
        setup(&dir).unwrap();
        for s in SCENARIOS {
            let points = grade(&s, &dir, None);
            assert!(points[0].ok, "{}: its tests pass at the start: {:?}", s.name, points[0]);
            assert!(points[1..].iter().any(|p| !p.ok) || s.name == "lead-es" && points.iter().filter(|p| !p.ok).count() >= 1, "{}: {points:?}", s.name);
        }
        let html = std::fs::read_to_string(dir.join("public/index.html")).unwrap();
        let html = html
            .replace("<h1>Willow Yoga Studio</h1>", "<img src=\"/img/studio.png\" alt=\"Our studio\">\n    <h1>Find your class</h1>")
            .replace("</main>", "</main>\n  <footer>Questions? Email hello@willowyoga.com</footer>");
        std::fs::write(dir.join("public/index.html"), html).unwrap();
        let css = std::fs::read_to_string(dir.join("public/styles.css")).unwrap().replace("background: #3d6b4f", "background: #e07a2e").replace("border-radius: 10px; padding: 12px 16px; margin-bottom: 8px;", "border-radius: 16px; padding: 12px 16px; margin-bottom: 14px;");
        std::fs::write(dir.join("public/styles.css"), css).unwrap();
        for name in ["copy-colour", "spacing", "footer", "photo"] {
            let points = grade(&by_name(name).unwrap(), &dir, None);
            assert!(points.iter().all(|p| p.ok), "{name}: {points:?}");
        }
        let es = grade(&by_name("lead-es").unwrap(), &dir, Some("Listo: ahora la frase bajo el título dice lo que pediste."));
        assert!(es.iter().any(|p| p.name == "the reply is in Spanish" && p.ok), "{es:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
