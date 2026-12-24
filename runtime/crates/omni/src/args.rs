//! The command line grammar.
//!
//! Hand-rolled rather than clap, for the same reason `omnia-http` has no
//! dependencies: the grammar is small, it is fully specified here, and the
//! parse is testable without a framework.
//!
//! # Bare words are an intent, not a typo
//!
//! `omni back up my photos nightly` works without the `ask`. That is the whole
//! premise of the system, so it should not need a subcommand. But treating
//! *every* unrecognised word as an intent turns `omni doctro` into a planning
//! request, which is worse than an error.
//!
//! The split is the same "looks like language" rule the shell handler uses:
//! several words become an intent, a single unrecognised word is a mistyped
//! subcommand and gets told so.

/// `omni agent ...`: agents, managed like applications.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentCommand {
    /// Build an agent's package from its directory and install it.
    Install {
        dir: String,
        start: bool,
    },
    List,
    Start {
        name: String,
    },
    Stop {
        name: String,
    },
    Pause {
        name: String,
    },
    Resume {
        name: String,
    },
    Remove {
        name: String,
    },
    Logs {
        name: String,
    },
    /// Show an agent's model budget, or set it.
    Budget {
        name: String,
        tokens_per_day: Option<u64>,
        max_tokens_per_request: Option<u32>,
    },
}

/// What the user asked the binary to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Agent(AgentCommand),
    /// No arguments: what happened, what was built, what needs a decision.
    Inbox,
    Ask(Ask),
    /// What this machine has taught itself.
    Capabilities,
    /// One capability in full, with its plan and its proof.
    Show {
        name: String,
    },
    /// The vetted parts library a plan may draw from.
    Parts,
    /// What hardware is here and whether the kernel drives it.
    Devices,
    /// Climb the driver ladder for one device.
    Fix {
        name: String,
        /// Say what would be tried without loading anything.
        dry_run: bool,
    },
    Doctor {
        offline: bool,
        /// Measure the local model's speed on this machine instead.
        benchmark: bool,
    },
    /// Run the frozen capability set against a planner and score it.
    Eval {
        planner: PlannerChoice,
    },
    /// Serve agents over the Model Context Protocol on stdio.
    Mcp,
    /// Changes agents proposed, or one of them in full.
    Changes {
        id: Option<String>,
    },
    /// A person says yes to a proposed change.
    Approve {
        id: String,
    },
    Reject {
        id: String,
        reason: String,
    },
    /// Take an applied change back off the machine.
    Undo {
        id: String,
    },
    /// Explain the command that just failed.
    Why(Why),
    /// What Omnia is, what to try, and whether its models are here.
    /// `brief`: the small panel shown after login.
    Start {
        brief: bool,
    },
    /// Wi-Fi: what is in range, joining and forgetting networks.
    Wifi(crate::wifi::WifiCommand),
    /// Ask the decision model which of the given options fits a text.
    Decide(Decide),
    /// Ask the machine a question. Empty: a conversation at the terminal.
    Chat {
        question: Vec<String>,
    },
    /// What the shell hook calls with a line that is not a command.
    Intent {
        words: Vec<String>,
    },
    /// Run one vetted action, as root.
    Act {
        id: String,
        arg: Option<String>,
        /// The person already said yes, to whoever called this.
        yes: bool,
        /// What they typed, for the record.
        from: Option<String>,
        /// omniad is running it, on its own: recorded as done by omniad, and
        /// a service must stay up for longer before it counts as working.
        daemon: bool,
    },
    /// The vetted actions, and the ones done here.
    Actions,
    /// Score the router on its frozen set, with the second system named by
    /// `--decider`, or the configured one.
    EvalRouter {
        decider: Option<String>,
    },
    /// What the daemon has seen.
    Events,
    /// Secure Boot: where this machine stands, or set it up (omnia-secure-boot).
    SecureBoot {
        setup: bool,
    },
    /// Ubuntu's updates and Omnia's own, with Omnia's part taken back if the
    /// machine is worse after.
    Update {
        /// Only say what would change.
        check: bool,
        /// The person already said yes.
        yes: bool,
        /// Put Omnia's packages back as a snapshot recorded them: the undo of
        /// an update, which the ledger runs.
        restore: Option<String>,
    },
    Help,
    Version,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Ask {
    pub intent: String,
    pub planner: PlannerChoice,
    pub install: Install,
}

/// Which planner turns the intent into a composition.
///
/// There is deliberately no "whichever is available" mode. Falling back from
/// the model to the stub without being asked would silently change what gets
/// built, and provenance is only worth having if it is not surprising.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannerChoice {
    Model,
    Stub,
}

