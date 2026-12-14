//! Text from session files, made safe to print on a terminal.

use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;

const ESC: char = '\u{1b}';
const BEL: char = '\u{07}';

/// `text` without terminal escape sequences and other control characters, so
/// that what an agent or a tool wrote into a session cannot drive the
/// terminal hopback prints on: no window title, clipboard or cursor changes.
/// Newlines and tabs stay.
///
/// Whatever the sequences look like, the result holds no control character
/// but those two. Reading the sequences only removes the text that belongs
/// to them, such as the `[31m` of a colour change.
pub fn printable(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_unsafe) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ESC => skip_escape(&mut chars),
            // The one-character forms of `ESC [` and of the string starters.
            '\u{9b}' => skip_control_sequence(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            c if is_unsafe(c) => {}
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn is_unsafe(c: char) -> bool {
    c.is_control() && c != '\n' && c != '\t'
}

/// What follows an escape character.
fn skip_escape(chars: &mut Peekable<Chars>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            skip_control_sequence(chars);
        }
        // Operating system command, device control, and the other strings.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_string(chars);
        }
        // A short sequence: any intermediate characters, then one final.
        _ => {
            while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
            chars.next_if(|c| ('0'..='~').contains(c));
        }
    }
}

/// Parameters and intermediates, then the final character: `31m`, `2J`.
fn skip_control_sequence(chars: &mut Peekable<Chars>) {
    while chars.next_if(|c| (' '..='?').contains(c)).is_some() {}
    chars.next_if(|c| ('@'..='~').contains(c));
}

/// A string such as a window title, up to its terminator. A string that is
/// never closed ends at the line's end, so it cannot swallow the rest of a
/// conversation.
fn skip_string(chars: &mut Peekable<Chars>) {
    while let Some(c) = chars.peek().copied() {
        match c {
            '\n' => return,
            BEL | '\u{9c}' => {
                chars.next();
                return;
            }
            ESC => {
                chars.next();
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {
                chars.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_borrowed_unchanged() {
        let text = "fix the tests\n\tindented, Привет, 修复 🙂";
        assert!(matches!(printable(text), Cow::Borrowed(t) if t == text));
    }

    #[test]
    fn colour_and_cursor_sequences_are_removed_whole() {
        assert_eq!(printable("\u{1b}[31mred\u{1b}[0m text"), "red text");
        assert_eq!(printable("a\u{1b}[2J\u{1b}[1;1Hb"), "ab");
        assert_eq!(printable("a\u{9b}31mb"), "ab");
    }

    #[test]
    fn window_title_and_clipboard_strings_are_removed_whole() {
        assert_eq!(printable("a\u{1b}]0;PWNED\u{07}b"), "ab");
        assert_eq!(printable("a\u{1b}]52;c;aGVsbG8=\u{1b}\\b"), "ab");
        assert_eq!(printable("a\u{9d}0;title\u{9c}b"), "ab");
        assert_eq!(printable("a\u{1b}Pq#0;2;0;0;0\u{1b}\\b"), "ab");
    }

    #[test]
    fn an_unclosed_string_ends_with_its_line() {
        assert_eq!(
            printable("a\u{1b}]0;never closed\nnext line"),
            "a\nnext line"
        );
    }

    #[test]
    fn other_control_characters_are_dropped() {
        assert_eq!(
            printable("a\u{07}b\rc\u{08}d\u{00}e\u{7f}f\u{85}g"),
            "abcdefg"
        );
        assert_eq!(printable("a\u{1b}cb"), "ab");
        assert_eq!(printable("a\u{1b}(Bb"), "ab");
        assert_eq!(printable("ends with escape\u{1b}"), "ends with escape");
    }

    #[test]
    fn the_result_never_holds_a_control_character() {
        let nasty = [
            "\u{1b}",
            "\u{1b}[",
            "\u{1b}]",
            "\u{1b}[\u{1b}]0;x\u{07}",
            "\u{1b}]\u{1b}[31m\u{07}\u{07}",
            "\u{9b}\u{9d}\u{90}x\u{1b}",
            "\u{1b}\u{1b}\u{1b}[[[m",
        ];
        for a in nasty {
            for b in nasty {
                let text = format!("x{a}y{b}z\nw");
                let clean = printable(&text);
                assert!(!clean.chars().any(is_unsafe), "{text:?} became {clean:?}");
            }
        }
    }
}
