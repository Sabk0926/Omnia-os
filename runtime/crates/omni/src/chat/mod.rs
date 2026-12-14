//! `omni chat`: ask the machine a question and get an answer.
//!
//! The local model answers, but not from memory alone. Every question first
//! has the machine looked at, chosen by what it asks (see [`probes`]): "is my
//! disk full?" reads `df` before a word is generated, and the answer cites
//! what was read. That is the difference between an assistant that describes
//! a typical Linux machine and one that describes this one.
//!
//! Like `why`, it explains and never acts. Commands in an answer are for the
//! person to run; nothing here runs them. Everything the model sees passes
//! through `why`'s redaction first, and none of it leaves the machine.
//!
//! Three ways in:
//!
//! * `omni chat` at a terminal: a conversation, until `exit` or Ctrl-D.
//!   Typed into omni rather than the shell, so apostrophes and question
//!   marks need no quoting.
//! * `omni chat <question>`: one answer.
//! * A question typed straight at the shell prompt, through `omni intent`.
//!
//! The conversation is kept whole between turns, evidence included, so each
//! request's prompt starts with the previous one's and the server's prompt
//! cache skips everything already read. On a CPU that is most of the wait.

pub mod probes;

use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::time::Instant;

use omnia_core::config::{Config, ModelConfig};
use omnia_core::{Error, Result};
use omnia_model::{Completion, ModelClient, Turn};
use serde_json::json;

use crate::why::redact::redact;

/// The longest answer, in tokens. A terminal answer that runs past this has
/// stopped being an answer.
const ANSWER_TOKENS: u32 = 512;

/// How much conversation is kept, in characters: about 3,500 tokens, which
/// leaves room in the server's default 8,192-token window for the system
/// prompt, a new question's evidence and the answer. Older turns go first.
const HISTORY_CHARS: usize = 12_000;

const INSTRUCTIONS: &str = "\
You are the assistant built into Omnia OS, answering the person at this machine's terminal.

Each question comes with evidence [E1], [E2], ... read from this machine a moment before it \
was asked. Answer from it, and cite it like [E2] where it supports what you say. The numbers \
start again at [E1] for each question, but what earlier evidence showed still holds: when a \
question follows on from an earlier one, answer from all of it. If the evidence does not \
answer the question, say what you could not see and give the command that would show it, \
rather than guessing. A question \
that is not about this machine you may answer from what you know, briefly.

Write for a terminal: a few short sentences or a short list, in plain text. No headings, \
tables or bold. Put commands in backticks.

You cannot run commands or change anything. Suggest commands for the person to run, the least \
drastic first, with sudo where they need root. Never suggest disabling security (AppArmor, the \
firewall), chmod 777, piping a download into a shell, or deleting files you have not been shown.

On this machine:
- To make it do something lasting, such as a nightly backup, the person can type the request \
at the prompt or run `omni ask \"...\"`. Omnia builds it, tests it and installs it as a package.
- `why` explains the last command that failed.
- `omni doctor` checks the machine, and `omni capabilities` lists what it has built.";

/// `omni chat [question]`.
pub fn run(question: &[String], json: bool) -> Result<i32> {
    let mut session = Session::start()?;
    let question = question.join(" ");
    if !question.trim().is_empty() {
        return session.one_answer(&question, json, false);
    }
    if std::io::stdin().is_terminal() {
        if json {
            return Err(Error::config(
                "--json needs a question: omni chat --json \"is my disk full\"",
            ));
        }
        return session.conversation();
    }
    // `echo "is my disk full" | omni chat`
    let mut piped = String::new();
    std::io::stdin()
        .read_to_string(&mut piped)
        .map_err(|e| Error::io("reading the question from stdin", e))?;
    if piped.trim().is_empty() {
        return Err(Error::config("ask what? omni chat \"is my disk full\""));
    }
    session.one_answer(piped.trim(), json, false)
}

/// One answer to a question typed at the shell prompt. Without a model it
/// still shows what it looked at, and that counts as answered: the shell
/// should not then offer `why` for a question.
pub fn from_shell(question: &str) -> Result<i32> {
    let mut session = Session::start()?;
    session.one_answer(question, false, true)
}

