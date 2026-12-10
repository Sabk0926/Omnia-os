//! The router: what happens to a line typed at the shell that is not a
//! command.
//!
//! The shell hook calls `omni intent` from `command_not_found_handle`, the
//! last thing the shell tries, so real commands never get here (decision
//! 20). Every line that does goes to exactly one place:
//!
//! | Route | Example | What happens |
//! |---|---|---|
//! | not mine | `sl`, `gti push` | exit 127; the shell says "command not found" |
//! | question | "is my disk full" | `omni chat` looks at the machine, then answers |
//! | action | "restart nginx" | one vetted command, shown, run on a yes |
//! | build | "back up my photos every night" | `omni ask`, shown, run on a yes |
//!
//! Deciding is two systems (decision 31). **System 1**, the rules in
//! [`rules`], settles the clear cases in microseconds and says when a line
//! is not clear. **System 2**, the local model in [`model`], gets only those,
//! under a grammar that allows the routes above or "unsure"; "unsure" asks
//! the person. Or, where `[router] decider` says so, the decision model in
//! [`decisions`] picks among the same routes and is unsure below a
//! confidence. Without either, an unclear line is answered as a question,
//! because answering only reads.
//!
//! Nothing that changes the machine happens on a typed line alone. Actions
//! and builds are shown as the exact command and run only on a yes typed at
//! the terminal, and actions are recorded so `omni undo` can take them back.

pub mod decisions;
pub mod eval;
pub mod model;
pub mod rules;

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::Command;

use omnia_core::config::Config;
use omnia_core::Result;
use omnia_model::{DecisionClient, ModelClient};

use crate::actions::{self, Action, Live, Machine};
use rules::Rule;

/// The status that tells the shell hook "not mine": the line then fails
/// exactly as it would have without Omnia.
pub const NOT_LANGUAGE: i32 = 127;

/// Where a line goes, once it is known to be language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Question,
    Build,
    Action(Action),
    /// An action on something that may not be touched from a typed line.
    Refused(String),
    /// Neither system could tell: the person is asked.
    Unsure,
}

/// What decides the lines the rules leave unclear.
pub enum Second<'a> {
    /// The local language model, under a grammar.
    Model(&'a ModelClient),
    /// The decision model, and how sure it must be.
    Decisions(&'a DecisionClient, decisions::Bars),
}

impl Second<'_> {
    fn ask(
        &self,
        line: &str,
        may_be: &[actions::Kind],
        machine: &dyn Machine,
    ) -> std::result::Result<Route, String> {
        match self {
            Second::Model(client) => model::ask(line, may_be, machine, client),
            Second::Decisions(client, bars) => decisions::ask(line, may_be, machine, client, *bars),
        }
    }

    fn by(&self) -> By {
        match self {
            Second::Model(_) => By::Model,
            Second::Decisions(..) => By::Decisions,
        }
    }
}

/// Which system decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Rules,
    Model,
    Decisions,
    /// The rules could not settle it and no model was there to ask.
    Fallback,
}

impl By {
    fn as_str(self) -> &'static str {
        match self {
            By::Rules => "rules",
            By::Model => "model",
            By::Decisions => "decisions",
            By::Fallback => "fallback",
        }
    }
}

/// Decide, without doing anything. `None`: not language.
pub fn decide(
    words: &[String],
    machine: &dyn Machine,
    second: Option<&Second>,
) -> Option<(Route, By)> {
    match rules::decide(words, machine)? {
        Rule::Settled(route) => Some((route, By::Rules)),
        Rule::Unclear { may_be } => {
            let line = words.join(" ");
            match second.map(|s| (s.ask(&line, &may_be, machine), s.by())) {
                // An action on something the line does not name is asked
                // about, not offered (`rules::grounded`).
                Some((Ok(Route::Action(action)), by))
                    if !rules::grounded(&action, words, machine) =>
                {
                    omnia_core::debug!(
                        "router",
                        "{} {:?} is not what {line:?} names; asking",
                        action.kind.id(),
                        action.arg
                    );
                    Some((Route::Unsure, by))
                }
                Some((Ok(route), by)) => Some((route, by)),
                Some((Err(why), _)) => {
                    omnia_core::debug!("router", "the second system could not be asked: {why}");
                    Some((Route::Question, By::Fallback))
                }
                None => Some((Route::Question, By::Fallback)),
            }
        }
    }
}

