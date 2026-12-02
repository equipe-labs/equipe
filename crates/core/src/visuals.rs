//! A member's pictures — the options of a visual decision, what a hand-in
//! shows — and the one way a screen gets them. A screen may be on another
//! Mac (over SSH) or a phone (through the relay), so it can't read the
//! member's disk: it asks the daemon (`read_image`), which gives a picture
//! only when the squad shows that path now (a waiting decision names it, a
//! ticket's hand-in does), and only when it is an image file inside the
//! squad's folder or a ticket's worktree — links resolved, no `..`, no file
//! of another kind, nothing too big. Each is checked where it is named too,
//! so a member hears at once what won't show. A thumbnail is made here, so a
//! phone never gets the whole of a 6 MB render.
//!
//! A reply's Mermaid diagrams are drawn here as PNGs for a screen that
//! can't draw them (`diagram`); the daemon gives those by their path alone.
//!
//! A reply shows pictures too: each image its Markdown embeds, and the
//! pictures right in a folder it points at (`markdown`) — given only when a
//! line the daemon itself recorded for the squad names them, under the same
//! rules; a picture a line embeds by name may be in one of the squad's
//! projects or a temp folder too, where a quick chart or render lands. A ticket whose worktree went (accepted, its merge still to come)
//! still shows its hand-in: the pictures are read from its branch, or from
//! main once merged, by the paths the ticket recorded and no others. One its
//! branch never had (saved in the worktree, never committed) is read from
//! the copy kept when it was handed in (`keep`).

pub mod cache;
pub mod card;
pub mod diagram;
pub mod keep;
pub mod markdown;
mod theme;
pub mod thumbs;

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::protocol::decide::Question;
use crate::protocol::rpc::{self, ImageList, ImageRead, ListImages, ReadImage};
use crate::protocol::{Entry, Ticket};

/// The extensions a picture may have, and the type each is sent as.
const KINDS: [(&str, &str); 6] =
    [("png", "image/png"), ("jpg", "image/jpeg"), ("jpeg", "image/jpeg"), ("webp", "image/webp"), ("gif", "image/gif"), ("svg", "image/svg+xml")];
/// The largest picture read at all.
pub const FILE_MAX: u64 = 30 << 20;
/// The largest sent as it is; past it, a copy no wider than [`BIG_SIDE`].
pub const WHOLE_MAX: u64 = 6 << 20;
/// An SVG goes as it is, so it must be small.
pub const SVG_MAX: u64 = 1 << 20;
/// A copy of a picture too big to send whole: at most this many pixels on its longer side.
pub const BIG_SIDE: u32 = 2560;
/// The smallest thumbnail asked for.
const SMALLEST: u32 = 32;
/// The most pixels across or down a picture may have to be scaled here.
const DECODE_SIDE: u32 = 16_384;
/// What a phone may ask for at most: its frames go through the relay, 1 MB each.
pub const PHONE_SIDE: u32 = 720;
/// How many pictures an option, a question and a hand-in may show.
pub const PER_OPTION: usize = 4;
pub const PER_QUESTION: usize = 6;
pub const HAND_IN: usize = 12;
/// How many pictures of a folder a screen is given at most.
pub const LIST_MAX: usize = 12;
/// How many names in a folder are looked at, at most.
const LIST_SCAN: usize = 2000;
/// How many of the latest lines that name a path a reply's pictures are read from.
const SAID: u64 = 400;

/// The type a picture is sent as, by its name; `None` for anything else.
pub fn mime_of(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    KINDS.iter().find(|(e, _)| *e == ext).map(|(_, mime)| *mime)
}

/// Whether a file of this name is a picture a member may show.
pub fn is_image_name(name: &str) -> bool {
    mime_of(Path::new(name)).is_some()
}

/// What the bytes are, by their first few: a picture of one of the kinds
/// taken, or `None`.
fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        let text = String::from_utf8_lossy(&head[..head.len().min(4096)]);
        let text = text.trim_start_matches('\u{feff}').trim_start();
        (text.starts_with('<') && text.contains("<svg")).then_some("image/svg+xml")
    }
}

/// An SVG that would reach past itself when drawn — a script, a page in it,
/// a link to a file or a site — is refused: only what it draws, and its own
/// `#parts` and `data:` pictures.
fn svg_is_closed(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("<script") || lower.contains("<foreignobject") || lower.contains("<!entity") {
        return false;
    }
    for attr in ["href=", "src="] {
        let mut rest = lower.as_str();
        while let Some(at) = rest.find(attr) {
            let value = rest[at + attr.len()..].trim_start_matches(['"', '\'', ' ']);
            if !(value.starts_with('#') || value.starts_with("data:")) {
                return false;
            }
            rest = &rest[at + attr.len()..];
        }
    }
    !lower.contains("url(http") && !lower.contains("url(file") && !lower.contains("@import")
}

/// Why a path isn't a picture a screen may have.
fn refused(path: &Path, why: &str) -> String {
    format!("{}: {why}", path.display())
}

/// `path`, as it really is, when it is a picture a member may show: an
/// absolute path without `..`, to a file (links resolved) inside one of
/// `roots`, named as an image, no bigger than [`FILE_MAX`].
pub fn check(path: &Path, roots: &[PathBuf]) -> Result<PathBuf, String> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return Err(refused(path, "give the picture's full path, without `..`"));
    }
    if mime_of(path).is_none() {
        return Err(refused(path, "not a picture — png, jpg, webp, gif or svg"));
    }
    std::fs::symlink_metadata(path).map_err(|_| refused(path, "no such file"))?;
    let real = std::fs::canonicalize(path).map_err(|_| refused(path, "no such file"))?;
    // A root `real` starts with as it is written is a real folder already
    // (every folder `real` runs through is): only when none is are the roots'
    // links resolved — a board's worth of worktrees, each looked up on disk.
    let inside = roots.iter().any(|root| real.starts_with(root)) || roots.iter().filter_map(|r| std::fs::canonicalize(r).ok()).any(|root| real.starts_with(root));
    if !inside {
        return Err(refused(path, &format!("{} and the squad's folder", rpc::IMAGE_OUTSIDE)));
    }
    if mime_of(&real).is_none() {
        return Err(refused(path, "a link to something that isn't a picture"));
    }
    let meta = std::fs::metadata(&real).map_err(|_| refused(path, "no such file"))?;
    if !meta.is_file() {
        return Err(refused(path, "not a file"));
    }
    if meta.len() > FILE_MAX {
        return Err(refused(path, &format!("bigger than {} MB", FILE_MAX >> 20)));
    }
    Ok(real)
}

/// A path a member gave (relative to `cwd`, where it works, or absolute),
/// checked by [`check`], as the path screens ask for it by.
pub fn resolve(given: &str, cwd: &Path, roots: &[PathBuf]) -> Result<String, String> {
    let given = given.trim();
    let given = given.strip_prefix("file://").unwrap_or(given);
    let path = Path::new(given);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(refused(path, "give the picture's path without `..`"));
    }
    let path = if path.is_absolute() { path.to_owned() } else { cwd.join(path) };
    let path: PathBuf = path.components().filter(|c| !matches!(c, Component::CurDir)).collect();
    check(&path, roots).map(|real| real.to_string_lossy().into_owned())
}

/// The pictures of an `ask_decision` call's or a hand-in's `images`: each
/// path resolved, at most `most`; what is wrong said so the member can call again.
pub fn resolve_all(given: &[String], cwd: &Path, roots: &[PathBuf], most: usize) -> Result<Vec<String>, String> {
    if given.len() > most {
        return Err(format!("At most {most} pictures there, not {}.", given.len()));
    }
    let mut out: Vec<String> = Vec::new();
    for g in given {
        let path = resolve(g, cwd, roots)?;
        if !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

/// Read picture `path` for a screen — whole, or no bigger than `max`
/// pixels on its longer side. One too big to send whole goes as a copy no
/// bigger than [`BIG_SIDE`]; an SVG goes as it is.
pub fn read(path: &Path, roots: &[PathBuf], max: Option<u32>) -> Result<ImageRead, String> {
    let real = check(path, roots)?;
    picture(path, &real, read_bytes(path, &real)?).and_then(|(bytes, mime)| sized(path, bytes, mime, max))
}

/// [`read`], through the copies kept on disk ([`thumbs`]): a picture scaled
/// once is a file read after, until it changes.
pub fn read_cached(home: &Path, path: &Path, roots: &[PathBuf], max: Option<u32>) -> Result<ImageRead, String> {
    let real = check(path, roots)?;
    let svg = mime_of(&real) == Some("image/svg+xml");
    // The side a copy would be kept at: the one asked, or the big copy of one too big to send whole.
    let too_big = || std::fs::metadata(&real).is_ok_and(|m| m.len() > WHOLE_MAX);
    let side = max.map(|m| m.clamp(SMALLEST, BIG_SIDE)).or_else(|| too_big().then_some(BIG_SIDE)).filter(|_| !svg);
    if let Some(side) = side
        && let Some(kept) = thumbs::get(home, &real, side)
    {
        return Ok(kept);
    }
    // One decode of a picture at a time: a card asks for its tiny preview and
    // its thumbnail together, and the second finds what the first kept.
    let _decoding = side.map(|_| thumbs::decoding(&real));
    if let Some(side) = side
        && let Some(kept) = thumbs::get(home, &real, side)
    {
        return Ok(kept);
    }
    // And only so many pictures decoded at once, whichever: a screen asks
    // for a grid's worth together, and decoding all at once had each wait
    // for all — the first thumbnail as late as the last.
    let _slot = side.map(|_| thumbs::decode_slot());
    let (bytes, mime) = picture(path, &real, read_bytes(path, &real)?)?;
    let companion = match side {
        Some(thumbs::TINY_SIDE) => Some(thumbs::THUMB_SIDE),
        Some(thumbs::THUMB_SIDE) => Some(thumbs::TINY_SIDE),
        _ => None,
    };
    let (read, raw, scaled) = sized_with(path, bytes, mime, max, companion)?;
    if let Some((side, also)) = scaled {
        thumbs::put(home, &real, side, &read, &raw);
        if let Some((side, read, raw)) = also {
            thumbs::put(home, &real, side, &read, &raw);
        }
    }
    Ok(with_data(read, &raw))
}

/// The bytes of `real` (asked for as `path`), at most one past [`FILE_MAX`].
fn read_bytes(path: &Path, real: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(real).and_then(|f| f.take(FILE_MAX + 1).read_to_end(&mut bytes)).map_err(|_| refused(path, "couldn't be read"))?;
    Ok(bytes)
}

/// `read` with `raw` as its data, as a screen gets it.
fn with_data(mut read: ImageRead, raw: &[u8]) -> ImageRead {
    use base64::Engine as _;
    read.data = base64::engine::general_purpose::STANDARD.encode(raw);
    read
}

/// The bytes of picture `path` (named `named`, links resolved), when they
/// are what its name says: the bytes and their type.
fn picture(path: &Path, named: &Path, bytes: Vec<u8>) -> Result<(Vec<u8>, &'static str), String> {
    if bytes.len() as u64 > FILE_MAX {
        return Err(refused(path, &format!("bigger than {} MB", FILE_MAX >> 20)));
    }
    let named = mime_of(named).ok_or_else(|| refused(path, "not a picture — png, jpg, webp, gif or svg"))?;
    let mime = sniff(&bytes).ok_or_else(|| refused(path, "not a picture inside"))?;
    if (named == "image/svg+xml") != (mime == "image/svg+xml") {
        return Err(refused(path, "its name and what it holds differ"));
    }
    Ok((bytes, mime))
}

/// A picture's bytes for a screen: whole, or no bigger than `max` pixels on
/// its longer side; a copy no bigger than [`BIG_SIDE`] when too big to send
/// whole; an SVG as it is.
fn sized(path: &Path, bytes: Vec<u8>, mime: &'static str, max: Option<u32>) -> Result<ImageRead, String> {
    let (read, raw, _) = sized_parts(path, bytes, mime, max)?;
    Ok(with_data(read, &raw))
}

/// [`sized`], its data apart (the [`ImageRead`]'s left empty): and the side
/// it was scaled to, when it was.
fn sized_parts(path: &Path, bytes: Vec<u8>, mime: &'static str, max: Option<u32>) -> Result<(ImageRead, Vec<u8>, Option<u32>), String> {
    let (read, raw, scaled) = sized_with(path, bytes, mime, max, None)?;
    Ok((read, raw, scaled.map(|(side, _)| side)))
}

/// A copy of a picture already decoded: `side` asked, its encoded bytes.
type Companion = (u32, ImageRead, Vec<u8>);
/// The side a picture was scaled to, and a companion copy made beside it.
type Scaled = Option<(u32, Option<Companion>)>;

/// [`sized_parts`]; and, when the picture is decoded to be scaled and
/// `companion` names another side it is bigger than, a copy at that side
/// too, from the same decode.
fn sized_with(path: &Path, bytes: Vec<u8>, mime: &'static str, max: Option<u32>, companion: Option<u32>) -> Result<(ImageRead, Vec<u8>, Scaled), String> {
    let size = bytes.len() as u64;
    let svg = mime == "image/svg+xml";
    let whole = |width, height| ImageRead { mime: mime.into(), size, width, height, data: String::new(), scaled: false };
    if svg {
        if size > SVG_MAX {
            return Err(refused(path, &format!("an SVG bigger than {} KB", SVG_MAX >> 10)));
        }
        if !svg_is_closed(&String::from_utf8_lossy(&bytes)) {
            return Err(refused(path, "an SVG that loads other files or runs a script"));
        }
        return Ok((whole(None, None), bytes, None));
    }
    let reader = || {
        let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format().map_err(|_| refused(path, "couldn't be read"))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(DECODE_SIDE);
        limits.max_image_height = Some(DECODE_SIDE);
        limits.max_alloc = Some(512 << 20);
        reader.limits(limits);
        Ok::<_, String>(reader)
    };
    let (width, height) = reader()?.into_dimensions().map_err(|_| refused(path, "not a picture it can read"))?;
    let side = match max.map(|m| m.clamp(SMALLEST, BIG_SIDE)) {
        Some(side) => Some(side),
        None if size > WHOLE_MAX => Some(BIG_SIDE),
        None => None,
    };
    let Some(side) = side.filter(|side| width > *side || height > *side || size > WHOLE_MAX) else {
        return Ok((whole(Some(width), Some(height)), bytes, None));
    };
    let decoded = reader()?.decode().map_err(|_| refused(path, "not a picture it can read"))?;
    let (read, raw) = scaled(&decoded, side, size)?;
    let also = companion.filter(|c| *c != side && (width > *c || height > *c)).and_then(|c| scaled(&decoded, c, size).ok().map(|(read, raw)| (c, read, raw)));
    Ok((read, raw, Some((side, also))))
}

/// `decoded` (a picture of `size` bytes) no bigger than `side` on its longer
/// side, encoded for a screen; its data apart.
fn scaled(decoded: &image::DynamicImage, side: u32, size: u64) -> Result<(ImageRead, Vec<u8>), String> {
    let small = decoded.thumbnail(side, side);
    let mut out = std::io::Cursor::new(Vec::new());
    // A picture with an alpha channel it never uses (most renders and
    // screenshots) goes as a JPEG too: a fraction of the PNG's bytes.
    let see_through = small.color().has_alpha() && small.to_rgba8().pixels().any(|p| p[3] != u8::MAX);
    let mime = if see_through {
        small.to_rgba8().write_to(&mut out, image::ImageFormat::Png).map_err(|e| e.to_string())?;
        "image/png"
    } else {
        // A thumbnail is looked at small: fewer bytes do.
        let quality = if side <= PHONE_SIDE { 80 } else { 86 };
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&small.to_rgb8()).map_err(|e| e.to_string())?;
        "image/jpeg"
    };
    let read = ImageRead { mime: mime.into(), size, width: Some(decoded.width()), height: Some(decoded.height()), data: String::new(), scaled: true };
    Ok((read, out.into_inner()))
}

/// What a squad shows now: the pictures its waiting decisions, its tickets
/// and its design systems name, and where they may be — its folder, its
/// tickets' worktrees, its design folders (`crate::design`).
#[derive(Debug, Default)]
pub struct Shown {
    pub paths: HashSet<String>,
    pub roots: Vec<PathBuf>,
    /// Folders the conversation points at: the pictures right in them show too.
    pub folders: HashSet<String>,
    /// A ticket's pictures whose worktree is gone: where git still has each.
    pub kept: HashMap<String, Kept>,
    /// The pictures the conversation's lines embed by name: given from the
    /// squad's projects and the scratch folders too.
    pub said: HashSet<String>,
    /// The squad's projects.
    pub projects: Vec<PathBuf>,
    /// The design folders — the squad's, each project's and each ticket's
    /// worktree's `design/` — whose pictures the design screen's References
    /// tab shows (`crate::design::refgallery`): the ones in a pattern's
    /// folder and the ones its notes link, anywhere in `design/`. Any picture
    /// inside one, read against that folder alone, so no link in it reaches
    /// outside it.
    pub references: Vec<PathBuf>,
}

/// Where git has a picture of a ticket whose worktree went: in `repo`, at
/// `rel` from its top, on the ticket's branch — or on main, once merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub repo: PathBuf,
    pub rel: PathBuf,
    pub branch: Option<String>,
    pub merged: bool,
}

