//! The project layer of the lane's prompt, picked by code: what the builder
//! would otherwise spend calls finding out. Two parts:
//!
//! - **The project** ([`Layer::stable`]): its memo, its design tokens and a map
//!   of its files. The same for every request to the project until its files
//!   change, so a second request minutes later reads it from the cache.
//! - **This request's files** ([`Layer::request`]): the files the request's own
//!   words point at, whole when small, else the parts around what matched.
//!
//! Nothing here calls a model; it reads the checkout as it is.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// Budgets, in characters (about four to a token for code and English).
pub const MEMO_CHARS: usize = 6_000;
pub const TOKENS_CHARS: usize = 3_000;
pub const MAP_CHARS: usize = 5_000;
pub const FILES_CHARS: usize = 26_000;
/// A file larger than this is shown only around what matched.
pub const WHOLE_FILE_CHARS: usize = 12_000;

/// Where the project's memo is looked for, first found wins: equipe's own,
/// then what coding tools keep, then the readme.
pub const MEMO_FILES: [&str; 4] = [".equipe/memo.md", "AGENTS.md", "CLAUDE.md", "README.md"];

/// The project layer, ready for the prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layer {
    /// Memo, design tokens and file map.
    pub stable: String,
    /// The files picked for this request.
    pub request: String,
    /// Which files were picked, in order.
    pub picked: Vec<String>,
}

/// The project layer of the checkout at `dir` for the person's `ask`.
pub fn layer(dir: &Path, ask: &str) -> Layer {
    let files = files(dir);
    let mut stable = String::new();
    if let Some((name, memo)) = memo(dir) {
        stable.push_str(&format!("<project_memo source=\"{name}\">\n{}\n</project_memo>\n", memo.trim_end()));
    }
    let tokens = design_tokens(dir, &files);
    if !tokens.is_empty() {
        stable.push_str(&format!("<design_tokens>\n{}\n</design_tokens>\n", tokens.trim_end()));
    }
    stable.push_str(&format!("<file_map>\n{}\n</file_map>\n", file_map(&files).trim_end()));
    let (request, picked) = relevant(dir, &files, ask, FILES_CHARS);
    Layer { stable, request, picked }
}

/// The project's files, as git sees them (tracked, and new ones it doesn't
/// ignore), sorted. Empty outside a repository.
pub fn files(dir: &Path) -> Vec<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(["ls-files", "-co", "--exclude-standard"]).output();
    let mut files: Vec<String> = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).lines().map(str::to_owned).filter(|f| !skipped(f)).collect(),
        _ => Vec::new(),
    };
    files.sort();
    files.dedup();
    files
}

fn skipped(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    ["node_modules/", ".git/", "dist/", "build/", ".next/", ".turbo/", "coverage/", ".vercel/", ".cache/"].iter().any(|d| lower.starts_with(d) || lower.contains(&format!("/{d}")))
        || ["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", ".ds_store"].iter().any(|f| lower.ends_with(f))
}

/// The project's memo: the first of [`MEMO_FILES`] there is, cut to [`MEMO_CHARS`].
pub fn memo(dir: &Path) -> Option<(&'static str, String)> {
    for name in MEMO_FILES {
        if let Ok(text) = std::fs::read_to_string(dir.join(name))
            && !text.trim().is_empty()
        {
            let text: String = text.lines().take(200).collect::<Vec<_>>().join("\n");
            return Some((name, cut(&text, MEMO_CHARS)));
        }
    }
    None
}

/// Every CSS custom property set in the project's stylesheets (the theme's
/// colours, fonts, radii, spacing), and its Tailwind theme when it has one.
pub fn design_tokens(dir: &Path, files: &[String]) -> String {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut out = String::new();
    for f in files.iter().filter(|f| ext_in(f, &["css", "scss"])) {
        let Ok(text) = std::fs::read_to_string(dir.join(f)) else { continue };
        for decl in text.split([';', '{', '}', '\n']) {
            let t = decl.trim();
            if let Some(rest) = t.strip_prefix("--")
                && let Some((name, value)) = rest.split_once(':')
            {
                let value = value.trim();
                if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') && !value.is_empty() {
                    seen.entry(format!("--{name}")).or_insert_with(|| format!("{value}  ({f})"));
                }
            }
        }
    }
    for (name, value) in &seen {
        out.push_str(&format!("{name}: {value}\n"));
    }
    // The standard product stack keeps every colour, radius and font in one file (`npm run tokens` writes the CSS).
    if files.iter().any(|f| f == "design/tokens.json")
        && let Ok(text) = std::fs::read_to_string(dir.join("design/tokens.json"))
    {
        out.push_str(&format!("design/tokens.json:\n{}\n", cut(&text, 2_000)));
    }
    if let Some(tw) = files.iter().find(|f| f.starts_with("tailwind.config."))
        && let Ok(text) = std::fs::read_to_string(dir.join(tw))
    {
        out.push_str(&format!("{tw}:\n{}\n", cut(&text, 1_500)));
    }
    cut(&out, TOKENS_CHARS)
}

