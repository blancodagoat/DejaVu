//! UTF-16 helpers: lengths and cuts measured the way Windows (and 1.4's C#) count.

/// Length in UTF-16 code units (C# `string.Length`).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// A character's simple uppercase mapping, as .NET's `OrdinalIgnoreCase` compares;
/// a character whose uppercase is more than one character stays as it is.
pub fn ordinal_upper(c: char) -> char {
    let mut up = c.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// The longest suffix of at most `n` UTF-16 units that does not split a surrogate pair.
pub fn tail_utf16(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices().rev() {
        units += c.len_utf16();
        if units > n {
            return &s[i + c.len_utf8()..];
        }
    }
    s
}

/// The longest prefix of at most `n` UTF-16 units that does not split a surrogate pair.
pub fn fit_utf16(s: &str, n: usize) -> String {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return s[..i].to_string();
        }
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_utf16_no_split() {
        assert_eq!(fit_utf16("a😀b", 2), "a");
        assert_eq!(fit_utf16("a😀b", 3), "a😀");
        assert_eq!(fit_utf16("abc", 5), "abc");
        assert_eq!(fit_utf16("abc", 0), "");
    }

    #[test]
    fn tail_utf16_no_split() {
        assert_eq!(tail_utf16("a😀b", 2), "b");
        assert_eq!(tail_utf16("a😀b", 3), "😀b");
        assert_eq!(tail_utf16("abc", 9), "abc");
        assert_eq!(utf16_len("a😀é"), 4);
    }

    #[test]
    fn fit_utf16_balloon_limits() {
        // Review Focus 5: long balloon text never splits a surrogate pair.
        assert_eq!(
            fit_utf16(&"\u{e9}".repeat(300), 255).encode_utf16().count(),
            255
        );
        assert_eq!(
            fit_utf16(&"\u{1F600}".repeat(200), 255)
                .encode_utf16()
                .count(),
            254
        );
    }
}