/// `home` as given and with its links resolved: where a worktree's path may start.
fn homes(home: &Path) -> [PathBuf; 2] {
    [home.to_owned(), home.canonicalize().unwrap_or_else(|_| home.to_owned())]
}

/// Where a picture of a ticket's hand-in was in its worktree (gone now): the
/// repository and the path from its top — when it was in one of `repo`'s
/// worktrees under one of `homes` at all.
fn in_worktree(image: &str, repo: &Path, homes: &[PathBuf]) -> Option<PathBuf> {
    let rest = homes.iter().find_map(|h| Path::new(image).strip_prefix(crate::worktree::worktrees_of(repo, h)).ok())?;
    let mut parts = rest.components();
    let Some(Component::Normal(_)) = parts.next() else { return None };
    let rel: PathBuf = parts.collect();
    let clean = rel.components().all(|c| matches!(c, Component::Normal(_)));
    (clean && !rel.as_os_str().is_empty()).then_some(rel)
}

/// What git has of a ticket's pictures, once its worktree is gone.
fn kept_of(ticket: &Ticket, home: &Path, homes: &[PathBuf], squad: &str) -> Vec<(String, Kept)> {
    if ticket.images.is_empty() || ticket.worktree.as_ref().is_some_and(|w| w.is_dir()) {
        return Vec::new();
    }
    let repo = if ticket.kind.in_home() { Some(crate::squad_home::path(home, squad)) } else { ticket.project.clone() };
    let Some(repo) = repo else { return Vec::new() };
    let merged = ticket.merged == Some(true) || (ticket.status == crate::protocol::TicketStatus::Done && ticket.branch.is_none());
    ticket
        .images
        .iter()
        .filter_map(|image| Some((image.clone(), Kept { repo: repo.clone(), rel: in_worktree(image, &repo, homes)?, branch: ticket.branch.clone(), merged })))
        .collect()
}

/// Read from the squad's journal; nothing for a squad that isn't there.
pub fn shown(home: &Path, squad: &str) -> Shown {
    let db = crate::journal::squad_dir(home, squad).join("squad.db");
    if !crate::squads::valid_name(squad) || !db.exists() {
        return Shown::default();
    }
    let Ok(journal) = crate::journal::Journal::open(&db) else { return Shown::default() };
    let mut out = Shown { roots: vec![crate::squad_home::path(home, squad), design_qa_dir(home, squad)], projects: journal.projects().unwrap_or_default(), ..Shown::default() };
    let design = |base: &Path| base.join(crate::design::folder::DIR);
    out.references = std::iter::once(design(&crate::squad_home::path(home, squad))).chain(out.projects.iter().map(|p| design(p))).collect();
    for set in journal.questions() {
        out.paths.extend(set.images().map(str::to_owned));
    }
    let tickets = journal.tickets().unwrap_or_default();
    // What a ticket still at work keeps in its design folder: the designer
    // studio's pictures, any inside it — by folder, not each listed.
    out.references.extend(crate::design::studio::folders(&tickets));
    let homes = homes(home);
    for ticket in tickets {
        out.paths.extend(ticket.images.iter().cloned());
        out.kept.extend(kept_of(&ticket, home, &homes, squad));
        out.references.extend(ticket.worktree.as_deref().map(design));
        out.roots.extend(ticket.worktree);
    }
    let (design, folders) = crate::design::folder::shown(home, squad);
    out.paths.extend(design);
    out.roots.extend(folders);
    said(journal.said_with_paths(SAID).unwrap_or_default(), home, squad, &mut out);
    out
}

/// What the squad's latest lines show: each image their Markdown embeds (a
/// relative one taken from where its member works, or the squad's folder),
/// each folder they point at, and the member worktrees they were said in.
fn said(lines: Vec<(PathBuf, Entry)>, home: &Path, squad: &str, out: &mut Shown) {
    let folder = crate::squad_home::path(home, squad);
    let mut cwds: HashSet<PathBuf> = HashSet::new();
    for (cwd, entry) in lines {
        let (Entry::User { text, .. } | Entry::Reply { text } | Entry::Note { text, .. }) = &entry else { continue };
        for image in markdown::local_images(text) {
            for base in [&cwd, &folder] {
                if let Some(path) = markdown::lexical(&image.path, base) {
                    out.said.insert(path.to_string_lossy().into_owned());
                    out.paths.insert(path.to_string_lossy().into_owned());
                }
            }
        }
        for named in markdown::folders(text) {
            if let Some(path) = markdown::lexical(&named, &cwd) {
                out.folders.insert(path.to_string_lossy().into_owned());
            }
        }
        cwds.insert(cwd);
    }
    // A member's worktree it spoke from is where its pictures may be.
    let Ok(worktrees) = home.join("worktrees").canonicalize() else { return };
    for cwd in cwds {
        if cwd.canonicalize().is_ok_and(|real| real.starts_with(&worktrees) && real.components().count() >= worktrees.components().count() + 2) && !out.roots.contains(&cwd) {
            // Its design folder too: what a design session shows from there (a render, a reference).
            out.references.push(cwd.join(crate::design::folder::DIR));
            out.roots.push(cwd);
        }
    }
}

/// The design folder `path` is a picture inside, if it is (no `..`: [`check`] says the rest).
fn in_references<'a>(shown: &'a Shown, path: &str) -> Option<&'a PathBuf> {
    let asked = Path::new(path);
    (is_image_name(path) && asked.is_absolute() && !asked.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))).then(|| shown.references.iter().find(|dir| asked.starts_with(dir) && asked != dir.as_path())).flatten()
}

/// Whether `path` is a picture right in a folder the squad's conversation points at.
fn in_folder(shown: &Shown, path: &str) -> bool {
    is_image_name(path) && Path::new(path).parent().is_some_and(|dir| shown.folders.contains(dir.to_string_lossy().as_ref()))
}

/// A picture of a ticket whose worktree is gone, read from git: the
/// project's checkout or main once merged, else the ticket's branch.
fn read_kept(path: &Path, kept: &Kept, max: Option<u32>) -> Result<ImageRead, String> {
    use crate::worktree::{self, Blob};
    if mime_of(path).is_none() {
        return Err(refused(path, "not a picture — png, jpg, webp, gif or svg"));
    }
    if kept.merged {
        let file = kept.repo.join(&kept.rel);
        if file.is_file()
            && let Ok(read) = read(&file, std::slice::from_ref(&kept.repo), max)
        {
            return Ok(read);
        }
    }
    let main = worktree::main_branch(&kept.repo).ok();
    let revs: Vec<&String> = if kept.merged { main.iter().chain(kept.branch.iter()).collect() } else { kept.branch.iter().chain(main.iter()).collect() };
    let mut failed = None;
    for rev in &revs {
        match worktree::read_blob(&kept.repo, rev, &kept.rel, FILE_MAX) {
            Ok(bytes) => return picture(path, path, bytes).and_then(|(bytes, mime)| sized(path, bytes, mime, max)),
            Err(Blob::Missing) => {}
            Err(Blob::TooBig(_)) => return Err(refused(path, &format!("bigger than {} MB", FILE_MAX >> 20))),
            Err(Blob::Failed(why)) => failed = Some(why),
        }
    }
    // Not in git: a picture equipe keeps out of it (a design capture, a
    // squad folder's hand-in), from its store as that commit's manifest lists it.
    let rel = kept.rel.to_string_lossy();
    if let Some(file) = revs.iter().find_map(|rev| crate::design::captures::file_at(&kept.repo, rev, &rel))
        && std::fs::metadata(&file).is_ok_and(|m| m.len() <= FILE_MAX)
        && let Ok(bytes) = std::fs::read(&file)
    {
        return picture(path, path, bytes).and_then(|(bytes, mime)| sized(path, bytes, mime, max));
    }
    match failed {
        Some(why) => Err(refused(path, &format!("couldn't be read from git: {why}"))),
        None => Err(refused(path, rpc::IMAGE_NOT_ON_BRANCH)),
    }
}