/// The files, one a line; a folder with many files of one kind folded to a count.
pub fn file_map(files: &[String]) -> String {
    let mut by_dir: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for f in files {
        let (d, name) = f.rsplit_once('/').unwrap_or(("", f.as_str()));
        by_dir.entry(d.to_owned()).or_default().push(name);
    }
    let mut out = String::new();
    for (d, names) in by_dir {
        let prefix = if d.is_empty() { String::new() } else { format!("{d}/") };
        if names.len() > 12 {
            let shown: Vec<&str> = names.iter().take(8).copied().collect();
            out.push_str(&format!("{prefix}{{{}}} +{} more\n", shown.join(", "), names.len() - 8));
        } else {
            for n in names {
                out.push_str(&format!("{prefix}{n}\n"));
            }
        }
    }
    cut(&out, MAP_CHARS)
}

/// The text files the request's words point at, best first, whole or in
/// parts, up to `budget` characters; and which they were.
pub fn relevant(dir: &Path, files: &[String], ask: &str, budget: usize) -> (String, Vec<String>) {
    let words = ask_words(ask);
    let quoted = quoted(ask);
    let mut scored: Vec<(i64, &String, String)> = Vec::new();
    for f in files.iter().filter(|f| is_source(f)) {
        let Ok(text) = std::fs::read_to_string(dir.join(f)) else { continue };
        if text.len() > 400_000 {
            continue;
        }
        let lower = text.to_lowercase();
        let mut score: i64 = 0;
        for w in &words {
            if lower.contains(w.as_str()) {
                score += 1;
            }
        }
        for q in &quoted {
            if lower.contains(&q.to_lowercase()) {
                score += 4;
            }
        }
        // Screens and their styles are what a visible edit changes.
        if ext_in(f, &["html", "jsx", "tsx", "vue", "svelte", "astro"]) {
            score += 2;
        }
        if ext_in(f, &["css", "scss"]) {
            score += 2;
        }
        let name = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
        if ["index.html", "app.tsx", "app.jsx", "page.tsx", "layout.tsx", "home.tsx", "index.tsx", "globals.css", "index.css", "styles.css", "app.css"].contains(&name.as_str()) {
            score += 2;
        }
        // Words people read live in catalogs on the standard stack (`src/i18n/messages/<lang>.json`, `src/content.json`).
        if f.contains("i18n/messages/") || f.ends_with("content.json") {
            score += 2;
        } else if f.contains("test") || f.contains("spec") || ext_in(f, &["md", "json"]) {
            score -= 3;
        }
        if score > 2 {
            scored.push((score, f, text));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let mut out = String::new();
    let mut picked = Vec::new();
    for (_, f, text) in scored {
        let body = if text.len() <= WHOLE_FILE_CHARS { text.clone() } else { around(&text, &words, &quoted) };
        let note = if text.len() <= WHOLE_FILE_CHARS { String::new() } else { format!(" part=\"around what the request names; {} lines in all\"", text.lines().count()) };
        let block = format!("<file path=\"{f}\"{note}>\n{}\n</file>\n", body.trim_end());
        if out.len() + block.len() > budget {
            if picked.is_empty() {
                out.push_str(&cut(&block, budget));
                picked.push(f.clone());
            }
            continue;
        }
        out.push_str(&block);
        picked.push(f.clone());
        if picked.len() >= 6 {
            break;
        }
    }
    (out, picked)
}

/// The parts of a long file around the lines that hold what the request names,
/// each with its line numbers.
fn around(text: &str, words: &[String], quoted: &[String]) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let hit = |l: &str| {
        let lower = l.to_lowercase();
        quoted.iter().any(|q| lower.contains(&q.to_lowercase())) || words.iter().filter(|w| w.len() >= 4).any(|w| lower.contains(w.as_str()))
    };
    let mut keep = vec![false; lines.len()];
    for (i, l) in lines.iter().enumerate() {
        if hit(l) {
            for k in keep.iter_mut().take((i + 25).min(lines.len())).skip(i.saturating_sub(25)) {
                *k = true;
            }
        }
    }
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        if !keep[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && keep[i] {
            i += 1;
        }
        out.push_str(&format!("[lines {}-{}]\n{}\n", start + 1, i, lines[start..i].join("\n")));
        if out.len() > WHOLE_FILE_CHARS {
            break;
        }
    }
    if out.is_empty() { cut(text, WHOLE_FILE_CHARS) } else { cut(&out, WHOLE_FILE_CHARS) }
}

/// The request's words worth looking for: three letters or more, not the
/// commonest ones; whole runs of CJK text count as words.
pub fn ask_words(ask: &str) -> Vec<String> {
    const COMMON: [&str; 40] = [
        "the", "and", "can", "could", "you", "please", "make", "change", "instead", "for", "with", "that", "this", "from", "into", "our", "my", "site",
        "page", "website", "would", "like", "want", "should", "bit", "more", "less", "them", "there", "have", "has", "say", "says", "top", "use", "new",
        "add", "some", "just", "also",
    ];
    let mut out: Vec<String> = Vec::new();
    for w in ask.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if w.chars().count() >= 3 && !COMMON.contains(&w) && !out.iter().any(|o| o == w) {
            out.push(w.to_owned());
        }
    }
    out
}

