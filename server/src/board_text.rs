//! Rules for board text (stage M1e): every text field the board API accepts is checked here
//! before the store call, and a refused character is a 422 naming the field.
//!
//! Refused: C0 and C1 control characters except newline and tab (DEL included), Unicode tag
//! characters (U+E0000-U+E007F: invisible text an agent would still read), and bidirectional
//! controls (U+202A-U+202E, U+2066-U+2069, U+200E, U+200F, U+061C: text that displays in
//! another order than it reads). The zero-width joiner and variation selectors stay allowed,
//! because emoji are built from them.

/// Why a character is refused, or None when it is allowed.
pub fn refused_class(c: char) -> Option<&'static str> {
    let u = c as u32;
    match u {
        0x0A | 0x09 => None,
        0x00..=0x1F | 0x7F => Some("a control character"),
        0x80..=0x9F => Some("a control character"),
        0xE0000..=0xE007F => Some("a Unicode tag character"),
        0x202A..=0x202E | 0x2066..=0x2069 | 0x200E | 0x200F | 0x061C => {
            Some("a bidirectional control character")
        }
        _ => None,
    }
}

/// Check one text field: Err names the field, the class and the position (in characters).
pub fn check(field: &str, text: &str) -> Result<(), String> {
    for (i, c) in text.chars().enumerate() {
        if let Some(class) = refused_class(c) {
            return Err(format!(
                "{field} contains {class} (U+{:04X} at character {}): it is not allowed in board text",
                c as u32,
                i + 1
            ));
        }
    }
    Ok(())
}

/// [`check`] on an optional field.
pub fn check_opt(field: &str, text: Option<&str>) -> Result<(), String> {
    match text {
        Some(t) => check(field, t),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_newline_tab_and_emoji_pass() {
        assert!(check("text", "hello\n\tworld").is_ok());
        assert!(check("text", "한국어 テキスト").is_ok());
        // Family emoji (ZWJ sequence) and a heart with a variation selector.
        assert!(check(
            "text",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \u{2764}\u{FE0F}"
        )
        .is_ok());
        assert!(check("text", "").is_ok());
    }

    #[test]
    fn each_refused_class_is_refused_with_the_field_named() {
        for (c, class) in [
            ('\u{0}', "control"),
            ('\r', "control"),
            ('\u{1B}', "control"),
            ('\u{7F}', "control"),
            ('\u{85}', "control"),
            ('\u{9F}', "control"),
            ('\u{E0000}', "tag"),
            ('\u{E0041}', "tag"),
            ('\u{E007F}', "tag"),
            ('\u{202A}', "bidirectional"),
            ('\u{202E}', "bidirectional"),
            ('\u{2066}', "bidirectional"),
            ('\u{2069}', "bidirectional"),
            ('\u{200E}', "bidirectional"),
            ('\u{200F}', "bidirectional"),
            ('\u{061C}', "bidirectional"),
        ] {
            let e = check("title", &format!("ok{c}ok")).unwrap_err();
            assert!(e.starts_with("title contains"), "{e}");
            assert!(e.contains(class), "{c:?}: {e}");
            assert!(e.contains("character 3"), "{e}");
        }
        assert!(check_opt("body", Some("a\u{202E}b")).is_err());
        assert!(check_opt("body", None).is_ok());
    }

    #[test]
    fn neighbours_of_refused_ranges_pass() {
        for c in [
            '\u{A0}',
            '\u{200D}',
            '\u{200B}',
            '\u{2029}',
            '\u{206A}',
            '\u{E0080}',
            '\u{FE0F}',
        ] {
            assert!(refused_class(c).is_none(), "{c:?}");
        }
    }
}