/// Answer a `read_image` for `ask.squad`, at most `cap` pixels on a side
/// when given (a phone's).
pub fn serve(home: &Path, ask: &ReadImage, cap: Option<u32>) -> Result<ImageRead, String> {
    serve_with(home, ask, cap, &scratch_folders())
}

/// A kept card page, as it is: `text/html`, its CSP inside (docs/VISUALS.md),
/// while its card keeps the contract ([`card::kept_fragment`]).
fn card_page(path: &Path) -> Result<ImageRead, String> {
    use base64::Engine as _;
    let meta = std::fs::symlink_metadata(path).map_err(|_| refused(path, "no such file"))?;
    if !meta.is_file() || meta.len() > card::PAGE_MAX {
        return Err(refused(path, "not a card's page"));
    }
    let bytes = std::fs::read(path).map_err(|_| refused(path, "couldn't be read"))?;
    let html = std::str::from_utf8(&bytes).map_err(|_| refused(path, "not a card's page"))?;
    card::kept_fragment(html).map_err(|why| refused(path, &format!("no longer keeps the card contract ({why})")))?;
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(ImageRead { mime: "text/html".into(), size: bytes.len() as u64, width: None, height: None, data, scaled: false })
}

/// The pictures a reply embeds that the person won't see: each local
/// image (`![…](path)`) whose file is gone, isn't a picture, lies outside
/// the folders a screen is given pictures from (the squad's folder, its
/// projects, the worktrees, the uploads, a temp folder), or is written by a
/// path relative to where the member works (a screen in a browser has no
/// such place to read it from) — as written, with why. Read right when the
/// reply ends, so the member hears it and shows it again before the person
/// is left looking at a "here it is" with nothing under it.
pub fn unseen(home: &Path, squad: &str, cwd: &Path, text: &str) -> Vec<(String, String)> {
    let images = markdown::local_images(text);
    if images.is_empty() {
        return Vec::new();
    }
    let db = crate::journal::squad_dir(home, squad).join("squad.db");
    let projects = if db.exists() { crate::journal::naming(&db, "").map(|n| n.projects).unwrap_or_default() } else { Vec::new() };
    let mut roots = vec![crate::squad_home::path(home, squad), design_qa_dir(home, squad), crate::gateway::uploads_dir(home), keep::dir(home, squad)];
    roots.extend(homes(home).iter().map(|h| h.join("worktrees")));
    roots.extend(projects);
    roots.extend(scratch_folders());
    let mut out: Vec<(String, String)> = Vec::new();
    for image in images {
        let written = image.path.trim().to_owned();
        if out.iter().any(|(w, _)| *w == written) {
            continue;
        }
        let bare = written.trim_start_matches('<').trim_end_matches('>');
        let bare = bare.strip_prefix("file://").map(|r| r.strip_prefix("localhost").unwrap_or(r)).unwrap_or(bare);
        if !Path::new(bare).is_absolute() {
            let full = markdown::lexical(&written, cwd).map(|p| format!(" (here: {})", p.display())).unwrap_or_default();
            out.push((written, format!("a relative path: the person's screen needs the picture's full path{full}")));
            continue;
        }
        let Some(path) = markdown::lexical(&written, cwd) else {
            out.push((written, "not a path a screen can read — give the full path, without `..` or `~`".to_owned()));
            continue;
        };
        if let Err(why) = check(&path, &roots) {
            let why = why.strip_prefix(&format!("{}: ", path.display())).map(str::to_owned).unwrap_or(why);
            out.push((written, why));
        }
    }
    out
}

/// The folders a member drops a quick render or chart in: this Mac's temp folders.
fn scratch_folders() -> Vec<PathBuf> {
    vec![std::env::temp_dir(), PathBuf::from("/tmp"), PathBuf::from("/private/tmp")]
}

/// How long what a squad shows ([`shown`]) is trusted, once worked out, for
/// the asks that follow: a card's pictures come a dozen at once, and working
/// it out reads the whole board and walks its design folders. A picture it
/// doesn't name is looked for afresh at once, so one just shown is given; one
/// no longer shown may still be given for this long.
const SHOWN_FOR: Duration = Duration::from_secs(5);

/// …and at most this long, however slow the look was.
const SHOWN_AT_MOST: Duration = Duration::from_secs(60);

/// How long a look that took `took` is trusted once found: [`SHOWN_FOR`],
/// or twice as long as it took when that is longer — a board slow to look at
/// is never looked at more than half the time — up to [`SHOWN_AT_MOST`].
fn trusted_for(took: Duration) -> Duration {
    SHOWN_FOR.max(took * 2).min(SHOWN_AT_MOST)
}

/// What each squad was last found to show, by home and squad: one look at a
/// time per squad, the asks meanwhile waiting for it rather than each making
/// its own.
type ShownSlot = Arc<Mutex<Option<(Instant, Instant, Arc<Shown>)>>>;
type ShownSlots = Mutex<HashMap<(PathBuf, String), ShownSlot>>;

fn shown_slots() -> &'static ShownSlots {
    static SLOTS: OnceLock<ShownSlots> = OnceLock::new();
    SLOTS.get_or_init(Default::default)
}

/// What `squad` shows, for an ask made at `asked`: as found within
/// [`SHOWN_FOR`] when that names what `enough` looks for, else found afresh
/// — or as a look that began after the ask found it, which is as fresh; and
/// whether it was found afresh.
fn shown_lately(home: &Path, squad: &str, asked: Instant, enough: impl Fn(&Shown) -> bool) -> (Arc<Shown>, bool) {
    let slot = shown_slots().lock().unwrap_or_else(|e| e.into_inner()).entry((home.to_owned(), squad.to_owned())).or_default().clone();
    let mut held = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((began, ended, shown)) = held.as_ref() {
        // Found afresh while this ask waited for it: as fresh as this ask's
        // own look would be — a burst of asks makes one look, not one each.
        if *began >= asked {
            return (shown.clone(), true);
        }
        // Trusted for a while after it was found, not after it began: a look
        // slower than that would otherwise be trusted by no ask at all, and
        // every ask of a burst would make its own, one after another.
        if ended.elapsed() < trusted_for(ended.duration_since(*began)) && enough(shown) {
            return (shown.clone(), false);
        }
    }
    // Stamped when the look began: what an ask that came later may take as its own.
    let began = Instant::now();
    let fresh = Arc::new(shown(home, squad));
    *held = Some((began, Instant::now(), fresh.clone()));
    (fresh, true)
}

/// [`serve`], with `scratch` as the scratch folders: a picture a line embeds
/// by name is given from the squad's projects and those too.
pub fn serve_with(home: &Path, ask: &ReadImage, cap: Option<u32>, scratch: &[PathBuf]) -> Result<ImageRead, String> {
    let max = match (ask.max, cap) {
        (Some(max), Some(cap)) => Some(max.min(cap)),
        (max, cap) => max.or(cap),
    };
    // A card's page the daemon kept, for a screen that opens the card itself.
    if card::is_page(home, &ask.squad, Path::new(&ask.path)) {
        cache::touch(Path::new(&ask.path));
        return card_page(Path::new(&ask.path));
    }
    // A diagram the daemon drew for the squad (`visuals_rendered`).
    if diagram::is_drawn(home, &ask.squad, Path::new(&ask.path)) {
        cache::touch(Path::new(&ask.path));
        return read_cached(home, Path::new(&ask.path), &[diagram::dir(home, &ask.squad)], max);
    }
    // A reference picture equipe fetched and keeps for the squad (`show_references`).
    if crate::references::is_stored(home, &ask.squad, Path::new(&ask.path)) {
        cache::touch(Path::new(&ask.path));
        return read_cached(home, Path::new(&ask.path), &[crate::references::store_dir(home, &ask.squad)], max);
    }
    // A waiting decision's or a ticket's picture, or one a reply embeds:
    // from what names it alone, at once.
    if let Some(read) = named_picture(home, ask, max) {
        return read;
    }
    if let Some(read) = said_picture(home, ask, max, scratch) {
        return read;
    }
    let asked = Instant::now();
    let (shown, fresh) = shown_lately(home, &ask.squad, asked, |shown| allows(home, shown, ask));
    match serve_from(home, &shown, ask, max, scratch) {
        // Found a moment ago, and the board may have moved since (a worktree
        // gone with its acceptance): once more, from what it shows now — only
        // for what a newer look could change (not shown, not there), never
        // for a refusal it would only repeat a look later.
        Err(why) if !fresh && matches!(rpc::ImageWhy::of(&why), rpc::ImageWhy::Missing | rpc::ImageWhy::Unreadable) => {
            // Afresh, unless another ask's look began since this one came: a
            // few pictures gone at once make one look, not one each.
            let (shown, _) = shown_lately(home, &ask.squad, asked, |_| false);
            serve_from(home, &shown, ask, max, scratch)
        }
        read => read,
    }
}

/// A picture a waiting decision or a ticket's hand-in names — what a
/// decision card or a ticket's panel asks for, a dozen at once — given from
/// what names it alone, never waiting for [`shown`]: that reads the whole
/// board and walks every design folder, and on a busy board under load it
/// took a minute and more, so a card's pictures, each waiting for its own
/// look in turn, never came before the screen gave up on them. Read against
/// the squad's folder, its design QA folder, its projects and the worktrees,
/// as [`check`] has it. Gone from disk: the copy kept when it was named
/// ([`keep`]); a ticket's from git as its hand-in recorded it ([`kept_of`]); else — its worktree gone with its work landed
/// — the checkout it was merged into, main in git, or equipe's capture store
/// by the hash its manifest lists (`crate::design::captures`); else "no such
/// file", plainly. `None` when nothing so named names it (or it is saved
/// somewhere else the squad shows): the full look answers then.
fn named_picture(home: &Path, ask: &ReadImage, max: Option<u32>) -> Option<Result<ImageRead, String>> {
    let db = crate::journal::squad_dir(home, &ask.squad).join("squad.db");
    if !crate::squads::valid_name(&ask.squad) || !db.exists() || !is_image_name(&ask.path) {
        return None;
    }
    let naming = crate::journal::naming(&db, &ask.path)?;
    if !naming.decision && naming.tickets.is_empty() {
        return None;
    }
    let folder = crate::squad_home::path(home, &ask.squad);
    let homes = homes(home);
    let mut roots = vec![folder.clone(), design_qa_dir(home, &ask.squad), crate::browser::squad_output(&ask.squad)];
    roots.extend(naming.projects.iter().cloned());
    roots.extend(homes.iter().map(|h| h.join("worktrees")));
    let asked = Path::new(&ask.path);
    if std::fs::symlink_metadata(asked).is_ok() {
        return match read_cached(home, asked, &roots, max) {
            Err(why) if rpc::ImageWhy::of(&why) == rpc::ImageWhy::Outside => None,
            read => Some(read),
        };
    }
    // Saved in a worktree or a temp folder, gone with it: the copy kept when it was named.
    if let Some(copy) = keep::copy_of(home, &ask.squad, &naming.tickets, naming.decision, &ask.path) {
        return Some(read_cached(home, &copy, &[keep::dir(home, &ask.squad)], max));
    }
    // A ticket's, its worktree gone: where git has it, as its hand-in recorded it.
    let journal = (!naming.tickets.is_empty()).then(|| crate::journal::Journal::open(&db).ok()).flatten();
    for id in &naming.tickets {
        let Some(ticket) = journal.as_ref().and_then(|j| j.ticket(*id).ok().flatten()) else { continue };
        if let Some((_, kept)) = kept_of(&ticket, home, &homes, &ask.squad).into_iter().find(|(image, _)| *image == ask.path) {
            return Some(read_kept(asked, &kept, max));
        }
    }
    Some(moved_picture(&folder, &naming.projects, &homes, asked, max))
}

