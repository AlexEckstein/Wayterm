//! What the user is asked while a session signs in, and by whom (doc 04
//! §Challenges). A server's texts are cleaned and shortened here, so the
//! dialog never sees them as sent.

use std::sync::Arc;

use russh::client::Prompt;
use zeroize::Zeroizing;

/// Prompts a server may put in one keyboard-interactive round.
const MAX_PROMPTS: usize = 16;
const MAX_NAME_CHARS: usize = 100;
const MAX_INSTRUCTIONS_CHARS: usize = 1000;
/// Room for a menu of second factors, which servers send as one prompt.
const MAX_PROMPT_CHARS: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChallengePrompt {
    pub prompt: String,
    pub echo: bool,
}

/// Who chose a challenge's texts, and so who gets the answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asker {
    Wayterm,
    /// `name` is the title the server gave the round.
    Server {
        name: Option<String>,
    },
}

/// One dialog's worth of prompts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    pub asker: Asker,
    pub instructions: Option<String>,
    pub prompts: Vec<ChallengePrompt>,
}

/// Answers a challenge (the GTK dialog, or a test closure), one answer per
/// prompt. `None` means the user cancelled.
pub type ChallengeResponder =
    Arc<dyn Fn(&Challenge) -> Option<Vec<Zeroizing<String>>> + Send + Sync>;

impl Challenge {
    /// Wayterm's own question: one masked field.
    pub fn own(prompt: impl Into<String>, instructions: Option<&str>) -> Self {
        Self {
            asker: Asker::Wayterm,
            instructions: instructions.map(str::to_string),
            prompts: vec![ChallengePrompt {
                prompt: prompt.into(),
                echo: false,
            }],
        }
    }

    /// Whether `c` has the Unicode property Bidi_Control: a mark, embedding,
    /// override or isolate that can change the order text is shown in. A
    /// server's texts lose them, here and in desktop notifications (doc 03
    /// §Tray).
    pub(crate) fn is_bidi_control(c: char) -> bool {
        matches!(
            c,
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
    }

    /// A keyboard-interactive round as the server sent it; refused when it
    /// asks for too much at once.
    pub fn from_server(name: &str, instructions: &str, prompts: &[Prompt]) -> Result<Self, String> {
        if prompts.len() > MAX_PROMPTS {
            return Err(format!(
                "the server sent {} prompts at once, more than the {MAX_PROMPTS} allowed",
                prompts.len()
            ));
        }
        let filled = |text: String| Some(text).filter(|text| !text.is_empty());
        let name = clean(name).replace('\n', " ");
        Ok(Self {
            asker: Asker::Server {
                name: filled(shorten(&name, MAX_NAME_CHARS)),
            },
            instructions: filled(shorten(&clean(instructions), MAX_INSTRUCTIONS_CHARS)),
            prompts: prompts
                .iter()
                .map(|p| ChallengePrompt {
                    prompt: shorten(&clean(&p.prompt), MAX_PROMPT_CHARS),
                    echo: p.echo,
                })
                .collect(),
        })
    }
}

/// `text` without surrounding whitespace, control characters or the
/// bidirectional controls. Line breaks stay.
fn clean(text: &str) -> String {
    let text: String = text
        .replace("\r\n", "\n")
        .chars()
        .filter_map(|c| match c {
            '\n' | '\u{2028}' | '\u{2029}' => Some('\n'),
            '\t' => Some(' '),
            c if c.is_control() || Challenge::is_bidi_control(c) => None,
            c => Some(c),
        })
        .collect();
    text.trim().to_string()
}

/// At most `max` characters of `text`, cut in the middle: the question
/// itself often comes last.
fn shorten(text: &str, max: usize) -> String {
    const CUT: &str = " … ";
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let kept = max - CUT.chars().count();
    let tail = kept / 2;
    let head: String = text.chars().take(kept - tail).collect();
    let tail: String = text.chars().skip(count - tail).collect();
    format!("{head}{CUT}{tail}")
}

#[cfg(test)]
mod tests;