/// `omni decide`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decide {
    /// The text to decide about. Empty: read it from stdin.
    pub text: Vec<String>,
    /// The options, and what each means where one was given.
    pub options: Vec<(String, Option<String>)>,
    /// What is asked. Empty: a plain "which of these fits?".
    pub question: Option<String>,
    /// Below this confidence, in thousandths, the answer is "unsure".
    pub min_confidence: u16,
    /// Decide each line of stdin on its own.
    pub each_line: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Why {
    /// Run this command and explain it if it fails. Empty: explain the last
    /// failure the shell hook recorded, or whatever is piped in.
    pub run: Vec<String>,
    /// Evidence and rules only. Nothing is asked of any model.
    pub no_model: bool,
    /// Ask a model even when a rule already settles it.
    pub force_model: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    /// Install if this process can; otherwise print what to run.
    Auto,
    Always,
    Never,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Invocation {
    pub command: Command,
    pub json: bool,
    pub verbose: bool,
}

const SUBCOMMANDS: [&str; 27] = [
    "agent",
    "events",
    "secure-boot",
    "ask",
    "why",
    "chat",
    "start",
    "wifi",
    "decide",
    "intent",
    "act",
    "actions",
    "mcp",
    "changes",
    "approve",
    "reject",
    "undo",
    "capabilities",
    "caps",
    "show",
    "parts",
    "devices",
    "fix",
    "doctor",
    "eval",
    "help",
    "version",
];

pub fn parse<I>(argv: I) -> Result<Invocation, String>
where
    I: IntoIterator<Item = String>,
{
    let mut json = false;
    let mut verbose = false;
    let mut offline = false;
    let mut benchmark = false;
    let mut yes = false;
    let mut from: Option<String> = None;
    let mut daemon = false;
    let mut check = false;
    let mut restore: Option<String> = None;
    let mut dry_run = false;
    let mut start = false;
    let mut no_model = false;
    let mut force_model = false;
    let mut planner = PlannerChoice::Model;
    let mut decider: Option<String> = None;
    let mut options: Vec<(String, Option<String>)> = Vec::new();
    let mut question: Option<String> = None;
    let mut min_confidence: Option<u16> = None;
    let mut each_line = false;
    let mut brief = false;
    let mut install = Install::Auto;
    let mut positional: Vec<String> = Vec::new();
    let mut only_positional = false;

    let mut args = argv.into_iter().peekable();
    while let Some(arg) = args.next() {
        if only_positional {
            positional.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => only_positional = true,
            "--json" => json = true,
            "-v" | "--verbose" => verbose = true,
            "-h" | "--help" => return Ok(invocation(Command::Help, json, verbose)),
            "-V" | "--version" => return Ok(invocation(Command::Version, json, verbose)),
            "--offline" => offline = true,
            "--benchmark" => benchmark = true,
            "--yes" => yes = true,
            "--from" => {
                from = Some(
                    args.next()
                        .ok_or_else(|| "--from needs the line that was typed".to_string())?,
                );
            }
            "--daemon" => daemon = true,
            "--check" => check = true,
            "--restore" => {
                restore = Some(
                    args.next()
                        .ok_or_else(|| "--restore needs an update's snapshot".to_string())?,
                );
            }
            "--dry-run" => dry_run = true,
            "--start" => start = true,
            "--no-model" => no_model = true,
            "--model" => force_model = true,
            "--install" => install = Install::Always,
            "--no-install" => install = Install::Never,
            "--planner" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--planner needs a value: stub or model".to_string())?;
                planner = parse_planner(&value)?;
            }
            other if other.starts_with("--planner=") => {
                planner = parse_planner(&other["--planner=".len()..])?;
            }
            "--choose" => {
                let list = args
                    .next()
                    .ok_or_else(|| "--choose needs the options: a,b,c".to_string())?;
                for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                    options.push((name.to_string(), None));
                }
            }
            "--option" => {
                let option = args
                    .next()
                    .ok_or_else(|| "--option needs a name, or name=meaning".to_string())?;
                options.push(match option.split_once('=') {
                    Some((name, meaning)) => {
                        (name.trim().to_string(), Some(meaning.trim().to_string()))
                    }
                    None => (option.trim().to_string(), None),
                });
            }
            "--question" => {
                question = Some(
                    args.next()
                        .ok_or_else(|| "--question needs the question".to_string())?,
                );
            }
            "--min-confidence" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--min-confidence needs a number from 0 to 1".to_string())?;
                min_confidence = Some(parse_confidence(&value)?);
            }
            "--each-line" => each_line = true,
            "--brief" => brief = true,
            "--decider" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--decider needs a value: model or decisions".to_string())?;
                decider = Some(parse_decider(&value)?);
            }
            other if other.starts_with("--decider=") => {
                decider = Some(parse_decider(&other["--decider=".len()..])?);
            }
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unknown option '{other}' (try: omni help)"));
            }
            _ => positional.push(arg),
        }
    }

    let mut command = command_from(positional, planner, install, offline, dry_run)?;
    match &mut command {
        Command::Agent(AgentCommand::Install { start: s, .. }) => *s = start,
        _ if start => return Err("--start only applies to omni agent install".into()),
        _ => {}
    }
    if let Command::Why(why) = &mut command {
        if no_model && force_model {
            return Err("--model and --no-model contradict each other".into());
        }
        why.no_model = no_model;
        why.force_model = force_model;
    } else if no_model || force_model {
        return Err("--model and --no-model only apply to omni why".into());
    }
    match &mut command {
        Command::Act {
            yes: y,
            from: f,
            daemon: d,
            ..
        } => {
            *y = yes;
            *f = from;
            *d = daemon;
        }
        Command::Update {
            check: c,
            yes: y,
            restore: r,
        } if from.is_none() && !daemon => {
            if check && (yes || restore.is_some()) {
                return Err("--check only looks; it cannot be given --yes or --restore".into());
            }
            *c = check;
            *y = yes;
            *r = restore;
        }
        _ if yes || from.is_some() || daemon => {
            return Err(
                "--yes applies to omni act and omni update; --from and --daemon to omni act".into(),
            );
        }
        _ if check || restore.is_some() => {
            return Err("--check and --restore only apply to omni update".into());
        }
        _ => {}
    }
    match &mut command {
        Command::Start { brief: b } => *b = brief,
        _ if brief => return Err("--brief only applies to omni start".into()),
        _ => {}
    }
    if let Command::Decide(decide) = &mut command {
        decide.options = options;
        decide.question = question;
        decide.min_confidence = min_confidence.unwrap_or(0);
        decide.each_line = each_line;
        if decide.options.len() < 2 {
            return Err("decide between what? give two or more: --choose a,b,c".into());
        }
        let mut names: Vec<&str> = decide.options.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|w| w[0] == w[1]) || names.contains(&"") {
            return Err("each option must have a name, and a name of its own".into());
        }
        if decide.each_line && !decide.text.is_empty() {
            return Err("--each-line reads the lines from stdin, so give no text".into());
        }
    } else if !options.is_empty() || question.is_some() || min_confidence.is_some() || each_line {
        return Err(
            "--choose, --option, --question, --min-confidence and --each-line only apply \
             to omni decide"
                .into(),
        );
    }
    match &mut command {
        Command::EvalRouter { decider: d } => *d = decider,
        _ if decider.is_some() => {
            return Err("--decider only applies to omni eval router".into());
        }
        _ => {}
    }
    if benchmark {
        match &mut command {
            Command::Doctor { offline: true, .. } => {
                return Err("--benchmark measures the model, so it cannot be --offline".into())
            }
            Command::Doctor { benchmark: b, .. } => *b = true,
            _ => return Err("--benchmark only applies to omni doctor".into()),
        }
    }
    Ok(invocation(command, json, verbose))
}

