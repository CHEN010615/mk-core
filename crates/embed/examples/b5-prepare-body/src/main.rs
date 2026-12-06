use std::io;

use unicode_normalization::UnicodeNormalization;

fn prepare_body(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .trim_matches(char::is_whitespace)
        .to_owned()
}

fn main() -> serde_json::Result<()> {
    let bodies: Vec<String> = serde_json::from_reader(io::stdin().lock())?;
    let prepared: Vec<_> = bodies.iter().map(|body| prepare_body(body)).collect();
    serde_json::to_writer(io::stdout().lock(), &prepared)
}

#[cfg(test)]
mod tests {
    use super::prepare_body;

    #[test]
    fn uses_rust_whitespace_and_canonical_composition() {
        assert_eq!(prepare_body("\u{85} e\u{301} \n\u{a0}"), "é");
        assert_eq!(prepare_body(" \t\n\u{3000}"), "");
        assert_eq!(
            prepare_body(" \u{1c}a\u{feff}\u{200b}\n"),
            "\u{1c}a\u{feff}\u{200b}"
        );
        assert_eq!(
            prepare_body(" a  b\na\t \u{0344} "),
            "a  b\na\t \u{0308}\u{0301}"
        );
    }
}