/// `omni intent -- <words>`.
pub fn run(words: &[String]) -> Result<i32> {
    let config = Config::load(true)?;
    omnia_core::log::init(&config.settings.general.log_level);

    // Not language is decided before anything is loaded or asked, so a typo
    // costs nothing.
    if !rules::is_language(words) {
        return Ok(NOT_LANGUAGE);
    }
    let settings = &config.settings;
    let client = ModelClient::from_config(&settings.model);
    let decider = decision_client(settings);
    let second = match choose(
        settings.router.model,
        &settings.router.decider,
        decider.reachable(),
        client.reachable(),
    ) {
        Some(By::Decisions) => Some(Second::Decisions(
            &decider,
            decisions::Bars::from_config(&settings.router),
        )),
        Some(_) => Some(Second::Model(&client)),
        None => None,
    };
    let Some((route, by)) = decide(words, &Live, second.as_ref()) else {
        return Ok(NOT_LANGUAGE);
    };
    let line = words.join(" ");
    if settings.router.log {
        log(&line, &route, by);
    }
    if matches!(route, Route::Action(_) | Route::Build) {
        match by {
            By::Model => println!("{}", dim("(the local model read it this way)")),
            By::Decisions => println!("{}", dim("(the decision model read it this way)")),
            _ => {}
        }
    }

    match route {
        Route::Question => crate::chat::from_shell(&line),
        Route::Build => build(&line),
        Route::Action(action) => offer(&action, &line),
        Route::Refused(why) => {
            println!("Not done: {why}.");
            Ok(0)
        }
        Route::Unsure => unsure(&line),
    }
}

/// Which second system to ask: the configured one first, and the other when
/// it is not running, so a machine that has fetched only one model still has
/// a second system. `None`: neither, or `[router] model` is off.
fn choose(enabled: bool, decider: &str, decisions_up: bool, model_up: bool) -> Option<By> {
    if !enabled {
        return None;
    }
    let decisions = decisions_up.then_some(By::Decisions);
    let model = model_up.then_some(By::Model);
    if decider == "decisions" {
        decisions.or(model)
    } else {
        model.or(decisions)
    }
}

/// The decision model's client, from `[decisions]`.
pub fn decision_client(settings: &omnia_core::config::Settings) -> DecisionClient {
    DecisionClient::unix(
        settings.decisions.socket.trim(),
        std::time::Duration::from_secs(settings.decisions.timeout_seconds.max(1)),
    )
}

/// Show an action and run it on a yes, through `omni act` as root, which
/// checks it all again and records it.
fn offer(action: &Action, line: &str) -> Result<i32> {
    let root = crate::context::effective_uid() == 0;
    let command = action.command().join(" ");
    println!("{}\n", action.describe());
    println!("    {}{command}\n", if root { "" } else { "sudo " });
    if let Some(preview) = actions::preview(action) {
        println!("{preview}\n");
    }
    if action.undo(&Live).is_some() {
        println!(
            "{}\n",
            dim("It is recorded, and omni undo can take it back.")
        );
    } else {
        println!("{}\n", dim("It is recorded. It cannot be undone."));
    }
    if !actions::confirmed("Run it? [y/N] ") {
        println!("Nothing was run.");
        return Ok(0);
    }
    let mut args = vec![
        "act".to_string(),
        "--yes".into(),
        "--from".into(),
        line.to_string(),
        "--".into(),
        action.kind.id().to_string(),
    ];
    if let Some(arg) = &action.arg {
        args.push(arg.clone());
    }
    run_omni(&args, root)?;
    Ok(0)
}