fn invocation(command: Command, json: bool, verbose: bool) -> Invocation {
    Invocation {
        command,
        json,
        verbose,
    }
}

/// "0.6" as 600 thousandths.
fn parse_confidence(value: &str) -> Result<u16, String> {
    match value.parse::<f64>() {
        Ok(v) if (0.0..=1.0).contains(&v) => Ok((v * 1000.0).round() as u16),
        _ => Err(format!(
            "--min-confidence is {value:?}; it is a number from 0 to 1"
        )),
    }
}

fn parse_decider(value: &str) -> Result<String, String> {
    match value {
        "model" | "decisions" => Ok(value.to_string()),
        other => Err(format!(
            "unknown decider '{other}' (expected 'model' or 'decisions')"
        )),
    }
}

fn parse_planner(value: &str) -> Result<PlannerChoice, String> {
    match value {
        "stub" => Ok(PlannerChoice::Stub),
        "model" => Ok(PlannerChoice::Model),
        other => Err(format!(
            "unknown planner '{other}' (expected 'model' or 'stub')"
        )),
    }
}

fn command_from(
    positional: Vec<String>,
    planner: PlannerChoice,
    install: Install,
    offline: bool,
    dry_run: bool,
) -> Result<Command, String> {
    let Some(first) = positional.first() else {
        return Ok(Command::Inbox);
    };
    let rest = &positional[1..];

    match first.as_str() {
        "ask" => {
            let intent = rest.join(" ");
            if intent.trim().is_empty() {
                return Err("ask what? e.g. omni ask \"back up my photos nightly\"".into());
            }
            Ok(Command::Ask(Ask {
                intent,
                planner,
                install,
            }))
        }
        // `omni capabilities backup-pictures` is what people type instead of
        // `omni show`, so accept it rather than correcting them.
        "capabilities" | "caps" => match rest.first() {
            Some(name) => Ok(Command::Show { name: name.clone() }),
            None => Ok(Command::Capabilities),
        },
        "show" => match rest.first() {
            Some(name) => Ok(Command::Show { name: name.clone() }),
            None => Err("show which capability? omni capabilities lists them".into()),
        },
        "parts" => Ok(Command::Parts),
        "devices" => Ok(Command::Devices),
        "fix" => match rest.first() {
            Some(name) => Ok(Command::Fix {
                name: name.clone(),
                dry_run,
            }),
            None => Err("fix which device? omni devices lists them".into()),
        },
        "doctor" => Ok(Command::Doctor {
            offline,
            benchmark: false,
        }),
        "eval" if rest.first().map(String::as_str) == Some("router") => {
            Ok(Command::EvalRouter { decider: None })
        }
        "eval" => Ok(Command::Eval { planner }),
        "act" => match rest.first() {
            Some(id) => Ok(Command::Act {
                id: id.clone(),
                arg: rest.get(1..).filter(|r| !r.is_empty()).map(|r| r.join(" ")),
                yes: false,
                from: None,
                daemon: false,
            }),
            None => Err("act on what? omni actions lists them".into()),
        },
        "actions" => Ok(Command::Actions),
        "agent" | "agents" => agent_command(rest).map(Command::Agent),
        "events" => Ok(Command::Events),
        "secure-boot" => match rest.first().map(String::as_str) {
            None | Some("status") => Ok(Command::SecureBoot { setup: false }),
            Some("setup") => Ok(Command::SecureBoot { setup: true }),
            Some(other) => Err(format!(
                "omni secure-boot {other}? It takes status (the default) or setup"
            )),
        },
        "update" | "upgrade" => Ok(Command::Update {
            check: false,
            yes: false,
            restore: None,
        }),
        "mcp" => Ok(Command::Mcp),
        "changes" => Ok(Command::Changes {
            id: rest.first().cloned(),
        }),
        "approve" => match rest.first() {
            Some(id) => Ok(Command::Approve { id: id.clone() }),
            None => Err("approve which change? omni changes lists them".into()),
        },
        "reject" => match rest.first() {
            Some(id) => Ok(Command::Reject {
                id: id.clone(),
                reason: rest[1..].join(" "),
            }),
            None => Err("reject which change? omni changes lists them".into()),
        },
        "undo" => match rest.first() {
            Some(id) => Ok(Command::Undo { id: id.clone() }),
            None => Err("undo which change? omni changes lists them".into()),
        },
        "start" => Ok(Command::Start { brief: false }),
        "wifi" | "wi-fi" => crate::wifi::parse(rest).map(Command::Wifi),
        "decide" => Ok(Command::Decide(Decide {
            text: rest.to_vec(),
            ..Decide::default()
        })),
        "chat" => Ok(Command::Chat {
            question: rest.to_vec(),
        }),
        "intent" => Ok(Command::Intent {
            words: rest.to_vec(),
        }),
        "why" => Ok(Command::Why(Why {
            run: rest.to_vec(),
            ..Why::default()
        })),
        "help" => Ok(Command::Help),
        "version" => Ok(Command::Version),
        _ => {
            // Several words with no recognised subcommand is a request.
            if positional.len() >= 2 {
                return Ok(Command::Ask(Ask {
                    intent: positional.join(" "),
                    planner,
                    install,
                }));
            }
            Err(match nearest_subcommand(first) {
                Some(suggestion) => format!("no command '{first}'. Did you mean '{suggestion}'?"),
                None => format!(
                    "no command '{first}'. To ask for something, use more than one word, \
                     or omni ask \"{first} ...\""
                ),
            })
        }
    }
}