/// A picture the squad's latest lines embed, or one right in a folder they
/// point at: given from those lines alone (a quick read of the journal),
/// never waiting for [`shown`]. `None` when they don't name it, or it is
/// saved somewhere only the full look allows.
fn said_picture(home: &Path, ask: &ReadImage, max: Option<u32>, scratch: &[PathBuf]) -> Option<Result<ImageRead, String>> {
    let db = crate::journal::squad_dir(home, &ask.squad).join("squad.db");
    if !crate::squads::valid_name(&ask.squad) || !db.exists() || !is_image_name(&ask.path) {
        return None;
    }
    let lines = crate::journal::said_with_paths_at(&db, SAID)?;
    let projects = crate::journal::naming(&db, "").map(|n| n.projects).unwrap_or_default();
    let mut light = Shown { roots: vec![crate::squad_home::path(home, &ask.squad), design_qa_dir(home, &ask.squad)], projects, ..Shown::default() };
    said(lines, home, &ask.squad, &mut light);
    if !light.paths.contains(&ask.path) && !in_folder(&light, &ask.path) && !said_by_name(&light, &ask.path) {
        return None;
    }
    match serve_from(home, &light, ask, max, scratch) {
        Ok(read) => Some(Ok(read)),
        // Not where these lines alone allow, or gone: the full look knows more places.
        Err(_) => None,
    }
}

/// `<home>/squads/<squad>/design-qa`: design QA's crops and renders, which its tickets show.
fn design_qa_dir(home: &Path, squad: &str) -> PathBuf {
    crate::journal::squad_dir(home, squad).join("design-qa")
}

/// A picture named where it no longer is: one of a ticket's worktree, gone,
/// read where its work went — the same place in the checkout it was merged
/// into, main in git, or the capture store — and one of the squad's folder
/// or a project, from the capture store as main's manifest lists it.
fn moved_picture(folder: &Path, projects: &[PathBuf], homes: &[PathBuf], asked: &Path, max: Option<u32>) -> Result<ImageRead, String> {
    let image = asked.to_string_lossy();
    let repos = std::iter::once(folder.to_path_buf()).chain(projects.iter().cloned());
    let kept = repos
        .filter_map(|repo| {
            let rel = in_worktree(&image, &repo, homes).or_else(|| {
                let rel = asked.strip_prefix(&repo).ok()?.to_path_buf();
                rel.components().all(|c| matches!(c, Component::Normal(_))).then_some(rel)
            })?;
            Some(Kept { repo, rel, branch: None, merged: true })
        })
        .next();
    match kept {
        Some(kept) => read_kept(asked, &kept, max).map_err(|why| if rpc::ImageWhy::of(&why) == rpc::ImageWhy::Missing { refused(asked, rpc::IMAGE_MISSING) } else { why }),
        None => Err(refused(asked, rpc::IMAGE_MISSING)),
    }
}

/// Whether `ask.path` is a picture `shown` lets a screen have: one it names,
/// one right in a folder its conversation points at, one a line names by its
/// name alone, or one the designer studio named lately.
fn allows(home: &Path, shown: &Shown, ask: &ReadImage) -> bool {
    in_references(shown, &ask.path).is_some() || shown.paths.contains(&ask.path) || in_folder(shown, &ask.path) || said_by_name(shown, &ask.path) || crate::design::studio::given(home, &ask.squad, &ask.path)
}

/// A line that embeds a picture by its name alone, read against another
/// folder than the screen's: the same name said counts as said.
fn said_by_name(shown: &Shown, path: &str) -> bool {
    file_name(path).is_some_and(|name| shown.said.iter().any(|s| file_name(s) == Some(name)))
}

/// Answer `ask` from what the squad shows.
fn serve_from(home: &Path, shown: &Shown, ask: &ReadImage, max: Option<u32>, scratch: &[PathBuf]) -> Result<ImageRead, String> {
    // A reference picture: read against its references folder alone, so no
    // link inside it reaches anything outside it.
    if let Some(dir) = in_references(shown, &ask.path) {
        return read_cached(home, Path::new(&ask.path), std::slice::from_ref(dir), max);
    }
    let mut roots = shown.roots.clone();
    // A picture of a ticket's work the designer studio named lately (`crate::design::studio`).
    let given = crate::design::studio::given(home, &ask.squad, &ask.path);
    if given && let Some(dir) = Path::new(&ask.path).parent() {
        roots.push(dir.to_path_buf());
    }
    let named = said_by_name(shown, &ask.path);
    if !given && !shown.paths.contains(&ask.path) && !in_folder(shown, &ask.path) && !named {
        return Err(format!("{} isn't a picture {} shows", ask.path, ask.squad));
    }
    if shown.said.contains(&ask.path) || named {
        roots.extend(shown.projects.iter().cloned());
        roots.extend(scratch.iter().cloned());
    }
    let asked = Path::new(&ask.path);
    // Not where it was read against (a member named a file it saved in a
    // ticket's worktree): the newest picture of that name in the squad's folders.
    // Said in a ticket's worktree that went with its acceptance: the same place
    // in the repository it was merged into, before any search by name.
    let found = (std::fs::symlink_metadata(asked).is_err() && !shown.kept.contains_key(&ask.path))
        .then(|| merged_copy(home, &ask.squad, &shown.projects, asked).or_else(|| by_name(&roots, asked)))
        .flatten();
    let path = found.as_deref().unwrap_or(asked);
    match read_cached(home, path, &roots, max) {
        // Its worktree went with its acceptance: git still has it.
        Err(why) if std::fs::symlink_metadata(path).is_err() => match shown.kept.get(&ask.path) {
            Some(kept) => read_kept(path, kept, max),
            None => Err(why),
        },
        read => read,
    }
}

/// Where a picture said in a ticket's worktree is, now the worktree is gone:
/// the same place in the repository it was cut from — the squad's folder or a
/// project — once its work was merged there.
fn merged_copy(home: &Path, squad: &str, projects: &[PathBuf], asked: &Path) -> Option<PathBuf> {
    let image = asked.to_str()?;
    std::iter::once(crate::squad_home::path(home, squad))
        .chain(projects.iter().cloned())
        .find_map(|repo| in_worktree(image, &repo, &homes(home)).map(|rel| repo.join(rel)))
        .filter(|path| path.is_file())
}

/// A path's last part, if it has one.
fn file_name(path: &str) -> Option<&str> {
    Path::new(path).file_name().and_then(|n| n.to_str())
}

/// How deep, and through how many entries, a picture is looked for by name.
const BY_NAME_DEPTH: usize = 6;
const BY_NAME_ENTRIES: usize = 20_000;

/// The newest file named as `asked`'s last part under `roots` — never in
/// hidden folders or build output — if any.
fn by_name(roots: &[PathBuf], asked: &Path) -> Option<PathBuf> {
    let name = asked.file_name()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut left = BY_NAME_ENTRIES;
    let mut queue: std::collections::VecDeque<(PathBuf, usize)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if left == 0 {
                return best.map(|(_, p)| p);
            }
            left -= 1;
            let Ok(kind) = entry.file_type() else { continue };
            let entry_name = entry.file_name();
            if kind.is_dir() {
                let skip = entry_name.to_string_lossy().starts_with('.') || matches!(entry_name.to_str(), Some("target" | "node_modules" | ".git"));
                if !skip && depth + 1 < BY_NAME_DEPTH {
                    queue.push_back((entry.path(), depth + 1));
                }
            } else if kind.is_file() && entry_name == name {
                let at = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(b, _)| at > *b) {
                    best = Some((at, entry.path()));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Answer a `list_images`: the pictures right in a folder the squad's
/// conversation points at — inside its folder or a member's worktree, each
/// passing [`check`] — by name, at most [`LIST_MAX`].
pub fn list(home: &Path, ask: &ListImages) -> Result<ImageList, String> {
    let folder = markdown::lexical(&ask.folder, Path::new("/")).filter(|_| Path::new(ask.folder.trim()).is_absolute()).ok_or_else(|| format!("{}: give the folder's full path, without `..`", ask.folder))?;
    let key = folder.to_string_lossy().into_owned();
    let (shown, _) = shown_lately(home, &ask.squad, Instant::now(), |shown| shown.folders.contains(&key));
    if !shown.folders.contains(&key) {
        return Err(format!("{key} isn't a folder {} shows", ask.squad));
    }
    let real = folder.canonicalize().map_err(|_| format!("{key}: no such folder"))?;
    let roots: Vec<PathBuf> = shown.roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    if !roots.iter().any(|root| real.starts_with(root)) {
        return Err(format!("{key}: outside the members' worktrees and the squad's folder"));
    }
    let entries = std::fs::read_dir(&real).map_err(|_| format!("{key}: not a folder it can read"))?;
    let mut names: Vec<String> = entries.take(LIST_SCAN).filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| is_image_name(n) && !n.starts_with('.')).collect();
    names.sort_by_key(|n| n.to_lowercase());
    let images: Vec<String> = names.iter().map(|n| folder.join(n)).filter(|p| check(p, &shown.roots).is_ok()).map(|p| p.to_string_lossy().into_owned()).collect();
    let most = ask.max.map_or(LIST_MAX, |m| (m as usize).min(LIST_MAX));
    Ok(ImageList { folder: key, total: images.len() as u32, images: images.into_iter().take(most).collect() })
}

/// Folders a hand-in's source assets are kept in: shown after its work.
const ASSET_DIRS: [&str; 8] = ["public", "assets", "textures", "static", "src", "res", "resources", "images"];

/// Whether a picture reads as one of the project's source assets — a texture,
/// a static file — rather than the work handed in (`outputs/`, a render).
pub fn is_asset(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    !parts.contains(&"outputs") && parts[..parts.len().saturating_sub(1)].iter().any(|p| ASSET_DIRS.contains(&p.to_ascii_lowercase().as_str()))
}

/// What a picture is whatever size it comes in — `earth_day_2048.jpg` and
/// `earth_day_4096.jpg` are one — and the size it is in (0: none said).
fn variant(path: &str) -> (String, u32) {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut stem = stem.to_owned();
    let mut size = 0;
    if let Some(at) = stem.rfind('@').filter(|at| stem[at + 1..].strip_suffix('x').is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))) {
        size = stem[at + 1..stem.len() - 1].parse().unwrap_or(0);
        stem.truncate(at);
    } else if let Some(at) = stem.rfind(['_', '-']) {
        let tail = &stem[at + 1..];
        let number = |t: &str| (3..=5).contains(&t.len()) && t.chars().all(|c| c.is_ascii_digit());
        let pixels = tail.split_once('x').filter(|(w, h)| number(w) && number(h));
        if number(tail) || pixels.is_some() {
            size = pixels.map_or(tail, |(w, _)| w).parse().unwrap_or(0);
            stem.truncate(at);
        }
    }
    (format!("{dir}/{stem}.{}", ext.to_ascii_lowercase()), size)
}

/// A hand-in's pictures in the order they are worth a look: its work first,
/// as it came — what its member named, what is under `outputs/`, a render —
/// then the project's source assets ([`is_asset`]); a picture in several
/// sizes once, its biggest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Arranged {
    pub work: Vec<String>,
    pub assets: Vec<String>,
}

pub fn arrange(images: &[String]) -> Arranged {
    let mut kept: Vec<(String, String, u32)> = Vec::new();
    for image in images {
        let (key, size) = variant(image);
        match kept.iter_mut().find(|(_, k, _)| *k == key) {
            Some(slot) if size > slot.2 => *slot = (image.clone(), key, size),
            Some(_) => {}
            None => kept.push((image.clone(), key, size)),
        }
    }
    let (assets, work): (Vec<_>, Vec<_>) = kept.into_iter().map(|(image, ..)| image).partition(|i| is_asset(i));
    Arranged { work, assets }
}

/// What a hand-in shows: the pictures its member named, then the images its
/// branch changed (`changed`, relative to `worktree`) that pass [`check`] —
/// at most [`HAND_IN`].
pub fn hand_in(named: &[String], changed: &[String], worktree: &Path, roots: &[PathBuf]) -> Vec<String> {
    let mut out: Vec<String> = named.to_vec();
    let found: Vec<String> = changed.iter().filter(|f| is_image_name(f)).filter_map(|rel| check(&worktree.join(rel), roots).ok()).map(|real| real.to_string_lossy().into_owned()).collect();
    // Its work, then its assets; a picture in several sizes once.
    let arranged = arrange(&found);
    for real in arranged.work.into_iter().chain(arranged.assets) {
        if !out.iter().any(|o| *o == real || variant(o).0 == variant(&real).0) {
            out.push(real);
        }
    }
    out.truncate(HAND_IN);
    out
}

