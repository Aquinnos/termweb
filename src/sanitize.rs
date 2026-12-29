/// Removes terminal-hostile control characters from untrusted network text.
///
/// Strips ESC, C0 (`U+0000..=U+001F`), DEL (`U+007F`), C1 (`U+0080..=U+009F`),
/// and bidirectional text control characters (`U+202A..=U+202E`, `U+2066..=U+2069`).
/// Preserves `\n` and expands `\t` to spaces.
pub fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if is_forbidden_control(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Sanitizes single-line untrusted text (titles, URLs, error messages, status lines).
///
/// Strips the same control and bidirectional characters as [`sanitize_text`],
/// and replaces `\n` and `\t` with a single space so single-line widgets cannot break.
pub fn sanitize_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\n' | '\t' => out.push(' '),
            c if is_forbidden_control(c) => {}
            c => out.push(c),
        }
    }
    out
}

fn is_forbidden_control(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x0000..=0x001F
            | 0x007F
            | 0x0080..=0x009F
            | 0x202A..=0x202E
            | 0x2066..=0x2069
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_esc_and_c0_controls() {
        let input = "hello\x1b[31mred\x1b[0m\x00\x07\x08\rworld\x1f";
        assert_eq!(sanitize_text(input), "hello[31mred[0mworld");
    }

    #[test]
    fn preserves_newline_and_expands_tab_in_text() {
        let input = "line1\n\tline2\r\nline3";
        assert_eq!(sanitize_text(input), "line1\n    line2\nline3");
    }

    #[test]
    fn flattens_newline_and_tab_in_inline() {
        let input = "Title\nwith\ttab\x1b[2J";
        assert_eq!(sanitize_inline(input), "Title with tab[2J");
    }

    #[test]
    fn strips_del_and_c1_controls() {
        let input = "a\x7fb\u{0080}c\u{009b}31md\u{009f}e";
        assert_eq!(sanitize_text(input), "abc31mde");
    }

    #[test]
    fn strips_bidi_override_and_isolate_controls() {
        let input = "safe\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}text";
        assert_eq!(sanitize_text(input), "safetext");
    }

    #[test]
    fn keeps_polish_and_normal_unicode() {
        let input = "Zażółć gęślą jaźń — 100% OK!";
        assert_eq!(sanitize_text(input), input);
        assert_eq!(sanitize_inline(input), input);
    }
}