fn agent_command(rest: &[String]) -> Result<AgentCommand, String> {
    let words: Vec<&str> = rest.iter().map(String::as_str).collect();
    let name = |verb: &str| -> Result<String, String> {
        match words.get(1) {
            Some(name) if words.len() == 2 => Ok((*name).to_string()),
            Some(_) => Err(format!("omni agent {verb} takes one agent name")),
            None => Err(format!(
                "omni agent {verb} which agent? omni agent list shows them"
            )),
        }
    };
    match words.first().copied() {
        None | Some("list") => Ok(AgentCommand::List),
        Some("install") => match words.get(1..) {
            Some([dir]) => Ok(AgentCommand::Install {
                dir: (*dir).to_string(),
                start: false,
            }),
            _ => Err("omni agent install <directory>: the directory holding agent.toml".into()),
        },
        Some("start") => Ok(AgentCommand::Start {
            name: name("start")?,
        }),
        Some("stop") => Ok(AgentCommand::Stop {
            name: name("stop")?,
        }),
        Some("pause") => Ok(AgentCommand::Pause {
            name: name("pause")?,
        }),
        Some("resume") => Ok(AgentCommand::Resume {
            name: name("resume")?,
        }),
        Some("remove") => Ok(AgentCommand::Remove {
            name: name("remove")?,
        }),
        Some("logs") => Ok(AgentCommand::Logs {
            name: name("logs")?,
        }),
        Some("budget") => {
            let Some(agent) = words.get(1) else {
                return Err("omni agent budget which agent?".into());
            };
            let number = |word: &str| -> Result<u64, String> {
                word.parse::<u64>()
                    .map_err(|_| format!("{word:?} is not a number of tokens"))
            };
            let tokens_per_day = words.get(2).map(|w| number(w)).transpose()?;
            let max_tokens_per_request = words
                .get(3)
                .map(|w| {
                    number(w).and_then(|n| {
                        u32::try_from(n).map_err(|_| format!("{n} tokens a request is too many"))
                    })
                })
                .transpose()?;
            if words.len() > 4 {
                return Err(
                    "omni agent budget <name> [<tokens a day> [<tokens a request>]]".into(),
                );
            }
            Ok(AgentCommand::Budget {
                name: (*agent).to_string(),
                tokens_per_day,
                max_tokens_per_request,
            })
        }
        Some(other) => Err(format!(
            "no agent command '{other}': install, list, start, stop, pause, resume, logs, \
             budget, remove"
        )),
    }
}