struct Session {
    model: ModelConfig,
    settings: omnia_core::config::Settings,
    client: ModelClient,
    system: String,
    home: Option<String>,
    history: Vec<Turn>,
}

/// What one question produced.
struct Exchange {
    evidence: probes::Evidence,
    reply: Option<std::result::Result<Completion, String>>,
    model: Option<String>,
    seconds: f64,
}

impl Session {
    fn start() -> Result<Session> {
        let config = Config::load(true)?;
        omnia_core::log::init(&config.settings.general.log_level);
        let model = config.settings.model.clone();
        let requester = crate::context::requester();
        let system = format!(
            "## This machine\n{}\n\n## Instructions\n{INSTRUCTIONS}",
            machine_facts(&requester.name, requester.home.as_deref())
        );
        Ok(Session {
            client: ModelClient::from_config(&model),
            settings: config.settings.clone(),
            model,
            system,
            home: requester.home,
            history: Vec::new(),
        })
    }

    fn one_answer(&mut self, question: &str, json: bool, from_shell: bool) -> Result<i32> {
        let exchange = self.ask(question, !json)?;
        if json {
            println!("{}", to_json(question, &exchange));
            return Ok(if exchange.reply.is_some() { 0 } else { 5 });
        }
        match &exchange.reply {
            Some(_) => Ok(0),
            None => {
                print_without_model(&exchange.evidence, &self.settings, from_shell);
                Ok(if from_shell { 0 } else { 5 })
            }
        }
    }

    fn conversation(&mut self) -> Result<i32> {
        if !self.client.reachable() {
            return Err(no_model(&self.model));
        }
        let name = self
            .client
            .loaded_model()
            .ok()
            .flatten()
            .unwrap_or_else(|| "the local model".into());
        println!(
            "Ask about this machine: disk, memory, what is running, ports, services, packages, \
             logs. {name} answers, on this machine; nothing you type leaves it.\n\
             It looks before it answers, and it never runs anything. \
             Type exit or press Ctrl-D to leave.\n"
        );
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        loop {
            print!("{}", dim_if_terminal("› "));
            let _ = std::io::stdout().flush();
            let Some(Ok(line)) = lines.next() else {
                println!();
                return Ok(0);
            };
            let question = line.trim();
            if question.is_empty() {
                continue;
            }
            if matches!(question, "exit" | "quit" | "bye" | ":q") {
                return Ok(0);
            }
            let exchange = self.ask(question, true)?;
            if exchange.reply.is_none() {
                print_without_model(&exchange.evidence, &self.settings, false);
            }
            println!();
        }
    }

    /// Look, then ask, streaming the answer to the terminal when `show`.
    fn ask(&mut self, question: &str, show: bool) -> Result<Exchange> {
        let evidence = probes::gather(question, self.home.as_deref());
        if show {
            println!("{}", dim_if_terminal(&looked_at(&evidence)));
            println!();
        }
        let started = Instant::now();
        if !self.client.reachable() {
            return Ok(Exchange {
                evidence,
                reply: None,
                model: None,
                seconds: 0.0,
            });
        }
        let model = self.client.loaded_model().ok().flatten();

        let turn = redact(&format!(
            "Evidence read from this machine just now:\n{}\nQuestion: {question}",
            evidence.render()
        ));
        let mut turns = self.history.clone();
        turns.push(Turn::user(turn.clone()));

        let mut plain = Plain::default();
        let mut stdout = std::io::stdout();
        let mut on_text = |piece: &str| {
            if show {
                let _ = stdout.write_all(plain.feed(piece).as_bytes());
                let _ = stdout.flush();
            }
        };
        let result = self
            .client
            .chat_stream(&self.system, &turns, ANSWER_TOKENS, &mut on_text);
        let seconds = started.elapsed().as_secs_f64();

        let reply = match result {
            Ok(completion) => {
                if show {
                    print!("{}", plain.finish());
                    if !completion.text.ends_with('\n') {
                        println!();
                    }
                    if completion.truncated {
                        println!("{}", dim_if_terminal("(cut short: the answer ran long)"));
                    }
                }
                omnia_core::debug!("chat", "{}", completion.stats.describe());
                self.remember(turn, &completion.text);
                Ok(completion)
            }
            Err(e) => {
                if show {
                    println!();
                    eprintln!("omni: the local model failed: {e}");
                }
                Err(e.to_string())
            }
        };
        Ok(Exchange {
            evidence,
            reply: Some(reply),
            model,
            seconds,
        })
    }