/// Offer to build it, and build it only on a yes typed at the terminal.
fn build(intent: &str) -> Result<i32> {
    let root = crate::context::effective_uid() == 0;
    let shown = format!(
        "{}omni ask {}",
        if root { "" } else { "sudo " },
        quote(intent)
    );
    println!("That is something to build. Omnia can try:\n");
    println!("    {shown}\n");
    if !actions::confirmed("Build it? [y/N] ") {
        println!(
            "Not built. To ask about it instead: omni chat {}",
            quote(intent)
        );
        return Ok(0);
    }
    let code = run_omni(&["ask".into(), "--".into(), intent.to_string()], root)?;
    // Refused: nothing in the parts library does it. The person still asked
    // for something, so answer it rather than stop at no.
    if code == 8 {
        println!("\nNothing was built, so here is an answer instead:\n");
        return crate::chat::from_shell(intent);
    }
    Ok(0)
}

/// Neither system could tell. Ask, in one keystroke.
fn unsure(line: &str) -> Result<i32> {
    println!("Not sure what you meant by that.");
    if !actions::confirmed("Answer it as a question? [y/N] ") {
        println!(
            "Then try it as `omni chat {}`, or ask for it with `omni ask {}`.",
            quote(line),
            quote(line)
        );
        return Ok(0);
    }
    crate::chat::from_shell(line)
}

/// Run omni again, as root through sudo when needed. Its exit status.
fn run_omni(args: &[String], root: bool) -> Result<i32> {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "omni".into());
    let mut command = if root {
        Command::new(&exe)
    } else {
        let mut sudo = Command::new("sudo");
        sudo.arg("--").arg(&exe);
        sudo
    };
    let status = command
        .args(args)
        .status()
        .map_err(|e| omnia_core::Error::io("running omni", e))?;
    Ok(status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1))
}

/// One line per routed sentence, for training System 1 later. Only when the
/// configuration asks for it, only for this user, secrets stripped.
fn log(line: &str, route: &Route, by: By) {
    let dir = omnia_core::paths::user_state_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let (name, action, argument) = match route {
        Route::Question => ("question", None, None),
        Route::Build => ("build", None, None),
        Route::Action(a) => ("action", Some(a.kind.id()), a.arg.clone()),
        Route::Refused(_) => ("refused", None, None),
        Route::Unsure => ("unsure", None, None),
    };
    let entry = serde_json::json!({
        "at": omnia_registry::now_epoch_seconds(),
        "line": crate::why::redact::redact(line),
        "route": name,
        "action": action,
        "argument": argument,
        "by": by.as_str(),
    });
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("routes.jsonl"))
    {
        let _ = writeln!(file, "{entry}");
    }
}

fn quote(text: &str) -> String {
    if text.contains('\'') {
        format!("\"{}\"", text.replace(['"', '\\', '$', '`'], ""))
    } else {
        format!("'{text}'")
    }
}

fn dim(text: &str) -> String {
    use std::io::IsTerminal as _;
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_for_display_never_breaks_the_line() {
        assert_eq!(quote("back up my photos"), "'back up my photos'");
        assert_eq!(quote("back up Sam's photos"), "\"back up Sam's photos\"");
        assert_eq!(quote("it's $HOME"), "\"it's HOME\"");
    }

    #[test]
    fn the_configured_decider_first_and_the_other_when_it_is_down() {
        assert_eq!(choose(true, "decisions", true, true), Some(By::Decisions));
        assert_eq!(choose(true, "decisions", false, true), Some(By::Model));
        assert_eq!(choose(true, "model", true, true), Some(By::Model));
        assert_eq!(choose(true, "model", true, false), Some(By::Decisions));
        assert_eq!(choose(true, "decisions", false, false), None);
        assert_eq!(
            choose(false, "decisions", true, true),
            None,
            "[router] model = false"
        );
    }

    #[test]
    fn without_a_model_an_unclear_line_is_answered_not_acted_on() {
        let words: Vec<String> = "my disk is full".split(' ').map(String::from).collect();
        let decided = decide(&words, &actions::Fake::typical(), None);
        assert_eq!(decided, Some((Route::Question, By::Fallback)));
    }
}
