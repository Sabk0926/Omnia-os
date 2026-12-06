//! `omni intent`: what the shell does with a line that is not a command.
//!
//! The shell hook calls this from `command_not_found_handle`, the last thing
//! bash tries, so a real command never gets here and costs nothing extra
//! (DESIGN.md, decision 20). What does get here is one of three things:
//!
//! * **not language**: a mistyped command (`sl`, `gti push`) or a program
//!   that is not installed (`docker compose up`). Exit 127 having printed
//!   nothing, and the shell says "command not found" as it always has.
//! * **a question**: "is my disk full", "what is listening on port 80".
//!   Answered by `omni chat`, which looks at the machine first.
//! * **a request**: "back up my photos every night". Something to build,
//!   which changes the machine, so it is offered with the exact command and
//!   built only on a yes.
//!
//! Language is recognised by its first word, from a fixed list, rather than
//! by guessing. That makes the rule easy to state and to predict: a line that
//! starts with a command name is a command, and a typo of one stays a typo.
//! A line ending in `?` is a question whatever it starts with.

use std::io::{Read as _, Write as _};
use std::os::unix::process::ExitStatusExt as _;
use std::process::Command;

use omnia_core::Result;

/// The status that tells the shell hook "not mine": it then fails the line
/// exactly as it would have without Omnia.
pub const NOT_LANGUAGE: i32 = 127;

/// How a question starts.
const QUESTION_WORDS: &[&str] = &[
    "what", "what's", "whats", "how", "how's", "hows", "why", "where", "where's", "which", "who",
    "who's", "whose", "when", "is", "are", "am", "was", "were", "does", "did", "do", "can",
    "could", "should", "would", "will", "has", "have", "tell", "show", "explain", "describe",
    "list", "check", "any", "give", "hi", "hello", "hey", "thanks", "thank",
];

/// How a request to build something starts.
const REQUEST_WORDS: &[&str] = &[
    "back",
    "backup",
    "sync",
    "keep",
    "schedule",
    "set",
    "setup",
    "make",
    "build",
    "create",
    "add",
    "enable",
    "disable",
    "start",
    "stop",
    "restart",
    "mount",
    "share",
    "serve",
    "monitor",
    "clean",
    "cleanup",
    "remove",
    "delete",
    "update",
    "upgrade",
    "configure",
    "automate",
    "rotate",
    "archive",
    "mirror",
    "copy",
    "move",
    "rename",
    "block",
    "allow",
    "limit",
    "free",
    "compress",
    "encrypt",
    "turn",
    "connect",
    "download",
    "save",
    "protect",
    "organize",
    "organise",
    "snapshot",
    "run",
];

/// Words a sentence can start with that are neither, but are not commands.
const OTHER_STARTERS: &[&str] = &[
    "please",
    "i",
    "i'd",
    "i'm",
    "i'll",
    "we",
    "my",
    "our",
    "the",
    "this",
    "there",
    "it",
    "it's",
    "everything",
    "all",
    "help",
    "let's",
    "lets",
];

/// Openings that say nothing about what is wanted, taken off before the
/// first real word is read: "could you back up..." is a request.
const POLITE_OPENINGS: &[&[&str]] = &[
    &["please"],
    &["can", "you"],
    &["could", "you"],
    &["would", "you"],
    &["will", "you"],
    &["i", "want", "to"],
    &["i", "need", "to"],
    &["i'd", "like", "to"],
    &["i", "would", "like", "to"],
    &["help", "me"],
    &["let's"],
    &["lets"],
    &["go", "ahead", "and"],
];

#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    NotLanguage,
    Question,
    Request,
}

fn normalise(word: &str) -> String {
    word.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | '"'))
        .to_lowercase()
        .replace('’', "'")
}

pub fn classify(words: &[String]) -> Kind {
    if words.len() < 2 {
        return Kind::NotLanguage;
    }
    let first = &words[0];
    if first.starts_with('-') || first.contains('/') || first.contains('=') {
        return Kind::NotLanguage;
    }
    let lower: Vec<String> = words.iter().map(|w| normalise(w)).collect();
    let asks = words.last().is_some_and(|w| w.ends_with('?'));
    let starts_like_language = QUESTION_WORDS.contains(&lower[0].as_str())
        || REQUEST_WORDS.contains(&lower[0].as_str())
        || OTHER_STARTERS.contains(&lower[0].as_str());
    if !starts_like_language && !asks {
        return Kind::NotLanguage;
    }

    let mut rest: &[String] = &lower;
    while let Some(opening) = POLITE_OPENINGS
        .iter()
        .find(|o| rest.len() > o.len() && rest.iter().zip(o.iter()).all(|(w, o)| w == o))
    {
        rest = &rest[opening.len()..];
    }
    if REQUEST_WORDS.contains(&rest[0].as_str()) {
        return Kind::Request;
    }
    // "photos every night" with no verb is still a standing order.
    let recurring = lower.iter().any(|w| {
        matches!(
            w.as_str(),
            "nightly" | "daily" | "weekly" | "hourly" | "monthly" | "every"
        )
    });
    if recurring && !QUESTION_WORDS.contains(&lower[0].as_str()) && !asks {
        return Kind::Request;
    }
    Kind::Question
}

