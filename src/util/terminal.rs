use std::fmt::Write;

/// `text` with every control character (C0, DEL and C1) written out as `\x1b`, so a name from an
/// archive can't steer the terminal or break a line. Everything else stays as it is.
pub fn escape_control_chars(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());

    for char in text.chars() {
        if char.is_control() {
            // Writing to a String can't fail.
            let _ = write!(escaped, "\\x{:02x}", u32::from(char));
        } else {
            escaped.push(char);
        }
    }

    escaped
}

#[cfg(test)]
mod tests {
    use kernal::prelude::*;

    use super::*;

    #[test]
    fn escape_control_chars_should_write_out_c0_del_and_c1() {
        // Arrange
        let text = "a\x1b]52;c;QUJD\x07b\rc\nd\x7fe\u{80}\u{9b}f\u{9f}";

        // Act
        let actual = escape_control_chars(text);

        // Assert
        assert_that!(actual.as_str())
            .is_equal_to(r"a\x1b]52;c;QUJD\x07b\x0dc\x0ad\x7fe\x80\x9bf\x9f");
    }

    #[test]
    fn escape_control_chars_should_leave_ordinary_names_alone() {
        // Arrange
        let text = "dir/é 日本\u{a0}~.txt";

        // Act
        let actual = escape_control_chars(text);

        // Assert
        assert_that!(actual.as_str()).is_equal_to(text);
    }
}
