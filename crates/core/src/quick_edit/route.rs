//! Which of the person's messages may go to the quick-edit lane, decided by
//! code, not by a model call. Conservative on purpose: a message goes to the
//! lane only when it is short, asks for a change to something that can be
//! seen (copy, a colour, an image, spacing, a small section), and says nothing
//! of what costs more to get wrong (sign-in, payments, data, a new page, a bug).
//! Everything else goes the path it goes today. The builder may still hand a
//! request over once it sees the code; it can never take one the router turned
//! away.
//!
//! The words are matched in every language equipe speaks (`quick_edit.*_words`
//! in the locale files), whichever the screen is in: a person may write in
//! another language than their screen's.

/// Where a message goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// The quick-edit lane.
    Quick,
    /// The path it goes today, and why (for the record).
    Fuller(&'static str),
}

/// At most this many characters (a few sentences): a longer message is a brief, not an edit.
pub const MAX_CHARS: usize = 400;
/// At most this many non-empty lines: a list of changes is several requests.
pub const MAX_LINES: usize = 4;

/// Where `text`, the person's own message, goes. `attachments`: how many files
/// came with it that are not pictures (a picture may be the image to swap in).
pub fn route(text: &str, attachments: usize) -> Route {
    route_with(text, attachments, crate::i18n::every("quick_edit.visible_words"), crate::i18n::every("quick_edit.risky_words"), crate::i18n::every("quick_edit.broad_words"))
}

fn route_with(text: &str, attachments: usize, visible: &[&str], risky: &[&str], broad: &[&str]) -> Route {
    let text = text.trim();
    if text.is_empty() {
        return Route::Fuller("empty");
    }
    if attachments > 0 {
        return Route::Fuller("files");
    }
    if text.chars().count() > MAX_CHARS {
        return Route::Fuller("long");
    }
    if text.lines().filter(|l| !l.trim().is_empty()).count() > MAX_LINES {
        return Route::Fuller("several");
    }
    // Code, a stack trace or a command: someone debugging, not a visible edit.
    if text.contains("```") || text.contains("Traceback") || text.contains("    at ") {
        return Route::Fuller("code");
    }
    if says(text, broad) {
        return Route::Fuller("broad");
    }
    if says(text, risky) {
        return Route::Fuller("risky");
    }
    if !says(text, visible) {
        return Route::Fuller("not_visible");
    }
    Route::Quick
}

/// Whether `text` says any of `words` (lower case): at the start of a word in
/// scripts with spaces, anywhere in those without (CJK).
pub fn says(text: &str, words: &[&str]) -> bool {
    let lower = text.to_lowercase();
    words.iter().any(|w| {
        let w = w.trim();
        if w.is_empty() {
            return false;
        }
        let spaced = w.chars().next().is_some_and(|c| c.is_ascii() || is_latin(c));
        if !spaced {
            return lower.contains(w);
        }
        lower.match_indices(w).any(|(at, _)| {
            let before_ok = at == 0 || !lower[..at].chars().next_back().is_some_and(char::is_alphanumeric);
            // Whole words for short ones ("map" is not "mapping"; "data" is not "database", listed on its own).
            let end = at + w.len();
            let after_ok = w.chars().count() > 5 || end >= lower.len() || !lower[end..].chars().next().is_some_and(char::is_alphanumeric) || plural(&lower[end..]);
            before_ok && after_ok
        })
    })
}

/// "buttons", "colours": a short word's plural still counts.
fn plural(rest: &str) -> bool {
    let mut chars = rest.chars();
    matches!(chars.next(), Some('s')) && !chars.next().is_some_and(char::is_alphanumeric)
}

fn is_latin(c: char) -> bool {
    matches!(c, '\u{00C0}'..='\u{024F}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str) -> Route {
        route(text, 0)
    }

    #[test]
    fn a_short_visible_change_goes_to_the_lane() {
        for text in [
            "On my studio site, could the big heading say \"Find your class\" instead of the studio name, and could the Book button be a warm orange instead of green?",
            "Make the class cards have a bit more space between them and rounder corners.",
            "Change the footer text to 'Questions? Email hello@willowyoga.com'",
            "Swap the photo at the top for a picture of the garden",
            "¿Puedes cambiar la frase debajo del título por 'Clases pequeñas, mucha calma.'?",
            "Ändere bitte die Farbe des Buttons zu Blau",
            "버튼 색을 파란색으로 바꿔 주세요",
            "把标题改成“欢迎光临”",
            "ボタンの色を青にしてください",
            "fix the typo in the heading",
        ] {
            assert_eq!(r(text), Route::Quick, "{text}");
        }
    }

    #[test]
    fn anything_riskier_or_broader_keeps_the_fuller_path() {
        for (text, why) in [
            ("Add a login page so members can see their bookings", "risky"),
            ("Change the button colour and make the form save to the database", "risky"),
            ("The booking button doesn't work", "broad"),
            ("Add a checkout with Stripe", "risky"),
            ("Redesign the whole site in a darker style", "broad"),
            ("Why is the heading green?", "broad"),
            ("Hi! How are you?", "not_visible"),
            ("Thanks, looks great", "not_visible"),
            ("로그인 버튼 색 바꿔줘", "risky"),
            ("Ajoute une nouvelle page pour les tarifs", "broad"),
        ] {
            assert_eq!(r(text), Route::Fuller(why), "{text}");
        }
        assert_eq!(route("Use this logo", 1), Route::Fuller("files"));
        assert_eq!(r(&"Change the heading colour. ".repeat(20)), Route::Fuller("long"));
        assert_eq!(r("Change the heading text\nand the button\nand the footer\nand the logo\nand the photo"), Route::Fuller("several"));
    }

    #[test]
    fn words_match_at_word_starts_and_whole_short_words() {
        assert!(says("the buttons look off", &["button"]));
        assert!(!says("update the heading", &["data"]));
        assert!(!says("a sitemap", &["map"]));
        assert!(says("show a map", &["map"]));
        assert!(says("버튼 색", &["색"]));
    }
}