    fn remember(&mut self, question: String, answer: &str) {
        self.history.push(Turn::user(question));
        self.history.push(Turn::assistant(answer.trim()));
        trim_history(&mut self.history, HISTORY_CHARS);
    }
}

/// Drop the oldest exchanges until the rest fit. The newest always stays,
/// however long: a follow-up to it is the likeliest next question.
fn trim_history(history: &mut Vec<Turn>, limit: usize) {
    while history.len() > 2 && history.iter().map(|t| t.content.len()).sum::<usize>() > limit {
        history.drain(..2);
    }
}

/// What does not change between questions, for the cacheable prefix. No
/// clocks: a changing byte here would cost a full prefill every time.
fn machine_facts(user: &str, home: Option<&str>) -> String {
    let release = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|n| n.trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "Linux".into());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|k| k.trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu = cpuinfo
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            matches!(k.trim(), "model name" | "Model").then(|| v.trim().to_string())
        })
        .unwrap_or_else(|| "an unknown CPU".into());
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let memory = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))?
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
        })
        .map(|kb| format!("{:.1} GB", kb * 1024.0 / 1e9))
        .unwrap_or_else(|| "unknown".into());
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    let root = if crate::context::effective_uid() == 0 {
        "running as root"
    } else {
        "not running as root"
    };
    format!(
        "{release}, kernel {kernel}, {arch}. {cpu}, {cores} cores, {memory} of memory. \
         Hostname {hostname}.\nThe person is {user}{home}, {root}. Their shell is {shell}.",
        arch = std::env::consts::ARCH,
        home = home.map(|h| format!(" (home {h})")).unwrap_or_default(),
        shell = std::env::var("SHELL").unwrap_or_else(|_| "bash".into()),
    )
}

fn looked_at(evidence: &probes::Evidence) -> String {
    let labels: Vec<String> = evidence
        .items
        .iter()
        .enumerate()
        .map(|(n, item)| format!("[E{}] {}", n + 1, item.label))
        .collect();
    format!("Looked at {}", labels.join(" · "))
}

/// No language model answered. Say what the line was read as, why there is
/// no written answer and what to do about it, then show the evidence, which
/// is an answer of a kind.
fn print_without_model(
    evidence: &probes::Evidence,
    settings: &omnia_core::config::Settings,
    from_shell: bool,
) {
    let models = crate::start::Models::here(settings);
    println!("{}\n", without_model(&models, from_shell));
    print!("{}", evidence.render());
}

fn without_model(models: &crate::start::Models, from_shell: bool) -> String {
    use crate::start::Model;
    let read = if from_shell {
        "Read as a question. "
    } else {
        ""
    };
    let why = match &models.gemma {
        Model::Downloading(p) => format!(
            "Written answers come from the language model, which is still downloading \
             ({p}%; omni start shows how far)."
        ),
        Model::Stopped => "Written answers come from the language model, which is downloaded \
             but not running: sudo systemctl start omnia-modeld"
            .to_string(),
        Model::Ready | Model::Missing => format!(
            "Written answers come from the language model, which isn't running here. Get it \
             with: sudo omnia-modeld fetch ({})",
            crate::start::gemma_says(&Model::Missing, &models.tier)
                .rsplit_once('(')
                .map(|(_, size)| size.trim_end_matches(')').to_string())
                .unwrap_or_default()
        ),
    };
    format!("{read}{why}\nMeanwhile, here is what this machine shows:")
}

fn no_model(model: &ModelConfig) -> Error {
    Error::BackendUnavailable {
        message: format!(
            "nothing is answering at {}. Fetch a model and start the server with: \
             sudo omnia-modeld fetch",
            model.base_url()
        ),
    }
}