/// The count a hand-in's summary claims of the things it made to look at —
/// "5 drafts", "three options", the same in any language — and the word it counted: the
/// biggest such claim, from 2 up. One said "five drafts made" with one
/// there, and the PM told the person so (inhwadoen, 2026-11-28).
pub fn claimed_count(summary: &str) -> Option<(usize, String)> {
    const NUMBERS: [&str; 11] = ["", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    let nouns = crate::i18n::every("match.draft_words");
    let words: Vec<String> = summary.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).collect();
    let noun = |w: &str| nouns.iter().find(|n| !n.is_empty() && w.contains(&n.to_lowercase())).map(|n| (*n).to_owned());
    let mut best: Option<(usize, String)> = None;
    for (i, w) in words.iter().enumerate() {
        let digits: String = w.chars().take_while(char::is_ascii_digit).collect();
        let (n, rest) = match digits.parse::<usize>() {
            Ok(n) => (n, &w[digits.len()..]),
            Err(_) => match NUMBERS.iter().position(|x| !x.is_empty() && x == w) {
                Some(n) => (n, ""),
                None => continue,
            },
        };
        if !(2..=20).contains(&n) {
            continue;
        }
        let near = [Some(rest), words.get(i + 1).map(String::as_str), words.get(i + 2).map(String::as_str), i.checked_sub(1).and_then(|j| words.get(j)).map(String::as_str)];
        if let Some(found) = near.into_iter().flatten().find_map(noun)
            && best.as_ref().is_none_or(|(b, _)| n > *b)
        {
            best = Some((n, found));
        }
    }
    best
}

/// What shows the things a hand-in made: its distinct pictures (named and
/// changed, a picture in several sizes once) and the distinct links its
/// summary gives (a live preview each).
pub fn shown_count(pictures: &[String], summary: &str) -> usize {
    let mut keys: Vec<String> = pictures.iter().map(|p| variant(p).0).collect();
    keys.sort();
    keys.dedup();
    let mut links: Vec<&str> = summary.split_whitespace().filter(|w| w.contains("://")).map(|w| w.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '/')).collect();
    links.sort_unstable();
    links.dedup();
    keys.len() + links.len()
}

/// Pictures that were in `from` (a worktree whose work landed in `to`, the
/// squad's folder), where they are now.
pub fn moved(images: &[String], from: &Path, to: &Path) -> Vec<String> {
    images
        .iter()
        .map(|image| match Path::new(image).strip_prefix(from) {
            Ok(rest) => to.join(rest).to_string_lossy().into_owned(),
            Err(_) => image.clone(),
        })
        .collect()
}

/// Words a question names something to look at by, in the languages the
/// person may write in.
fn visual_words() -> &'static [&'static str] {
    crate::i18n::every("match.visual_words")
}

