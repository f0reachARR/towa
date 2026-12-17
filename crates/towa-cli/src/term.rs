//! Strings from a machine or a server, made safe to print on a terminal: a control character
//! in them (ESC above all) could move the cursor, rewrite what was printed, retitle the window
//! or talk to the terminal itself. Raw exec output is not passed through here: a terminal
//! session is what it is for.

fn escaped(s: &str, keep: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() && !keep(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// A message: control characters escaped, but newlines and tabs kept.
pub fn text(s: &str) -> String {
    escaped(s, |c| c == '\n' || c == '\t')
}

/// One word (an ID, a code, a URL): every control character escaped.
pub fn word(s: &str) -> String {
    escaped(s, |_| false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_spelled_out() {
        assert_eq!(text("a\x1b]0;x\x07b\n\tc"), "a\\u{1b}]0;x\\u{7}b\n\tc");
        assert_eq!(word("id\n\x1b[2J"), "id\\u{a}\\u{1b}[2J");
        // C1 (the 8-bit CSI) and DEL too; other text as it is.
        assert_eq!(word("\u{9b}31m\u{7f}é"), "\\u{9b}31m\\u{7f}é");
    }
}