fn to_json(question: &str, exchange: &Exchange) -> serde_json::Value {
    let evidence: Vec<serde_json::Value> = exchange
        .evidence
        .items
        .iter()
        .map(|i| json!({"label": i.label, "finding": i.finding}))
        .collect();
    let (answer, error, truncated, stats) = match &exchange.reply {
        Some(Ok(c)) => (
            Some(c.text.trim().to_string()),
            None,
            c.truncated,
            Some(json!({
                "prompt_tokens": c.stats.prompt_tokens(),
                "cached_tokens": c.stats.cached,
                "generated_tokens": c.stats.generated,
            })),
        ),
        Some(Err(e)) => (None, Some(e.clone()), false, None),
        None => (None, Some("no model is answering".to_string()), false, None),
    };
    json!({
        "question": question,
        "evidence": evidence,
        "answer": answer,
        "error": error,
        "truncated": truncated,
        "model": exchange.model,
        "seconds": (exchange.seconds * 10.0).round() / 10.0,
        "stats": stats,
    })
}

fn dim_if_terminal(text: &str) -> String {
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Takes `**bold**` markers out of a streamed answer. Small models write
/// Markdown whatever they are told, and on a terminal the asterisks are
/// noise. A marker can arrive split across two pieces, so a lone `*` waits
/// for the next one before it is let through.
#[derive(Default)]
struct Plain {
    star: bool,
}

impl Plain {
    fn feed(&mut self, piece: &str) -> String {
        let mut out = String::with_capacity(piece.len());
        for c in piece.chars() {
            if c == '*' {
                if self.star {
                    self.star = false; // a pair: drop both
                } else {
                    self.star = true;
                }
                continue;
            }
            if self.star {
                out.push('*');
                self.star = false;
            }
            out.push(c);
        }
        out
    }

    fn finish(&mut self) -> String {
        if std::mem::take(&mut self.star) {
            "*".into()
        } else {
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_markers_go_even_when_split_across_pieces() {
        let mut plain = Plain::default();
        let out: String = ["The **disk", "** is *", "*fine*", "*."]
            .iter()
            .map(|p| plain.feed(p))
            .collect::<String>()
            + &plain.finish();
        assert_eq!(out, "The disk is fine.");
    }

    #[test]
    fn a_single_star_is_kept() {
        let mut plain = Plain::default();
        let out = plain.feed("* first\n* second 2*3") + &plain.finish();
        assert_eq!(out, "* first\n* second 2*3");
    }

    #[test]
    fn history_keeps_the_newest_exchange_and_drops_the_oldest() {
        let mut history = vec![
            Turn::user("a".repeat(50)),
            Turn::assistant("b".repeat(50)),
            Turn::user("c".repeat(50)),
            Turn::assistant("d".repeat(50)),
        ];
        trim_history(&mut history, 120);
        assert_eq!(history.len(), 2);
        assert!(history[0].content.starts_with('c'));
        // Even alone over the limit, the newest exchange stays.
        trim_history(&mut history, 10);
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn the_cacheable_prefix_has_no_clock_in_it() {
        let system = format!(
            "## This machine\n{}\n\n## Instructions\n{INSTRUCTIONS}",
            machine_facts("sam", Some("/home/sam"))
        );
        let prompt = omnia_model::Prompt::new().stable("System", &system);
        assert!(
            prompt.check_stability().is_empty(),
            "{:?}",
            prompt.check_stability()
        );
        assert!(system.contains("The person is sam (home /home/sam)"));
    }

    #[test]
    fn without_a_model_it_says_what_it_read_and_what_to_do() {
        use crate::start::{Model, Models};
        let models = |gemma| Models {
            laya: Model::Ready,
            gemma,
            tier: "orchestrator".into(),
            setup: None,
            network: None,
        };
        let shell = without_model(&models(Model::Missing), true);
        assert!(shell.starts_with("Read as a question."), "{shell}");
        assert!(
            shell.contains("sudo omnia-modeld fetch (3.3 GB, needs 8 GB of memory)"),
            "{shell}"
        );
        assert!(shell.ends_with("Meanwhile, here is what this machine shows:"));
        let chat = without_model(&models(Model::Missing), false);
        assert!(!chat.contains("Read as a question"));
        assert!(
            without_model(&models(Model::Downloading(30)), true).contains("still downloading (30%")
        );
        assert!(
            without_model(&models(Model::Stopped), true).contains("systemctl start omnia-modeld")
        );
    }
}