/// What the request puts in quotes: the exact words to find or to write.
pub fn quoted(ask: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (open, close) in [('"', '"'), ('\u{201C}', '\u{201D}'), ('\'', '\''), ('\u{2018}', '\u{2019}'), ('\u{300C}', '\u{300D}'), ('\u{00AB}', '\u{00BB}')] {
        let mut rest = ask;
        while let Some(a) = rest.find(open) {
            let after = &rest[a + open.len_utf8()..];
            let Some(b) = after.find(close) else { break };
            let q = after[..b].trim();
            if q.chars().count() >= 3 && q.chars().count() <= 120 && !out.iter().any(|o: &String| o == q) {
                out.push(q.to_owned());
            }
            rest = &after[b + close.len_utf8()..];
        }
    }
    out
}

fn is_source(f: &str) -> bool {
    ext_in(f, &["html", "htm", "css", "scss", "js", "jsx", "ts", "tsx", "mjs", "vue", "svelte", "astro", "md", "mdx", "json"])
}

fn ext_in(f: &str, exts: &[&str]) -> bool {
    f.rsplit_once('.').is_some_and(|(_, e)| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// `s` cut to at most `max` bytes, on a character boundary, saying so.
pub fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[cut here: {} more characters]", &s[..end], s.len() - end)
}

/// About how many tokens `s` is: four characters a token for ASCII, one a
/// token for other scripts. Close enough to size a prompt before the model's
/// own count comes back.
pub fn estimate_tokens(s: &str) -> u64 {
    let (ascii, other) = s.chars().fold((0u64, 0u64), |(a, o), c| if c.is_ascii() { (a + 1, o) } else { (a, o + 1) });
    ascii.div_ceil(4) + other
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("qe-project-{}-{}", std::process::id(), files.len()));
        let _ = std::fs::remove_dir_all(&dir);
        for (f, body) in files {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]).status().unwrap();
        dir
    }

    #[test]
    fn the_request_picks_the_page_and_style_it_names_and_the_stable_part_holds_memo_tokens_and_map() {
        let dir = repo(&[
            ("README.md", "# Willow\nThe studio's site."),
            ("public/index.html", "<h1>Willow Yoga Studio</h1><button>Book</button>"),
            ("public/styles.css", ":root { --brand: #3d6b4f; }\nbutton { background: var(--brand); }"),
            ("server.js", "const http = require('http');"),
            ("test/server.test.js", "test('x', () => {})"),
            ("package-lock.json", "{}"),
        ]);
        let l = layer(&dir, "Could the heading say \"Find your class\" and the Book button be orange?");
        assert!(l.stable.contains("<project_memo source=\"README.md\">"), "{}", l.stable);
        assert!(l.stable.contains("--brand: #3d6b4f  (public/styles.css)"), "{}", l.stable);
        assert!(l.stable.contains("public/index.html") && !l.stable.contains("package-lock"), "{}", l.stable);
        assert_eq!(l.picked.first().map(String::as_str), Some("public/index.html"), "{:?}", l.picked);
        assert!(l.picked.contains(&"public/styles.css".to_owned()), "{:?}", l.picked);
        assert!(!l.picked.contains(&"test/server.test.js".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quotes_and_words_are_read_from_the_request() {
        assert_eq!(quoted("say \"Find your class\" and \u{201C}Hello there\u{201D}"), vec!["Find your class".to_owned(), "Hello there".to_owned()]);
        assert!(ask_words("Make the Book button orange").contains(&"orange".to_owned()));
        assert!(!ask_words("Make the Book button orange").contains(&"make".to_owned()));
        assert_eq!(estimate_tokens("abcdefgh"), 2);
    }

    #[test]
    fn a_long_file_is_shown_around_what_matched() {
        let body: String = (0..2000).map(|i| if i == 1500 { "<h1>Find me</h1>\n".to_owned() } else { format!("<p>line {i}</p>\n") }).collect();
        let shown = around(&body, &["find".to_owned()], &[]);
        assert!(shown.contains("[lines 1476-1525]") && shown.contains("Find me"), "{}", &shown[..200]);
    }
}