pub fn run(words: &[String]) -> Result<i32> {
    let line = words.join(" ");
    match classify(words) {
        Kind::NotLanguage => Ok(NOT_LANGUAGE),
        Kind::Question => crate::chat::from_shell(&line),
        Kind::Request => request(&line),
    }
}

/// Offer to build it, and build it only on a yes typed at the terminal.
fn request(intent: &str) -> Result<i32> {
    let root = crate::context::effective_uid() == 0;
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "omni".into());
    let shown = if root {
        format!("omni ask {}", quote(intent))
    } else {
        format!("sudo omni ask {}", quote(intent))
    };
    println!("That is a request rather than a question. Omnia can try to build it:\n");
    println!("    {shown}\n");

    if !confirmed("Build it? [y/N] ") {
        println!(
            "Not built. To ask about it instead: omni chat {}",
            quote(intent)
        );
        return Ok(0);
    }

    let mut command = if root {
        Command::new(&exe)
    } else {
        let mut sudo = Command::new("sudo");
        sudo.arg("--").arg(&exe);
        sudo
    };
    let status = command
        .args(["ask", "--", intent])
        .status()
        .map_err(|e| omnia_core::Error::io(format!("running {shown}"), e))?;
    let code = status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1);

    // Refused: nothing in the parts library does it. The person still asked
    // for something, so answer it as a question rather than stop at no.
    if code == 8 {
        println!("\nNothing was built, so here is an answer instead:\n");
        return crate::chat::from_shell(intent);
    }
    // Whatever happened was said above; the shell need not add a `why` hint
    // for a line that was not a command.
    Ok(0)
}

/// A yes or no from the person at the terminal. Anything else, including no
/// terminal at all, is no.
fn confirmed(question: &str) -> bool {
    let Ok(tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return false;
    };
    let mut handle = &tty;
    let _ = handle.write_all(question.as_bytes());
    let _ = handle.flush();
    // A byte at a time, up to the newline. A buffered read could take what
    // was typed ahead after the answer, and the shell would never see it.
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while let Ok(1) = handle.read(&mut byte) {
        if byte[0] == b'\n' {
            break;
        }
        answer.push(byte[0]);
        if answer.len() > 64 {
            return false;
        }
    }
    let answer = String::from_utf8_lossy(&answer).trim().to_lowercase();
    matches!(answer.as_str(), "y" | "yes")
}

fn quote(text: &str) -> String {
    if text.contains('\'') {
        format!("\"{}\"", text.replace(['"', '\\', '$', '`'], ""))
    } else {
        format!("'{text}'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(line: &str) -> Kind {
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        classify(&words)
    }

    #[test]
    fn questions_are_answered() {
        for line in [
            "is my disk full",
            "what is listening on port 8080",
            "how much memory is free",
            "why is the machine slow",
            "show me the biggest folders",
            "my disk is full",
            "tell me about this machine",
            "nginx keeps crashing?",
            "how do I back up my photos",
            "hello there",
        ] {
            assert_eq!(kind(line), Kind::Question, "{line}");
        }
    }

    #[test]
    fn requests_are_offered_for_building() {
        for line in [
            "back up my photos every night",
            "please back up my documents",
            "could you set up nightly backups",
            "can you back up my photos?",
            "I want to sync my music",
            "free up some disk space",
            "my photos every night",
        ] {
            assert_eq!(kind(line), Kind::Request, "{line}");
        }
    }

    #[test]
    fn commands_and_typos_stay_commands() {
        for line in [
            "sl",
            "gti push origin main",
            "docker compose up",
            "-rf /tmp",
            "./configure --prefix=/usr",
            "FOO=1 make",
            "pyhton script.py",
            "what",
        ] {
            assert_eq!(kind(line), Kind::NotLanguage, "{line}");
        }
    }

    #[test]
    fn a_question_mark_makes_anything_a_question() {
        assert_eq!(kind("docker still broken?"), Kind::Question);
    }

    #[test]
    fn quoting_for_display_never_breaks_the_line() {
        assert_eq!(quote("back up my photos"), "'back up my photos'");
        assert_eq!(quote("back up Sam's photos"), "\"back up Sam's photos\"");
        assert_eq!(quote("it's $HOME"), "\"it's HOME\"");
    }
}