/// The word a tool's answer adds when a question names something to look at
/// — a logo, colours, a layout — yet shows no picture: the person would be
/// choosing blind. Only ever a word to the member; the question still goes.
pub fn nudge(questions: &[Question]) -> Option<&'static str> {
    if questions.iter().any(|q| q.images().next().is_some()) {
        return None;
    }
    let names_visuals = questions.iter().filter(|q| !q.options.is_empty()).any(|q| {
        let text = std::iter::once(q.question.as_str()).chain(std::iter::once(q.header.as_str())).chain(q.options.iter().flat_map(|c| [c.label.as_str(), c.description.as_str()])).collect::<Vec<_>>().join(" ").to_lowercase();
        visual_words().iter().any(|w| text.contains(w))
    });
    names_visuals.then_some(
        "This reads like a visual choice, yet no option shows a picture: the person is choosing blind. Render or mock up \
each option first (PNG, JPG, WebP, GIF or SVG, in your worktree or the squad's folder) and give each option its \
`images` — the person then sees them side by side. If you can make them now, do, and ask again with the pictures.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_a_hand_in_claims_is_read_and_set_beside_what_it_shows() {
        // inhwadoen, 2026-11-28: "5 drafts made", with one there.
        assert_eq!(claimed_count("옛 사진관 시안 5개를 만들었어요.").map(|c| c.0), Some(5));
        assert_eq!(claimed_count("Made 5 drafts of the old photo studio look.").map(|c| c.0), Some(5));
        assert_eq!(claimed_count("Three options for the hero, side by side.").map(|c| c.0), Some(3));
        assert_eq!(claimed_count("Fixed 2 bugs in the upload form and tested on 3 phones."), None, "no drafts claimed");
        assert_eq!(claimed_count("One draft, refined."), None, "one is no count to check");
        let one = vec!["/w/design/directions/t13-retro/mock-a-1440.png".to_owned(), "/w/design/directions/t13-retro/mock-a-390.png".to_owned()];
        assert_eq!(shown_count(&one, "5 drafts"), 1, "one draft at two widths");
        assert_eq!(shown_count(&one, "Drafts: https://x.equipe.page/?look=a https://x.equipe.page/?look=b https://x.equipe.page/?look=a"), 3);
    }
    use crate::protocol::decide::Choice;

    /// The daemon's own temp folders hold every test's files: none here.
    fn serve(home: &Path, ask: &ReadImage, cap: Option<u32>) -> Result<ImageRead, String> {
        serve_with(home, ask, cap, &[])
    }
    use std::os::unix::fs::symlink;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("equipe-visuals-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn png(path: &Path, w: u32, h: u32, alpha: bool) {
        if alpha {
            image::RgbaImage::from_pixel(w, h, image::Rgba([20, 90, 250, 0])).save(path).unwrap();
        } else {
            image::RgbImage::from_pixel(w, h, image::Rgb([20, 90, 250])).save(path).unwrap();
        }
    }

    fn decoded(read: &ImageRead) -> image::DynamicImage {
        use base64::Engine as _;
        image::load_from_memory(&base64::engine::general_purpose::STANDARD.decode(&read.data).unwrap()).unwrap()
    }

    #[test]
    fn a_reply_hears_of_each_picture_the_person_wont_see() {
        let home = dir("unseen");
        let work = home.join("worktrees/site/t16-1");
        std::fs::create_dir_all(work.join("logo")).unwrap();
        png(&work.join("logo/lockup.png"), 4, 4, false);
        let shown = format!("Here it is:\n\n![Logo]({}/logo/lockup.png)\n\n![Korean]({}/logo/lockup-ko.png)\n\n![Mark](logo/mark.png) ![site](https://example.com/a.png)", work.display(), work.display());
        let unseen = unseen(&home, "acme", &work, &shown);
        assert_eq!(unseen.len(), 2, "{unseen:?}");
        assert_eq!(unseen[0].0, format!("{}/logo/lockup-ko.png", work.display()));
        assert!(unseen[0].1.contains(rpc::IMAGE_MISSING), "{unseen:?}");
        assert_eq!(unseen[1].0, "logo/mark.png");
        assert!(unseen[1].1.contains("full path") && unseen[1].1.contains(&work.join("logo/mark.png").display().to_string()), "{unseen:?}");
        assert!(super::unseen(&home, "acme", &work, "No pictures here, only `![x](/nope.png)` in code.").is_empty());
    }

    #[test]
    fn only_a_picture_inside_the_worktree_or_the_squads_folder_is_given() {
        let root = dir("check");
        let (work, home, outside) = (root.join("work"), root.join("home"), root.join("outside"));
        for d in [&work, &home, &outside] {
            std::fs::create_dir_all(d.join("brand")).unwrap();
        }
        let roots = [work.clone(), home.clone()];
        png(&work.join("brand/a.png"), 4, 4, false);
        png(&home.join("logo.png"), 4, 4, false);
        png(&outside.join("secret.png"), 4, 4, false);
        std::fs::write(work.join("notes.txt"), "hi").unwrap();
        assert_eq!(check(&work.join("brand/a.png"), &roots).unwrap(), work.join("brand/a.png"));
        assert!(check(&home.join("logo.png"), &roots).is_ok());
        // Not a picture; outside; climbing out; relative; gone; a folder.
        assert!(check(&work.join("notes.txt"), &roots).unwrap_err().contains("not a picture"));
        assert!(check(&outside.join("secret.png"), &roots).unwrap_err().contains("outside"));
        assert!(check(&work.join("../outside/secret.png"), &roots).unwrap_err().contains("`..`"));
        assert!(check(Path::new("brand/a.png"), &roots).is_err(), "only absolute paths");
        assert!(check(&work.join("gone.png"), &roots).unwrap_err().contains("no such file"));
        std::fs::create_dir_all(work.join("dir.png")).unwrap();
        assert!(check(&work.join("dir.png"), &roots).unwrap_err().contains("not a file"));
        // Links: one out of the worktree, one to a file that isn't a picture, one that stays inside.
        symlink(outside.join("secret.png"), work.join("out.png")).unwrap();
        assert!(check(&work.join("out.png"), &roots).unwrap_err().contains("outside"), "a link is followed to where it goes");
        symlink(&outside, work.join("up")).unwrap();
        assert!(check(&work.join("up/secret.png"), &roots).unwrap_err().contains("outside"));
        symlink(work.join("notes.txt"), work.join("notes.png")).unwrap();
        assert!(check(&work.join("notes.png"), &roots).unwrap_err().contains("isn't a picture"));
        symlink(work.join("brand/a.png"), work.join("same.png")).unwrap();
        assert_eq!(check(&work.join("same.png"), &roots).unwrap(), work.join("brand/a.png"));
        // Too big.
        let big = std::fs::File::create(work.join("big.png")).unwrap();
        big.set_len(FILE_MAX + 1).unwrap();
        assert!(check(&work.join("big.png"), &roots).unwrap_err().contains("MB"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_path_a_member_gives_is_read_from_where_it_works() {
        let root = dir("resolve");
        let work = root.join("work");
        std::fs::create_dir_all(work.join("brand")).unwrap();
        png(&work.join("brand/a.png"), 4, 4, false);
        let roots = [work.clone()];
        let real = work.join("brand/a.png").to_string_lossy().into_owned();
        assert_eq!(resolve("brand/a.png", &work, &roots).unwrap(), real);
        assert_eq!(resolve("./brand/a.png", &work, &roots).unwrap(), real);
        assert_eq!(resolve(&format!("file://{real}"), &root, &roots).unwrap(), real);
        assert!(resolve("../work/brand/a.png", &work.join("brand"), &roots).unwrap_err().contains("`..`"));
        assert!(resolve_all(&["brand/a.png".into(), "brand/a.png".into()], &work, &roots, 4).unwrap().len() == 1, "the same one once");
        assert!(resolve_all(&vec!["brand/a.png".to_owned(); 5], &work, &roots, 4).unwrap_err().contains("At most 4"));
        assert!(resolve_all(&["brand/nope.png".into()], &work, &roots, 4).unwrap_err().contains("brand/nope.png"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_picture_goes_whole_or_as_a_thumbnail_and_bytes_must_be_what_the_name_says() {
        let root = dir("read");
        let roots = [root.clone()];
        png(&root.join("logo.png"), 1200, 600, true);
        let whole = read(&root.join("logo.png"), &roots, None).unwrap();
        assert_eq!((whole.mime.as_str(), whole.width, whole.height, whole.scaled), ("image/png", Some(1200), Some(600), false));
        let thumb = read(&root.join("logo.png"), &roots, Some(300)).unwrap();
        assert!(thumb.scaled && thumb.mime == "image/png", "transparency kept: {thumb:?}");
        assert_eq!((decoded(&thumb).width(), decoded(&thumb).height()), (300, 150));
        assert_eq!((thumb.width, thumb.height), (Some(1200), Some(600)), "the size it really is");
        // Opaque: a JPEG; small enough already: as it is.
        png(&root.join("photo.png"), 800, 800, false);
        assert_eq!(read(&root.join("photo.png"), &roots, Some(200)).unwrap().mime, "image/jpeg");
        assert!(!read(&root.join("photo.png"), &roots, Some(2000)).unwrap().scaled);
        // A text file named .png, and a PNG named .svg.
        std::fs::write(root.join("fake.png"), "not a picture").unwrap();
        assert!(read(&root.join("fake.png"), &roots, None).unwrap_err().contains("not a picture inside"));
        std::fs::copy(root.join("logo.png"), root.join("logo.svg")).unwrap();
        assert!(read(&root.join("logo.svg"), &roots, None).unwrap_err().contains("differ"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_svg_goes_as_it_is_unless_it_reaches_past_itself() {
        let root = dir("svg");
        let roots = [root.clone()];
        let drawn = r##"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><defs><circle id="d" r="2"/></defs><use href="#d"/></svg>"##;
        std::fs::write(root.join("e.svg"), drawn).unwrap();
        let read_svg = read(&root.join("e.svg"), &roots, Some(64)).unwrap();
        assert_eq!((read_svg.mime.as_str(), read_svg.width, read_svg.scaled), ("image/svg+xml", None, false));
        for bad in [
            r#"<svg><script>alert(1)</script></svg>"#,
            r#"<svg><image href="file:///etc/passwd"/></svg>"#,
            r#"<svg><image xlink:href="https://example.com/x.png"/></svg>"#,
            r#"<svg><foreignObject><div/></foreignObject></svg>"#,
            r#"<svg><style>@import url(http://x)</style></svg>"#,
        ] {
            std::fs::write(root.join("bad.svg"), bad).unwrap();
            assert!(read(&root.join("bad.svg"), &roots, None).is_err(), "{bad}");
        }
        std::fs::write(root.join("data.svg"), r#"<svg><image href="data:image/png;base64,AA=="/></svg>"#).unwrap();
        assert!(read(&root.join("data.svg"), &roots, None).is_ok(), "a picture inside itself is fine");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hand_in_shows_what_its_member_named_then_the_images_its_branch_changed() {
        let root = dir("hand-in");
        std::fs::create_dir_all(root.join("brand")).unwrap();
        for f in ["brand/a.png", "brand/b.png", "brand/c.webp"] {
            png(&root.join(f), 4, 4, false);
        }
        std::fs::rename(root.join("brand/c.webp"), root.join("brand/c.png")).unwrap();
        let p = |f: &str| root.join(f).to_string_lossy().into_owned();
        let named = vec![p("brand/b.png")];
        let changed = ["src/app.css".to_owned(), "brand/a.png".into(), "brand/b.png".into(), "brand/gone.png".into()];
        assert_eq!(hand_in(&named, &changed, &root, std::slice::from_ref(&root)), [p("brand/b.png"), p("brand/a.png")], "named first, once each; what is gone left out");
        let many: Vec<String> = (0..20).map(|_| "brand/a.png".to_owned()).collect();
        assert!(hand_in(&[], &many, &root, std::slice::from_ref(&root)).len() == 1);
        // Landed in the squad's folder: where they are now.
        let moved = moved(&[p("brand/a.png"), "/elsewhere/x.png".into()], &root, Path::new("/h/squads/acme/home"));
        assert_eq!(moved, ["/h/squads/acme/home/brand/a.png", "/elsewhere/x.png"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_screen_gets_only_what_the_squad_shows() {
        let home = dir("serve");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme");
        std::fs::create_dir_all(folder.join("brand")).unwrap();
        png(&folder.join("brand/a.png"), 40, 20, false);
        png(&folder.join("brand/other.png"), 4, 4, false);
        let shown_path = folder.join("brand/a.png").canonicalize().unwrap().to_string_lossy().into_owned();
        let choice = Choice { label: "A".into(), images: vec![shown_path.clone()], ..Default::default() };
        let set = crate::protocol::decide::QuestionSet {
            id: 1,
            session: 1,
            member: "designer".into(),
            ticket: None,
            questions: vec![Question { question: "Which logo?".into(), options: vec![choice, Choice { label: "B".into(), ..Default::default() }], ..Default::default() }],
            asked_at: 0,
            review: false,
            retro: None,
        };
        journal.set_questions(&[set]).unwrap();
        let ask = |path: &str, max| ReadImage { squad: "acme".into(), path: path.into(), max };
        let got = serve(&home, &ask(&shown_path, None), None).unwrap();
        assert_eq!(got.width, Some(40));
        let other = folder.join("brand/other.png").canonicalize().unwrap().to_string_lossy().into_owned();
        assert!(serve(&home, &ask(&other, None), None).unwrap_err().contains("isn't a picture"), "a picture in the folder no one shows");
        assert!(serve(&home, &ReadImage { squad: "zeta".into(), ..ask(&shown_path, None) }, None).is_err(), "another squad");
        assert!(serve(&home, &ReadImage { squad: "../acme".into(), ..ask(&shown_path, None) }, None).is_err());
        // A phone's cap holds whatever it asks.
        let capped = serve(&home, &ask(&shown_path, Some(4000)), Some(16)).unwrap();
        assert!(capped.scaled && decoded(&capped).width() <= 32, "never below the smallest, never above the cap asked: {capped:?}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_screen_gets_the_reference_pictures_of_a_squad_and_never_a_way_out_of_them() {
        let home = dir("refs");
        crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme");
        let refs = folder.join("design/references");
        std::fs::create_dir_all(refs.join("kpi-tile")).unwrap();
        png(&refs.join("kpi-tile/a.png"), 40, 20, false);
        png(&folder.join("brand-secret.png"), 5, 5, false);
        png(&folder.join("design/tokens-pic.png"), 5, 5, false);
        std::fs::write(refs.join("kpi-tile/notes.txt.png"), b"not a picture").unwrap();
        symlink(folder.join("brand-secret.png"), refs.join("kpi-tile/link.png")).unwrap();
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: None };
        let at = |p: &str| refs.join(p).to_string_lossy().into_owned();
        assert_eq!(serve(&home, &ask(&at("kpi-tile/a.png")), None).unwrap().width, Some(40));
        assert!(serve(&home, &ask(&at("kpi-tile/link.png")), None).is_err(), "a link to a picture elsewhere in the squad's folder");
        assert!(serve(&home, &ask(&at("kpi-tile/notes.txt.png")), None).is_err(), "bytes that are no picture");
        assert!(serve(&home, &ask(&at("kpi-tile/../../brand-secret.png")), None).is_err(), "no way up");
        assert_eq!(serve(&home, &ask(&folder.join("design/tokens-pic.png").to_string_lossy()), None).unwrap().width, Some(5), "a picture a note links, elsewhere in design/");
        assert!(serve(&home, &ask(&folder.join("brand-secret.png").to_string_lossy()), None).is_err(), "nothing beside design/");
        symlink(folder.join("brand-secret.png"), folder.join("design/out.png")).unwrap();
        assert!(serve(&home, &ask(&folder.join("design/out.png").to_string_lossy()), None).is_err(), "a link out of design/");
        assert!(serve(&home, &ReadImage { squad: "zeta".into(), ..ask(&at("kpi-tile/a.png")) }, None).is_err(), "another squad's ask");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_screen_gets_a_design_systems_pictures_and_no_file_but_a_picture_of_its_folder() {
        let home = dir("design");
        crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let design = crate::squad_home::path(&home, "acme").join("design");
        std::fs::create_dir_all(design.join("assets/logo")).unwrap();
        std::fs::write(design.join("tokens.json"), "{}").unwrap();
        png(&design.join("assets/logo/mark.png"), 20, 10, true);
        png(&design.join("loose.png"), 4, 4, false);
        png(&home.join("secret.png"), 4, 4, false);
        std::os::unix::fs::symlink(home.join("secret.png"), design.join("assets/logo/sneaky.png")).unwrap();
        let ask = |path: &Path| ReadImage { squad: "acme".into(), path: path.canonicalize().map_or_else(|_| path.to_string_lossy().into_owned(), |p| p.to_string_lossy().into_owned()), max: None };
        assert_eq!(serve(&home, &ask(&design.join("assets/logo/mark.png")), None).unwrap().width, Some(20));
        assert_eq!(serve(&home, &ask(&design.join("loose.png")), None).unwrap().width, Some(4), "the design folder's own pictures show to the References tab");
        for refused in [design.join("tokens.json"), home.join("secret.png"), design.join("assets/logo/sneaky.png")] {
            assert!(serve(&home, &ask(&refused), None).is_err(), "{}", refused.display());
        }
        let mut climbing = ask(&design.join("assets/logo/mark.png"));
        climbing.path = format!("{}/assets/logo/../logo/mark.png", design.display());
        assert!(serve(&home, &climbing, None).is_err(), "asked by another name, with `..`");
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A session of `squad` working in `cwd` that said `lines`.
    fn conversation(journal: &crate::journal::Journal, id: u64, cwd: &Path, lines: &[Entry]) {
        use crate::protocol::{Access, Engine};
        let record = crate::journal::SessionRecord { id, member: None, mode: None, engine: Engine::Claude, model: None, access: Access::EditFiles, cwd: cwd.to_owned(), repo: None, branch: None, base: None, engine_session: None, title: None, tokens: 0, open: true };
        journal.record_session(&record).unwrap();
        for line in lines {
            journal.append(id, line).unwrap();
        }
    }

    fn reply(text: &str) -> Entry {
        Entry::Reply { text: text.into() }
    }

    #[test]
    fn a_ticket_at_works_design_folder_shows_by_folder_without_listing_its_pictures() {
        let home = dir("studio-folders");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        // Its design folder a level down, in the project's own folder, as `design_of` finds it.
        let worktree = home.join("worktrees/acme.home/t1");
        let design = worktree.join("app/design");
        std::fs::create_dir_all(design.join("checks/home")).unwrap();
        for n in 0..50 {
            png(&design.join(format!("checks/home/{n}.png")), 8, 6, false);
        }
        png(&worktree.join("elsewhere.png"), 8, 6, false);
        let ticket: Ticket = serde_json::from_value(serde_json::json!({ "id": 0, "title": "Home", "body": "", "status": "review", "kind": "task", "depends_on": [], "owner": "designer", "created_by": "pm" })).unwrap();
        let id = journal.create_ticket(&ticket).unwrap();
        journal.set_ticket_work(id, &crate::journal::TicketWork { worktree: Some(worktree.clone()), ..Default::default() }).unwrap();
        let shown = shown(&home, "acme");
        assert!(shown.references.contains(&design), "{:?}", shown.references);
        assert!(!shown.paths.iter().any(|p| p.contains("checks/home")), "no picture of it listed one by one");
        let ask = |path: &Path| ReadImage { squad: "acme".into(), path: path.to_string_lossy().into_owned(), max: Some(64) };
        assert_eq!(serve(&home, &ask(&design.join("checks/home/7.png")), None).unwrap().width, Some(8));
        assert!(serve(&home, &ask(&worktree.join("elsewhere.png")), None).is_err(), "only inside its design folder");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_reply_shows_the_pictures_it_embeds_and_nothing_it_doesnt() {
        let home = dir("said");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let worktree = home.join("worktrees/photo-studio.home/t2-6ad338ba");
        let images = worktree.join("outputs/T-2 갤러리 디자인/images");
        std::fs::create_dir_all(&images).unwrap();
        for name in ["평면도.png", "배치도.png", "단면.png", "unsaid.png"] {
            png(&images.join(name), 40, 30, false);
        }
        std::fs::write(images.join("notes.txt"), "hi").unwrap();
        let outside = home.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        png(&outside.join("secret.png"), 4, 4, false);
        std::os::unix::fs::symlink(outside.join("secret.png"), images.join("link.png")).unwrap();
        let abs = images.join("평면도.png").to_string_lossy().into_owned();
        let text = format!(
            "시안입니다.\n\n![평면도]({abs})\n![배치도](outputs/T-2 갤러리 디자인/images/배치도.png \"A안\")\n![x]({}/secret.png)\n![l](outputs/T-2 갤러리 디자인/images/link.png)\n![t](outputs/T-2 갤러리 디자인/images/notes.txt)\n![up](../t2-6ad338ba/outputs/T-2 갤러리 디자인/images/단면.png)",
            outside.display()
        );
        conversation(&journal, 1, &worktree, &[Entry::User { text: "보여 주세요".into(), kept: Vec::new() }, reply(&text)]);
        let ask = |path: &Path| ReadImage { squad: "acme".into(), path: path.to_string_lossy().into_owned(), max: Some(64) };
        // Absolute, and relative to where the member works: given.
        assert_eq!(serve(&home, &ask(&images.join("평면도.png")), None).unwrap().width, Some(40));
        assert!(serve(&home, &ask(&images.join("배치도.png")), None).is_ok(), "relative, with spaces and a title");
        // Never said: refused, though it is right there.
        assert!(serve(&home, &ask(&images.join("unsaid.png")), None).unwrap_err().contains("isn't a picture"));
        // Said, but outside every root; a link out; not a picture; climbing.
        assert!(serve(&home, &ask(&outside.join("secret.png")), None).unwrap_err().contains("outside"));
        assert!(serve(&home, &ask(&images.join("link.png")), None).unwrap_err().contains("outside"), "a link is followed");
        assert!(serve(&home, &ask(&images.join("notes.txt")), None).is_err());
        assert!(serve(&home, &ask(&images.join("단면.png")), None).is_err(), "`..` is never read");
        let climbing = ReadImage { path: format!("{}/../t2-6ad338ba/outputs/T-2 갤러리 디자인/images/단면.png", worktree.display()), ..ask(&images) };
        assert!(serve(&home, &climbing, None).is_err());
        // Another squad's conversation names nothing of this one's.
        assert!(serve(&home, &ReadImage { squad: "zeta".into(), ..ask(&images.join("평면도.png")) }, None).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_reply_picture_in_one_of_the_squads_projects_or_a_scratch_folder_shows_and_nothing_else_there() {
        let home = dir("scratch");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let project = home.join("code/atinum-mcp");
        let scratch = home.join("tmp");
        let private = home.join("Pictures");
        for d in [&project, &scratch, &private] {
            std::fs::create_dir_all(d.join("docs")).unwrap();
        }
        journal.add_project(&project).unwrap();
        png(&project.join("docs/roadmap-erp.png"), 40, 30, false);
        png(&project.join("docs/unsaid.png"), 4, 4, false);
        png(&scratch.join("roadmap.png"), 40, 30, false);
        png(&private.join("passport.png"), 4, 4, false);
        let text = format!(
            "![ERP 로드맵]({})\n![r]({})\n![p]({})",
            project.join("docs/roadmap-erp.png").display(),
            scratch.join("roadmap.png").display(),
            private.join("passport.png").display()
        );
        conversation(&journal, 1, &home.join("squads/acme/home"), &[reply(&text)]);
        let ask = |path: &Path| ReadImage { squad: "acme".into(), path: path.to_string_lossy().into_owned(), max: Some(64) };
        let serve = |path: &Path| serve_with(&home, &ask(path), None, std::slice::from_ref(&scratch));
        // A reply's picture in one of the squad's projects, or in a scratch folder: shown.
        assert_eq!(serve(&project.join("docs/roadmap-erp.png")).unwrap().width, Some(40));
        assert_eq!(serve(&scratch.join("roadmap.png")).unwrap().width, Some(40));
        // Never said, though right there; said, but somewhere else of the person's.
        assert!(serve(&project.join("docs/unsaid.png")).unwrap_err().contains("isn't a picture"));
        let outside = serve(&private.join("passport.png")).unwrap_err();
        assert_eq!(rpc::ImageWhy::of(&outside), rpc::ImageWhy::Outside, "{outside}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_picture_named_alone_but_saved_in_a_tickets_worktree_still_shows() {
        let home = dir("byname");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let worktree = home.join("worktrees/acme.home/t194-6ae5d43d");
        let outputs = worktree.join("outputs/T-194 배포");
        std::fs::create_dir_all(&outputs).unwrap();
        png(&outputs.join("live-en.png"), 40, 30, false);
        let ticket = Ticket { extra: false, summary: None,
            id: 0,
            title: "배포".into(),
            body: "".into(),
            status: crate::protocol::TicketStatus::Review,
            kind: crate::protocol::TicketKind::Task,
            owner: Some("frontend".into()),
            assignee: Some("frontend".into()),
            project: None,
            depends_on: vec![],
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None, landing: false, plan: None, model: None,
            flow: None,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None, remaining: vec![],
            images: vec![],
            priority: Default::default(),
            rank: 0,
            updated_at: None,
            started_at: None,
            app: None,
        };
        let id = journal.create_ticket(&ticket).unwrap();
        journal.set_ticket_work(id, &crate::journal::TicketWork { worktree: Some(worktree.clone()), ..Default::default() }).unwrap();
        // The PM speaks from the squad's folder and names the picture alone.
        let desk = home.join("squads/acme/home");
        std::fs::create_dir_all(&desk).unwrap();
        conversation(&journal, 1, &desk, &[reply("라이브 화면이에요.\n![라이브 en](live-en.png)")]);
        let ask = |path: &Path| ReadImage { squad: "acme".into(), path: path.to_string_lossy().into_owned(), max: Some(64) };
        assert_eq!(serve(&home, &ask(&desk.join("live-en.png")), None).unwrap().width, Some(40), "found in the ticket's outputs");
        // A screen that read it against the project instead: the same name, said, shows too.
        assert_eq!(serve(&home, &ask(&home.join("code/site/live-en.png")), None).unwrap().width, Some(40));
        // A name never said gives nothing, though a file of it is there.
        png(&outputs.join("secret.png"), 4, 4, false);
        assert!(serve(&home, &ask(&desk.join("secret.png")), None).unwrap_err().contains("isn't a picture"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_picture_said_in_a_worktree_that_went_shows_from_where_it_was_merged() {
        let home = dir("merged-copy");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        // The ticket's worktree is gone with its acceptance; its outputs were merged into the squad's folder.
        let gone = home.join("worktrees/acme.home/t243-6ae63965/outputs/T-243 첫 화면 wow 3안/storyboard-A-ko.png");
        let desk = crate::squad_home::path(&home, "acme");
        let merged = desk.join("outputs/T-243 첫 화면 wow 3안");
        std::fs::create_dir_all(&merged).unwrap();
        png(&merged.join("storyboard-A-ko.png"), 40, 30, false);
        // Another file of that name, newer, elsewhere: a search by name alone would pick it.
        let other = desk.join("outputs/T-9 old");
        std::fs::create_dir_all(&other).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        png(&other.join("storyboard-A-ko.png"), 8, 8, false);
        conversation(&journal, 1, &desk, &[reply(&format!("3안이에요.\n![A안]({})", gone.display()))]);
        let ask = ReadImage { squad: "acme".into(), path: gone.to_string_lossy().into_owned(), max: Some(64) };
        assert_eq!(serve(&home, &ask, None).unwrap().width, Some(40), "the merged copy at the same place, not the newest of its name");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_folder_a_reply_points_at_lists_its_pictures_and_they_show() {
        let home = dir("folder");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let worktree = home.join("worktrees/photo-studio.home/t2-6ad338ba");
        let images = worktree.join("outputs/T-2 갤러리 디자인/images");
        std::fs::create_dir_all(images.join("sub")).unwrap();
        for n in 0..15 {
            png(&images.join(format!("{n:02}.png")), 4, 4, false);
        }
        png(&images.join("sub/deeper.png"), 4, 4, false);
        std::fs::write(images.join("readme.md"), "#").unwrap();
        std::fs::write(images.join(".hidden.png"), "x").unwrap();
        let elsewhere = worktree.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        png(&elsewhere.join("a.png"), 4, 4, false);
        let folder = images.to_string_lossy().into_owned();
        conversation(&journal, 1, &worktree, &[reply(&format!("이미지가 화면에 안 보이면 이 폴더를 열어 보세요: {folder}/"))]);
        let list_of = |folder: &str, max| list(&home, &ListImages { squad: "acme".into(), folder: folder.into(), max });
        let listed = list_of(&folder, None).unwrap();
        assert_eq!((listed.total, listed.images.len()), (15, LIST_MAX), "pictures only, at most twelve");
        assert_eq!(listed.images[0], format!("{folder}/00.png"));
        assert_eq!(list_of(&format!("{folder}/"), Some(3)).unwrap().images.len(), 3, "its slash, and fewer asked");
        // Each listed picture shows; one in a folder under it doesn't, nor one in a folder never named.
        let ask = |path: String| ReadImage { squad: "acme".into(), path, max: Some(32) };
        assert!(serve(&home, &ask(listed.images[11].clone()), None).is_ok());
        assert!(serve(&home, &ask(format!("{folder}/14.png")), None).is_ok(), "past the twelve, still in the folder");
        assert!(serve(&home, &ask(format!("{folder}/sub/deeper.png")), None).is_err());
        assert!(serve(&home, &ask(elsewhere.join("a.png").to_string_lossy().into_owned()), None).is_err());
        // A folder never named, one climbing, one relative.
        assert!(list_of(&elsewhere.to_string_lossy(), None).unwrap_err().contains("isn't a folder"));
        assert!(list_of(&format!("{folder}/../images"), None).is_err());
        assert!(list_of("outputs/images", None).is_err());
        // Named, but outside every root.
        let outside = home.join("outside/pics");
        std::fs::create_dir_all(&outside).unwrap();
        png(&outside.join("a.png"), 4, 4, false);
        conversation(&journal, 2, &home, &[reply(&format!("see {}/", outside.display()))]);
        assert!(list_of(&outside.to_string_lossy(), None).unwrap_err().contains("outside"));
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Run git in `dir`, as a test does.
    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A project with a ticket's branch whose worktree is gone: its pictures
    /// recorded where the worktree was. Returns the project and those paths.
    fn accepted_unmerged(home: &Path) -> (PathBuf, Vec<String>) {
        let project = home.join("code/gallery-y");
        std::fs::create_dir_all(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["config", "user.name", "T"]);
        git(&project, &["config", "user.email", "t@example.com"]);
        std::fs::write(project.join("README.md"), "#").unwrap();
        git(&project, &["add", "."]);
        git(&project, &["commit", "-qm", "start"]);
        let worktree = crate::worktree::worktrees_of(&project, home).join("t4-6ad33ac5");
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        git(&project, &["worktree", "add", "-q", "-b", "equipe/frontend-t4-6ad33ac5", &worktree.to_string_lossy()]);
        std::fs::create_dir_all(worktree.join("outputs")).unwrap();
        std::fs::create_dir_all(worktree.join("public/textures/earth")).unwrap();
        png(&worktree.join("outputs/T-4-globe.png"), 60, 30, false);
        png(&worktree.join("public/textures/earth/earth_day_2048.png"), 20, 10, false);
        std::fs::write(worktree.join("outputs/fake.png"), "not a picture").unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-qm", "T-4"]);
        let images = ["outputs/T-4-globe.png", "public/textures/earth/earth_day_2048.png", "outputs/fake.png"].map(|f| worktree.canonicalize().unwrap().join(f).to_string_lossy().into_owned()).to_vec();
        git(&project, &["worktree", "remove", "--force", &worktree.to_string_lossy()]);
        assert!(!worktree.exists());
        (project, images)
    }

    fn save_ticket(home: &Path, project: &Path, images: &[String], merged: Option<bool>, branch: Option<&str>) {
        let journal = crate::journal::Journal::for_squad(home, "acme").unwrap();
        let mut ticket = Ticket { extra: false, summary: None,
            id: 0,
            title: "Globe".into(),
            body: "".into(),
            status: crate::protocol::TicketStatus::Done,
            kind: crate::protocol::TicketKind::Code,
            owner: Some("frontend".into()),
            assignee: Some("frontend".into()),
            project: Some(project.to_owned()),
            depends_on: vec![],
            branch: branch.map(str::to_owned),
            worktree: None,
            execution: None,
            merged,
            off_main: None,
            design_qa: None, landing: false, plan: None, model: None,
            flow: None,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None, remaining: vec![],
            images: vec![],
            priority: Default::default(),
            rank: 0,
            updated_at: None,
            started_at: None,
            app: None,
        };
        ticket.id = journal.create_ticket(&ticket).unwrap();
        ticket.images = images.to_vec();
        journal.save_ticket(&ticket).unwrap();
    }

    #[test]
    fn an_accepted_tickets_pictures_come_from_its_branch_once_its_worktree_is_gone() {
        let home = dir("kept");
        let (project, images) = accepted_unmerged(&home);
        save_ticket(&home, &project, &images, Some(false), Some("equipe/frontend-t4-6ad33ac5"));
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: Some(32) };
        let globe = serve(&home, &ask(&images[0]), None).unwrap();
        assert_eq!((globe.width, globe.height, globe.scaled), (Some(60), Some(30), true), "from the branch, scaled as ever");
        assert!(serve(&home, &ask(&images[1]), None).is_ok());
        // The type is still checked on what git holds.
        assert!(serve(&home, &ask(&images[2]), None).unwrap_err().contains("not a picture inside"));
        // A path of that worktree the ticket never recorded: refused, though the branch has it.
        let readme = images[0].replace("outputs/T-4-globe.png", "README.md");
        assert!(serve(&home, &ask(&readme), None).unwrap_err().contains("isn't a picture"));
        let unrecorded = images[0].replace("T-4-globe", "T-4-other");
        assert!(serve(&home, &ask(&unrecorded), None).unwrap_err().contains("isn't a picture"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_merged_tickets_pictures_come_from_main_or_the_checkout_and_a_missing_one_says_so() {
        let home = dir("merged");
        let (project, images) = accepted_unmerged(&home);
        git(&project, &["merge", "-q", "--no-ff", "-m", "T-4", "equipe/frontend-t4-6ad33ac5"]);
        git(&project, &["branch", "-q", "-D", "equipe/frontend-t4-6ad33ac5"]);
        let mut recorded = images.clone();
        recorded.push(images[0].replace("T-4-globe", "T-4-gone"));
        save_ticket(&home, &project, &recorded, Some(true), None);
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: None };
        assert_eq!(serve(&home, &ask(&recorded[0]), None).unwrap().width, Some(60), "the checkout's file");
        // Gone from the checkout, still on main.
        std::fs::remove_file(project.join("outputs/T-4-globe.png")).unwrap();
        assert_eq!(serve(&home, &ask(&recorded[0]), None).unwrap().width, Some(60), "main's");
        let missing = serve(&home, &ask(&recorded[3]), None).unwrap_err();
        assert_eq!(rpc::ImageWhy::of(&missing), rpc::ImageWhy::Missing, "{missing}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_picture_never_committed_is_still_given_once_its_worktree_is_gone() {
        let home = dir("handin-kept");
        let (project, images) = accepted_unmerged(&home);
        // Saved beside the work, never committed: in the worktree alone.
        let worktree = crate::worktree::worktrees_of(&project, &home).join("t4-6ad33ac5");
        git(&project, &["worktree", "add", "-q", &worktree.to_string_lossy(), "equipe/frontend-t4-6ad33ac5"]);
        std::fs::create_dir_all(worktree.join("handin-shots")).unwrap();
        png(&worktree.join("handin-shots/c-390-menus.png"), 39, 84, false);
        let shot = worktree.canonicalize().unwrap().join("handin-shots/c-390-menus.png").to_string_lossy().into_owned();
        let never_kept = shot.replace("c-390-menus", "c-390-footer");
        png(Path::new(&never_kept), 10, 10, false);
        let recorded = vec![images[0].clone(), shot.clone(), never_kept.clone()];
        // Handed in: kept. The other one is as a hand-in from before equipe kept them.
        assert_eq!(keep::ticket(&home, "acme", 1, std::slice::from_ref(&shot)), 1);
        git(&project, &["worktree", "remove", "--force", &worktree.to_string_lossy()]);
        git(&project, &["merge", "-q", "--no-ff", "-m", "T-4", "equipe/frontend-t4-6ad33ac5"]);
        git(&project, &["branch", "-q", "-D", "equipe/frontend-t4-6ad33ac5"]);
        save_ticket(&home, &project, &recorded, Some(true), None);
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: None };
        assert_eq!(serve(&home, &ask(&recorded[0]), None).unwrap().width, Some(60), "the merged checkout's");
        let read = serve(&home, &ask(&shot), None).unwrap();
        assert_eq!((read.width, read.height), (Some(39), Some(84)), "the copy kept at its hand-in");
        let gone = serve(&home, &ask(&never_kept), None).unwrap_err();
        assert_eq!(rpc::ImageWhy::of(&gone), rpc::ImageWhy::Missing, "{gone}");
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A waiting decision of `member`'s whose options show `images`, one each.
    fn decision(images: &[String]) -> crate::protocol::decide::QuestionSet {
        let options = images.iter().enumerate().map(|(n, image)| Choice { label: format!("{n}"), images: vec![image.clone()], ..Default::default() }).collect();
        crate::protocol::decide::QuestionSet {
            id: 7,
            session: 1,
            member: "designer".into(),
            ticket: None,
            questions: vec![Question { question: "Which layout?".into(), options, ..Default::default() }],
            asked_at: 0,
            review: false,
            retro: None,
        }
    }

    #[test]
    fn a_slow_look_at_what_a_squad_shows_is_trusted_longer_but_not_for_long() {
        assert_eq!(trusted_for(Duration::from_millis(40)), SHOWN_FOR);
        assert_eq!(trusted_for(Duration::from_secs(10)), Duration::from_secs(20));
        assert_eq!(trusted_for(Duration::from_secs(90)), SHOWN_AT_MOST);
    }

    #[test]
    fn a_tickets_design_qa_crops_show_without_a_look_at_the_whole_board() {
        let home = dir("ticket-fast");
        let crops = home.join("squads/acme/design-qa/T-9/crops");
        std::fs::create_dir_all(&crops).unwrap();
        png(&crops.join("change-0.png"), 66, 39, true);
        let image = crops.join("change-0.png").to_string_lossy().into_owned();
        let (project, _) = accepted_unmerged(&home);
        save_ticket(&home, &project, std::slice::from_ref(&image), Some(true), None);
        let ask = ReadImage { squad: "acme".into(), path: image.clone(), max: Some(64) };
        let got = named_picture(&home, &ask, Some(64)).expect("a ticket names it").unwrap();
        assert_eq!(got.width, Some(66));
        // The full look gives it too: design QA's folder is the squad's.
        assert_eq!(serve_from(&home, &shown(&home, "acme"), &ask, Some(64), &[]).unwrap().width, Some(66));
        // A file beside it no ticket names: not by this way.
        png(&crops.join("change-1.png"), 4, 4, false);
        let other = ReadImage { path: crops.join("change-1.png").to_string_lossy().into_owned(), ..ask };
        assert!(named_picture(&home, &other, None).is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_big_squads_card_pictures_answer_at_once() {
        let home = dir("big-squad");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme");
        std::fs::create_dir_all(folder.join("outputs")).unwrap();
        png(&folder.join("outputs/a.png"), 40, 20, false);
        std::fs::create_dir_all(home.join("squads/acme/design-qa/T-1/crops")).unwrap();
        png(&home.join("squads/acme/design-qa/T-1/crops/change-0.png"), 30, 20, false);
        let a = folder.join("outputs/a.png").to_string_lossy().into_owned();
        let crop = home.join("squads/acme/design-qa/T-1/crops/change-0.png").to_string_lossy().into_owned();
        // A board of thousands of tickets, each with pictures of its own, and long notes.
        {
            let j = &journal;
            for n in 0..2000 {
                let ticket = Ticket { extra: false, summary: None, id: 0, title: format!("T {n}"), body: "x".repeat(2000), status: crate::protocol::TicketStatus::Done, kind: crate::protocol::TicketKind::Code, owner: None, assignee: None, project: None, depends_on: vec![], branch: None, worktree: None, execution: None, merged: Some(true), off_main: None, design_qa: None, landing: false, plan: None, model: None, flow: None, created_by: "pm".into(), note: Some("y".repeat(4000)), asks: vec![], label: None, remaining: vec![], images: vec![], priority: Default::default(), rank: 0, updated_at: None, started_at: None, app: None };
                let id = j.create_ticket(&ticket).unwrap();
                let images = if n == 1999 { vec![crop.clone()] } else { vec![format!("/gone/{n}/shot.png")] };
                j.save_ticket(&Ticket { id, images, ..ticket }).unwrap();
            }
        }
        journal.set_questions(&[decision(std::slice::from_ref(&a))]).unwrap();
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: Some(64) };
        for path in [&a, &crop] {
            let at = Instant::now();
            assert!(serve(&home, &ask(path), None).is_ok(), "{path}");
            assert!(at.elapsed() < Duration::from_secs(1), "{path}: {:?}", at.elapsed());
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_decisions_picture_comes_from_the_decisions_alone_and_nothing_else_does() {
        let home = dir("decision-fast");
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        let folder = crate::squad_home::path(&home, "acme");
        std::fs::create_dir_all(folder.join("outputs")).unwrap();
        png(&folder.join("outputs/a.png"), 40, 20, false);
        png(&folder.join("outputs/b.png"), 4, 4, false);
        let a = folder.join("outputs/a.png").to_string_lossy().into_owned();
        let b = folder.join("outputs/b.png").to_string_lossy().into_owned();
        journal.set_questions(&[decision(std::slice::from_ref(&a))]).unwrap();
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: Some(64) };
        // Given without working out all the squad shows.
        assert_eq!(named_picture(&home, &ask(&a), Some(64)).unwrap().unwrap().width, Some(40));
        assert!(named_picture(&home, &ask(&b), Some(64)).is_none(), "no decision names it: the full look decides");
        assert!(serve(&home, &ask(&b), None).unwrap_err().contains("isn't a picture"));
        assert!(named_picture(&home, &ReadImage { squad: "../acme".into(), ..ask(&a) }, None).is_none());
        // Named by a decision, but a link out of every root: refused all the same.
        let outside = home.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        png(&outside.join("secret.png"), 4, 4, false);
        symlink(outside.join("secret.png"), folder.join("outputs/link.png")).unwrap();
        let link = folder.join("outputs/link.png").to_string_lossy().into_owned();
        journal.set_questions(&[decision(&[a.clone(), link.clone()])]).unwrap();
        assert!(serve(&home, &ask(&link), None).is_err());
        // Gone from disk with nothing else holding it: said plainly.
        std::fs::remove_file(folder.join("outputs/a.png")).unwrap();
        let gone = named_picture(&home, &ask(&a), None).unwrap().unwrap_err();
        assert_eq!(rpc::ImageWhy::of(&gone), rpc::ImageWhy::Missing, "{gone}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_decisions_picture_in_a_worktree_that_went_comes_from_where_its_work_landed() {
        let home = dir("decision-moved");
        let (project, images) = accepted_unmerged(&home);
        git(&project, &["merge", "-q", "--no-ff", "-m", "T-4", "equipe/frontend-t4-6ad33ac5"]);
        let journal = crate::journal::Journal::for_squad(&home, "acme").unwrap();
        journal.add_project(&project).unwrap();
        let named = vec![images[0].clone(), images[0].replace("T-4-globe", "T-4-never")];
        journal.set_questions(&[decision(&named)]).unwrap();
        let ask = |path: &str| ReadImage { squad: "acme".into(), path: path.into(), max: None };
        assert_eq!(serve(&home, &ask(&named[0]), None).unwrap().width, Some(60), "the checkout's copy");
        std::fs::remove_file(project.join("outputs/T-4-globe.png")).unwrap();
        assert_eq!(serve(&home, &ask(&named[0]), None).unwrap().width, Some(60), "main's, in git");
        let missing = serve(&home, &ask(&named[1]), None).unwrap_err();
        assert_eq!(rpc::ImageWhy::of(&missing), rpc::ImageWhy::Missing, "{missing}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_hand_in_shows_its_work_before_its_assets_and_each_asset_once() {
        let at = |f: &str| format!("/w/t4/{f}");
        let images: Vec<String> = [
            "public/textures/earth/earth_day_4096.jpg",
            "outputs/T-4-globe.png",
            "public/textures/earth/earth_day_2048.jpg",
            "public/textures/earth/earth_night_2048.jpg",
            "public/textures/earth/earth_night_4096.jpg",
            "outputs/T-4-flying.png",
            "src/assets/logo@2x.png",
            "src/assets/logo.png",
        ]
        .map(at)
        .to_vec();
        let arranged = arrange(&images);
        assert_eq!(arranged.work, [at("outputs/T-4-globe.png"), at("outputs/T-4-flying.png")]);
        assert_eq!(arranged.assets, [at("public/textures/earth/earth_day_4096.jpg"), at("public/textures/earth/earth_night_4096.jpg"), at("src/assets/logo@2x.png")], "the biggest of each");
        assert!(!is_asset("/w/t4/outputs/textures/a.png") && is_asset("/w/t4/static/a.png") && !is_asset("/w/t4/a.png"));
        assert_eq!(variant("/w/a_1024x768.png"), ("/w/a.png".to_owned(), 1024));
        assert_eq!(variant("/w/plan-2.png").1, 0, "a number that's no size stays");
    }

    #[test]
    fn a_visual_question_without_pictures_gets_a_word_to_the_member() {
        let q = |question: &str, labels: &[&str]| Question {
            question: question.into(),
            options: labels.iter().map(|l| Choice { label: (*l).into(), ..Default::default() }).collect(),
            ..Default::default()
        };
        let logo = q("로고 마스터는 어느 안으로 할까요?", &["e. + 파란 원 점 (추천)", "e. 회색 점 유지"]);
        let text = nudge(std::slice::from_ref(&logo)).unwrap();
        assert!(text.contains("`images`") && text.contains("Render or mock up"), "{text}");
        assert!(nudge(&[q("Which colour palette?", &["Warm", "Cool"])]).is_some());
        assert!(nudge(&[q("Which database?", &["Postgres", "SQLite"])]).is_none());
        assert!(nudge(&[q("주문 검색을 넣을까요?", &["네", "아니요"])]).is_none(), "검색 is no colour");
        assert!(nudge(&[q("Which logo file name?", &[])]).is_none(), "nothing to pick from: nothing to show");
        let mut shown = logo;
        shown.options[0].images = vec!["/w/a.png".into()];
        assert!(nudge(&[shown]).is_none());
    }
}