/// Edit distance 1-2 from a real subcommand, same rule as the shell handler.
fn nearest_subcommand(word: &str) -> Option<&'static str> {
    SUBCOMMANDS
        .iter()
        .map(|candidate| (edit_distance(word, candidate), *candidate))
        .filter(|(distance, _)| *distance <= 2)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// Levenshtein, two rows. Small inputs, so the allocation does not matter and
/// the clarity does.
pub fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];

    for (i, l) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, r) in right.iter().enumerate() {
            let substitution = previous[j] + usize::from(l != r);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

pub const HELP: &str = "\
omni — ask the machine for what you want.

USAGE
  omni start                    what Omnia is, what to try first, and whether
                                its models are downloaded and running
  omni                          what happened, and what needs you
  omni ask \"<what you want>\"    build it if this machine cannot do it yet
  omni <what you want>          the same, without the word 'ask'
  omni capabilities             what this machine has taught itself
  omni show <name>              one capability: its plan, reach and proof
  omni parts                    the vetted parts a plan may be built from
  omni devices                  what hardware is here, and what drives it
  omni fix <name>               work down the driver ladder for one device
  omni doctor                   re-run every test this machine relies on
  omni doctor --benchmark       how fast the local model is on this machine
  omni secure-boot [setup]      whether Secure Boot is on and Omnia's module
                                key is enrolled; setup does what an older
                                install needs to boot with it (root)
  omni events                   what the daemon has seen: failed units, full
                                disks, memory pressure, heat, kernel events
  omni eval                     score this machine's planner against the frozen
                                capability set. Run it after changing the model
  omni eval router              score the router (rules, then the model) on its
                                frozen set of typed lines. --decider decisions
                                scores the decision model in the model's place
  omni update                   install Ubuntu's updates and Omnia's own, then
                                check Omnia's services, the guard and the
                                daemon; Omnia's part is taken back if any is
                                worse. Needs root; asks first unless --yes
  omni update --check           what would be updated, changing nothing
  omni wifi                     the network, and the Wi-Fi networks in range
  omni wifi connect NAME        join a Wi-Fi network; asks for its password.
                                --hidden for one that does not show. Needs root
  omni wifi forget NAME         leave it, and forget its password. Needs root

ASK THE MACHINE
  omni chat                     a conversation about this machine: disk, memory,
                                what is running, ports, services, logs. It looks
                                before it answers, and never runs anything
  omni chat <question>          one answer
  <sentence>                    typed at the prompt, a sentence that is not a
                                command is routed: a question is answered, an
                                action like 'restart nginx' is shown and run on
                                a yes, and a request like 'back up my photos
                                every night' is offered for building. Rules
                                decide the clear cases, the decision model (or
                                the local model) the rest. OMNIA_INTENT=0 turns
                                it off
  omni actions                  the actions a sentence can ask for, and the
                                ones done here, with how to undo them
  omni act <action> [<arg>]     run one of them yourself. Needs root, shows the
                                command, and asks first unless given --yes
  omni decide <text> --choose a,b,c
                                which option fits the text, and how sure the
                                decision model is. No text: it reads stdin;
                                --each-line decides each line of it. Fetch the
                                model first: sudo omnia-modeld fetch decisions

WHEN SOMETHING FAILS
  omni why                      explain the last command that failed in this
                                shell. The shell hook offers it, as plain 'why'
  omni why -- <command>         run a command and explain it if it fails
  <command> 2>&1 | omni why     explain whatever is piped in

AGENTS
  omni mcp                      serve an AI agent over MCP on stdio. It can read
                                the parts and propose changes; it cannot apply
                                them. Start it as root: sudo -n omni mcp
  omni changes [<id>]           what agents proposed, and what became of it
  omni approve <id>             approve and apply a proposed change. Needs root
                                and a person at a terminal
  omni reject <id> [<reason>]   close a proposal without changing anything
  omni undo <id>                remove an applied change from this machine, or
                                take back an action

  Agents are installed and run like applications, each as its own user, in
  the guard's slice, within its manifest's memory, CPU and model budget:
  omni agent install <dir>      build the agent in <dir> (its agent.toml and
                                files) into a package and install it. Needs
                                root. --start starts it too
  omni agent list               installed agents: version, state, model today
  omni agent start|stop <name>  run it (or its timer), or stop it
  omni agent pause|resume <name>
                                freeze it where it stands, and thaw it
  omni agent logs <name>        what it wrote to the journal
  omni agent budget <name> [<tokens a day> [<tokens a request>]]
                                its model budget and today's use, or set it
  omni agent remove <name>      uninstall it; its state is kept until purged
  Every change is in the ledger: omni actions, and omni undo <id>.

OPTIONS
  --planner model|stub   how the intent becomes a plan. 'model' (default) asks
                         the local model; 'stub' is deterministic and needs no
                         model, but only understands backup requests
  --decider model|decisions
                         eval router only: what decides the lines the rules
                         leave unclear. Default: [router] decider
  --install              install the built package even if that needs root
  --no-install           build the package but leave it uninstalled
  --offline              doctor only: skip anything that touches the model
  --benchmark            doctor only: measure the model instead of testing
  --dry-run              fix only: say what would be tried, change nothing
  --no-model             why only: evidence and rules, ask no model
  --model                why only: ask a model even when a rule settles it
  --choose a,b,c         decide only: the options
  --option name=meaning  decide only: one option, and what it means
  --question <text>      decide only: what to ask. Short options and a short
                         question work best; the model reads 512 tokens
  --min-confidence <n>   decide only: below this (0 to 1), answer unsure and
                         exit 3
  --each-line            decide only: one decision per line of stdin
  --json                 machine-readable output
  -v, --verbose          debug logging, including model cache statistics
  -h, --help             this
  -V, --version          version

EXIT CODES
  0  it worked            5  the model backend is not answering
  1  I/O failure          6  a test did not pass (eval: a case failed)
  2  bad usage or config   7  the sandbox refused the access a plan needed
  3  a fix needs a decision, or decide was not sure enough
  4  no model at that tier 8  no plan survived validation; nothing was built
";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Invocation, String> {
        parse(args.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn agent_commands_parse() {
        let agent = |args: &[&str]| match parse_args(args).map(|i| i.command) {
            Ok(Command::Agent(command)) => Ok(command),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e),
        };
        assert_eq!(agent(&["agent"]).unwrap(), AgentCommand::List);
        assert_eq!(agent(&["agents", "list"]).unwrap(), AgentCommand::List);
        assert_eq!(
            agent(&["agent", "install", "./hello", "--start"]).unwrap(),
            AgentCommand::Install {
                dir: "./hello".into(),
                start: true
            }
        );
        assert_eq!(
            agent(&["agent", "pause", "hello"]).unwrap(),
            AgentCommand::Pause {
                name: "hello".into()
            }
        );
        assert_eq!(
            agent(&["agent", "budget", "hello", "9000", "64"]).unwrap(),
            AgentCommand::Budget {
                name: "hello".into(),
                tokens_per_day: Some(9000),
                max_tokens_per_request: Some(64)
            }
        );
        assert!(agent(&["agent", "start"]).is_err());
        assert!(agent(&["agent", "start", "a", "b"]).is_err());
        assert!(agent(&["agent", "budget", "hello", "lots"]).is_err());
        assert!(agent(&["agent", "fly", "hello"]).is_err());
        assert!(parse_args(&["agent", "start", "hello", "--start"]).is_err());
    }

    #[test]
    fn secure_boot_shows_by_default_and_sets_up_when_asked() {
        let parsed = |args: &[&str]| parse_args(args).map(|i| i.command);
        assert_eq!(
            parsed(&["secure-boot"]),
            Ok(Command::SecureBoot { setup: false })
        );
        assert_eq!(
            parsed(&["secure-boot", "status"]),
            Ok(Command::SecureBoot { setup: false })
        );
        assert_eq!(
            parsed(&["secure-boot", "setup"]),
            Ok(Command::SecureBoot { setup: true })
        );
        assert!(parsed(&["secure-boot", "off"]).is_err());
    }

    #[test]
    fn no_arguments_is_the_inbox() {
        assert_eq!(parse_args(&[]).unwrap().command, Command::Inbox);
    }

    #[test]
    fn ask_joins_the_rest_into_one_intent() {
        let invocation = parse_args(&["ask", "back", "up", "my", "photos"]).unwrap();
        match invocation.command {
            Command::Ask(ask) => assert_eq!(ask.intent, "back up my photos"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn several_bare_words_are_an_intent_without_the_word_ask() {
        let invocation = parse_args(&["back", "up", "my", "photos"]).unwrap();
        match invocation.command {
            Command::Ask(ask) => assert_eq!(ask.intent, "back up my photos"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_unrecognised_word_is_a_typo_not_a_request() {
        // The whole point: 'doctro' must not become a planning request.
        let err = parse_args(&["doctro"]).unwrap_err();
        assert!(err.contains("doctor"), "suggests the real command: {err}");
    }

    #[test]
    fn an_unrecognised_word_with_no_near_match_explains_how_to_ask() {
        let err = parse_args(&["quixotic"]).unwrap_err();
        assert!(err.contains("omni ask"), "{err}");
    }

    #[test]
    fn flags_may_follow_the_intent() {
        let invocation = parse_args(&["ask", "back up photos", "--planner=stub"]).unwrap();
        match invocation.command {
            Command::Ask(ask) => {
                assert_eq!(ask.planner, PlannerChoice::Stub);
                assert_eq!(ask.intent, "back up photos");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn planner_accepts_a_separate_value() {
        let invocation = parse_args(&["--planner", "stub", "ask", "back up photos"]).unwrap();
        match invocation.command {
            Command::Ask(ask) => assert_eq!(ask.planner, PlannerChoice::Stub),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_default_planner_is_the_model() {
        // Never silently downgrade: a build that used the stub must have been
        // asked for, because the stub's opinion of where photos live is fixed.
        let invocation = parse_args(&["ask", "back up photos"]).unwrap();
        match invocation.command {
            Command::Ask(ask) => assert_eq!(ask.planner, PlannerChoice::Model),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_double_dash_protects_an_intent_that_looks_like_a_flag() {
        let invocation = parse_args(&["ask", "--", "--json", "everything"]).unwrap();
        match invocation.command {
            Command::Ask(ask) => assert_eq!(ask.intent, "--json everything"),
            other => panic!("{other:?}"),
        }
        assert!(!invocation.json, "the flag after -- was not consumed");
    }

    #[test]
    fn unknown_options_are_refused_rather_than_ignored() {
        let err = parse_args(&["ask", "--plnner=stub", "back up photos"]).unwrap_err();
        assert!(err.contains("--plnner"), "{err}");
    }

    #[test]
    fn an_unknown_planner_lists_the_real_ones() {
        let err = parse_args(&["ask", "x y", "--planner=magic"]).unwrap_err();
        assert!(err.contains("model") && err.contains("stub"), "{err}");
    }

    #[test]
    fn ask_with_nothing_to_ask_says_so() {
        let err = parse_args(&["ask"]).unwrap_err();
        assert!(err.contains("ask what"), "{err}");
    }

    #[test]
    fn capabilities_with_a_name_shows_that_one() {
        assert_eq!(
            parse_args(&["capabilities", "backup-pictures"])
                .unwrap()
                .command,
            Command::Show {
                name: "backup-pictures".into()
            }
        );
        assert_eq!(
            parse_args(&["caps"]).unwrap().command,
            Command::Capabilities
        );
    }

    #[test]
    fn install_defaults_to_auto_and_is_overridable_both_ways() {
        let choice = |args: &[&str]| match parse_args(args).unwrap().command {
            Command::Ask(ask) => ask.install,
            other => panic!("{other:?}"),
        };
        assert_eq!(choice(&["ask", "back up photos"]), Install::Auto);
        assert_eq!(
            choice(&["ask", "back up photos", "--install"]),
            Install::Always
        );
        assert_eq!(
            choice(&["ask", "back up photos", "--no-install"]),
            Install::Never
        );
    }

    #[test]
    fn chat_takes_a_question_or_nothing() {
        assert_eq!(
            parse_args(&["chat", "is", "my", "disk", "full"])
                .unwrap()
                .command,
            Command::Chat {
                question: vec!["is".into(), "my".into(), "disk".into(), "full".into()]
            }
        );
        assert_eq!(
            parse_args(&["chat"]).unwrap().command,
            Command::Chat { question: vec![] }
        );
    }

    #[test]
    fn decide_takes_options_and_its_own_flags_only() {
        let parsed = parse_args(&[
            "decide",
            "charged twice",
            "--choose",
            "billing, shipping",
            "--option",
            "technical=the app or the site is broken",
            "--min-confidence",
            "0.6",
        ])
        .unwrap();
        let Command::Decide(decide) = parsed.command else {
            panic!("{:?}", parsed.command)
        };
        assert_eq!(decide.text, ["charged twice"]);
        assert_eq!(
            decide.options,
            [
                ("billing".to_string(), None),
                ("shipping".to_string(), None),
                (
                    "technical".to_string(),
                    Some("the app or the site is broken".to_string())
                ),
            ]
        );
        assert_eq!(decide.min_confidence, 600);
        assert!(!decide.each_line);

        let each = parse_args(&["decide", "--each-line", "--choose", "a,b"]).unwrap();
        assert!(matches!(
            each.command,
            Command::Decide(Decide {
                each_line: true,
                ..
            })
        ));

        // Two options at least, each named once; bars from 0 to 1.
        assert!(parse_args(&["decide", "x", "--choose", "a"]).is_err());
        assert!(parse_args(&["decide", "x", "--choose", "a,a"]).is_err());
        assert!(parse_args(&["decide", "x", "--choose", "a,b", "--min-confidence", "2"]).is_err());
        assert!(parse_args(&["decide", "x", "--each-line", "--choose", "a,b"]).is_err());
        // Its flags belong to it alone.
        assert!(parse_args(&["chat", "hi there", "--choose", "a,b"]).is_err());
    }

    #[test]
    fn intent_takes_the_line_verbatim_after_the_separator() {
        // The shell hook passes the words after `--`, so a line with
        // option-like words in it is never read as omni's own options.
        assert_eq!(
            parse_args(&["intent", "--", "what", "does", "--json", "mean"])
                .unwrap()
                .command,
            Command::Intent {
                words: vec!["what".into(), "does".into(), "--json".into(), "mean".into()]
            }
        );
    }

    #[test]
    fn doctor_takes_offline() {
        assert_eq!(
            parse_args(&["doctor", "--offline"]).unwrap().command,
            Command::Doctor {
                offline: true,
                benchmark: false
            }
        );
    }

    #[test]
    fn benchmark_is_a_doctor_mode_that_needs_the_model() {
        assert_eq!(
            parse_args(&["doctor", "--benchmark"]).unwrap().command,
            Command::Doctor {
                offline: false,
                benchmark: true
            }
        );
        let err = parse_args(&["doctor", "--benchmark", "--offline"]).unwrap_err();
        assert!(err.contains("offline"), "{err}");
        let err = parse_args(&["ask", "back up photos", "--benchmark"]).unwrap_err();
        assert!(err.contains("doctor"), "{err}");
    }

    #[test]
    fn only_omni_act_takes_daemon() {
        let parsed = |args: &[&str]| parse_args(args).map(|i| i.command);
        assert_eq!(
            parsed(&["act", "service.restart", "nginx", "--yes", "--daemon"]),
            Ok(Command::Act {
                id: "service.restart".into(),
                arg: Some("nginx".into()),
                yes: true,
                from: None,
                daemon: true,
            })
        );
        assert!(parsed(&["update", "--daemon"]).is_err());
        assert!(parsed(&["status", "--daemon"]).is_err());
    }

    #[test]
    fn update_takes_check_yes_and_restore_and_nothing_else_does() {
        let update = |args: &[&str]| parse_args(args).map(|i| i.command);
        assert_eq!(
            update(&["update"]),
            Ok(Command::Update {
                check: false,
                yes: false,
                restore: None
            })
        );
        assert_eq!(
            update(&["update", "--check"]),
            Ok(Command::Update {
                check: true,
                yes: false,
                restore: None
            })
        );
        assert_eq!(
            update(&["upgrade", "--yes"]),
            Ok(Command::Update {
                check: false,
                yes: true,
                restore: None
            })
        );
        assert_eq!(
            update(&["update", "--restore", "/var/lib/omnia/updates/1.json"]),
            Ok(Command::Update {
                check: false,
                yes: false,
                restore: Some("/var/lib/omnia/updates/1.json".into())
            })
        );
        assert!(update(&["update", "--check", "--yes"]).is_err());
        assert!(update(&["update", "--restore"]).is_err());
        assert!(update(&["update", "--from", "x"]).is_err());
        assert!(update(&["doctor", "--check"]).is_err());
        assert!(update(&["devices", "--yes"]).is_err());
    }

    #[test]
    fn help_and_version_short_circuit_everything_after_them() {
        // A broken argument list must still be able to reach the help text.
        assert_eq!(
            parse_args(&["--help", "--nonsense"]).unwrap().command,
            Command::Help
        );
        assert_eq!(parse_args(&["-V"]).unwrap().command, Command::Version);
    }

    #[test]
    fn the_help_text_documents_every_subcommand() {
        for subcommand in SUBCOMMANDS {
            if subcommand == "caps" {
                continue; // an alias, deliberately undocumented
            }
            assert!(
                HELP.contains(subcommand),
                "'{subcommand}' is missing from the help text"
            );
        }
    }

    #[test]
    fn why_takes_a_command_after_a_double_dash() {
        let invocation = parse_args(&["why", "--no-model", "--", "ls", "-la", "/nope"]).unwrap();
        assert_eq!(
            invocation.command,
            Command::Why(Why {
                run: vec!["ls".into(), "-la".into(), "/nope".into()],
                no_model: true,
                force_model: false,
            })
        );
        assert_eq!(
            parse_args(&["why"]).unwrap().command,
            Command::Why(Why::default())
        );
    }

    #[test]
    fn model_flags_belong_to_why_alone() {
        assert!(parse_args(&["doctor", "--no-model"]).is_err());
        assert!(parse_args(&["why", "--model", "--no-model"]).is_err());
    }

    #[test]
    fn edit_distance_is_symmetric_and_counts_single_edits() {
        assert_eq!(edit_distance("doctor", "doctor"), 0);
        assert_eq!(edit_distance("doctro", "doctor"), 2);
        assert_eq!(edit_distance("prts", "parts"), 1);
        assert_eq!(edit_distance("parts", "prts"), 1);
    }
}
