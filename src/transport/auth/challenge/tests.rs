use super::*;

fn server(name: &str, instructions: &str, prompts: &[&str]) -> Result<Challenge, String> {
    let prompts: Vec<Prompt> = prompts
        .iter()
        .map(|prompt| Prompt {
            prompt: (*prompt).to_string(),
            echo: false,
        })
        .collect();
    Challenge::from_server(name, instructions, &prompts)
}

fn cleaned(text: &str) -> String {
    server("", "", &[text]).unwrap().prompts.remove(0).prompt
}

#[test]
fn a_servers_texts_are_kept_as_its_own() {
    let challenge = server("Example 2FA", "Open the app.\nThen:", &["Code: "]).unwrap();
    assert_eq!(
        challenge.asker,
        Asker::Server {
            name: Some("Example 2FA".into())
        }
    );
    assert_eq!(
        challenge.instructions.as_deref(),
        Some("Open the app.\nThen:")
    );
    assert_eq!(challenge.prompts[0].prompt, "Code:");
}

#[test]
fn blank_texts_are_absent() {
    let challenge = server("\u{1b} ", " \r\n", &["\u{7}"]).unwrap();
    assert_eq!(challenge.asker, Asker::Server { name: None });
    assert_eq!(challenge.instructions, None);
    assert_eq!(challenge.prompts[0].prompt, "");
}

#[test]
fn control_and_reordering_characters_are_removed() {
    assert_eq!(cleaned("\u{1b}Pass\0word\u{7f}\u{9b}:"), "Password:");
    assert_eq!(cleaned("a\u{202e}b\u{202c}c\u{2066}d\u{2069}e"), "abcde");
    assert_eq!(cleaned("one\ttwo"), "one two");
}

/// The twelve characters with the Unicode property Bidi_Control.
#[test]
fn every_bidi_control_is_removed() {
    for c in [
        '\u{61c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
        '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
    ] {
        assert_eq!(cleaned(&format!("a{c}b")), "ab", "U+{:04X}", u32::from(c));
    }
}

/// Servers send menus and notices as one prompt, over several lines.
#[test]
fn a_prompt_keeps_its_line_breaks_and_a_name_has_none() {
    assert_eq!(cleaned("\r\n 1. Push\r\n 2. Call\n"), "1. Push\n 2. Call");
    assert_eq!(cleaned("a\u{2028}b\u{2029}c"), "a\nb\nc");
    let challenge = server("two\nlines", "", &[]).unwrap();
    assert_eq!(
        challenge.asker,
        Asker::Server {
            name: Some("two lines".into())
        }
    );
}

#[test]
fn long_texts_lose_their_middle() {
    let long = format!("start{}Password:", "é".repeat(200_000));
    let challenge = server(&long, &long, &[&long]).unwrap();
    let Asker::Server { name: Some(name) } = challenge.asker else {
        panic!("no name");
    };
    for (text, max) in [
        (name, MAX_NAME_CHARS),
        (challenge.instructions.unwrap(), MAX_INSTRUCTIONS_CHARS),
        (challenge.prompts[0].prompt.clone(), MAX_PROMPT_CHARS),
    ] {
        assert_eq!(text.chars().count(), max);
        assert!(text.starts_with("start") && text.ends_with("Password:"));
    }
    let fits = "x".repeat(MAX_PROMPT_CHARS);
    assert_eq!(cleaned(&fits), fits);
}

#[test]
fn a_round_with_too_many_prompts_is_refused() {
    assert_eq!(
        server("", "", &["?"; MAX_PROMPTS]).unwrap().prompts.len(),
        MAX_PROMPTS
    );
    let refused = server("", "", &["?"; MAX_PROMPTS + 1]).unwrap_err();
    assert!(refused.contains("17 prompts"), "{refused}");
}
