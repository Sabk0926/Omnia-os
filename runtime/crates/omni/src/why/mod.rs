//! `omni why`: explain the command that just failed.
//!
//! A command fails in a terminal. The shell hook prints one dim line, "exit 1 ·
//! type 'why' to see what happened", and records what failed. Typing `why`
//! lands here, and the explanation is built in three steps:
//!
//! 1. **Evidence.** Read-only probes of the machine, chosen by what failed:
//!    where the program is, who owns the paths it named, whether the disk is
//!    full, what holds the dpkg lock, what is listening on the port it could
//!    not reach. See [`evidence`].
//! 2. **Rules.** Some combinations of error and evidence admit one reading.
//!    Those are answered on the spot, with no model.
//! 3. **A model**, for everything else: the local one first, then the Claude
//!    API if `[explain] cloud = true`. It is given the evidence and asked to
//!    reason from it and cite it. See [`reason`].
//!
//! The output is always the same shape -- what failed, why, what to try --
//! followed by the evidence it rests on and who drew the conclusion. Nothing
//! suggested is run. A fix that changes the machine is the person's to make,
//! or an agent's to propose through `omni mcp`.
//!
//! # Where the failure comes from
//!
//! * `why` alone: the hook's record of the last failure in this shell. The
//!   command and its exit status always; what it printed only when
//!   `OMNIA_WHY_CAPTURE=1` was set before the hook loaded, because capturing
//!   stderr means a pipe in place of the terminal for every command.
//! * `why -- <command>`: runs the command once, showing its output as usual
//!   and keeping its stderr, then explains it if it failed. For the times the
//!   capture was off and the message matters.
//! * `<command> 2>&1 | why`: explains whatever is piped in.
//!
//! The failed command is never re-run behind the person's back. It may have
//! been `rm`, or a deploy.

pub(crate) mod evidence;
mod reason;
pub(crate) mod redact;

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use omnia_core::config::Config;
use omnia_core::{Error, Result};
use regex_lite::Regex;
use serde_json::json;

use crate::args::Why;
use evidence::{Conclusion, Evidence};
use reason::{Answer, Misses, Reasoner};

/// The most of a failure's output that is kept. Error messages that matter
/// fit in far less; this bounds the prompt, not the explanation.
const OUTPUT_LIMIT: usize = 64 * 1024;

/// Lines of output shown to a model: the start, where compilers put the
/// first error, and the end, where most programs put their last word.
const HEAD_LINES: usize = 40;
const TAIL_LINES: usize = 60;

/// One failed command, from wherever it was learned about.
#[derive(Debug, Clone)]
pub struct Failure {
    pub command: String,
    /// `None` when the output was piped in and the status is not known.
    pub status: Option<i32>,
    pub cwd: PathBuf,
    /// Seconds since the epoch, when it is known.
    pub time: Option<u64>,
    /// What it printed on stderr, when that was captured.
    pub output: Option<String>,
}

/// Who settled the explanation.
enum Source {
    Rules,
    Model(Reasoner),
    /// Nothing did: only the evidence can be shown.
    Nobody,
}

pub fn run(why: &Why, json: bool) -> Result<i32> {
    let config = Config::load(true)?;
    // `why` runs before the context, which is where logging is otherwise set
    // up; without this, `omni -v why` would show nothing more.
    omnia_core::log::init(&config.settings.general.log_level);
    let explain = &config.settings.explain;

    let Some(mut failure) = find_failure(why, json)? else {
        return Ok(1);
    };
    if failure.status == Some(0) {
        if !json {
            println!("It worked this time (exit 0), so there is nothing to explain.");
        }
        return Ok(0);
    }
    if let Some(output) = &failure.output {
        failure.output = Some(clean_output(output)).filter(|o| !o.trim().is_empty());
    }

    let evidence = evidence::gather(&failure);
    let conclusion = evidence::conclude(&failure, &evidence);

    let mut misses = Misses::default();
    let mut answer: Option<(Answer, Source)> = None;

    if let Some(conclusion) = &conclusion {
        if !why.force_model {
            answer = Some((from_conclusion(conclusion), Source::Rules));
        }
    }

    if answer.is_none() && !why.no_model {
        let prompt = reason::prompt(
            &system_facts(),
            &redact::redact(&request(&failure, &evidence)),
        );
        let mut reply = None;
        if explain.local {
            reply = reason::local(&config.settings.model, &prompt, &mut misses);
        }
        if reply.is_none() && explain.cloud {
            reply = reason::cloud(explain, &prompt, &mut misses);
        } else if reply.is_none() && !explain.cloud {
            misses.notes.push(
                "the Claude API is off; turn it on with `cloud = true` under [explain] in \
                 ~/.config/omnia/config.toml"
                    .into(),
            );
        }
        if let Some((model_answer, reasoner)) = reply {
            answer = Some((model_answer, Source::Model(reasoner)));
        }
    }

    // Asked for a model and none answered: the rules' answer still stands.
    if answer.is_none() {
        if let Some(conclusion) = &conclusion {
            answer = Some((from_conclusion(conclusion), Source::Rules));
        }
    }

    let (answer, source) = match answer {
        Some((answer, source)) => (Some(answer), source),
        None => (None, Source::Nobody),
    };

    if json {
        println!(
            "{}",
            to_json(&failure, &evidence, answer.as_ref(), &source, &misses)
        );
    } else {
        print!(
            "{}",
            render(
                &failure,
                &evidence,
                answer.as_ref(),
                &source,
                &misses,
                why.no_model
            )
        );
    }

    Ok(match source {
        Source::Nobody => 5,
        _ => 0,
    })
}

fn from_conclusion(conclusion: &Conclusion) -> Answer {
    Answer {
        what: conclusion.what.clone(),
        why: conclusion.why.clone(),
        try_these: conclusion.try_these.clone(),
    }
}

// --- finding the failure ---------------------------------------------------

fn find_failure(why: &Why, json: bool) -> Result<Option<Failure>> {
    if !why.run.is_empty() {
        return Ok(Some(run_and_capture(&why.run, json)?));
    }
    if piped_into_us() {
        if let Some(output) = read_piped()? {
            return Ok(Some(Failure {
                command: String::new(),
                status: None,
                cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
                time: Some(now()),
                output: Some(output),
            }));
        }
    }
    match from_record() {
        Ok(Some(failure)) => Ok(Some(failure)),
        Ok(None) => {
            eprintln!(
                "Nothing to explain: no failed command has been recorded in this shell.\n\
                 The shell hook records them; it loads in new interactive shells, or now with:\n\
                 \n    source /usr/share/omnia/shell/omnia.{}\n\n\
                 Or explain one directly:  why -- <command>   or   <command> 2>&1 | why",
                if std::env::var("ZSH_VERSION").is_ok() {
                    "zsh"
                } else {
                    "bash"
                }
            );
            Ok(None)
        }
        Err(why) => {
            eprintln!("omni why: {why}");
            Ok(None)
        }
    }
}

/// Run the command once, passing its output through and keeping its stderr.
/// With `json`, the command's own stdout goes to stderr, so that stdout holds
/// nothing but the answer for whatever is parsing it.
fn run_and_capture(argv: &[String], json: bool) -> Result<Failure> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let command = argv
        .iter()
        .map(|word| shell_word(word))
        .collect::<Vec<_>>()
        .join(" ");
    let started = now();

    let mut command_to_run = Command::new(&argv[0]);
    command_to_run.args(&argv[1..]).stderr(Stdio::piped());
    if json {
        use std::os::fd::AsFd as _;
        let stderr = std::io::stderr()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| Error::io("duplicating stderr", e))?;
        command_to_run.stdout(Stdio::from(stderr));
    }
    let mut child = match command_to_run.spawn() {
        Ok(child) => child,
        // The shell's own codes for these, so the rules read them the same.
        Err(e) => {
            let status = match e.kind() {
                std::io::ErrorKind::NotFound => 127,
                std::io::ErrorKind::PermissionDenied => 126,
                _ => 126,
            };
            let message = match e.kind() {
                std::io::ErrorKind::NotFound => format!("{}: command not found", argv[0]),
                _ => format!("{}: {e}", argv[0]),
            };
            eprintln!("{message}");
            return Ok(Failure {
                command,
                status: Some(status),
                cwd,
                time: Some(started),
                output: Some(message),
            });
        }
    };

    let mut kept = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let mut buf = [0u8; 8192];
        let mut terminal = std::io::stderr();
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = terminal.write_all(&buf[..n]);
                    kept.extend_from_slice(&buf[..n]);
                    if kept.len() > OUTPUT_LIMIT * 2 {
                        kept.drain(..kept.len() - OUTPUT_LIMIT);
                    }
                }
            }
        }
    }
    let status = child
        .wait()
        .map_err(|e| Error::io(format!("waiting for {}", argv[0]), e))?;
    let status = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1);

    Ok(Failure {
        command,
        status: Some(status),
        cwd,
        time: Some(started),
        output: Some(String::from_utf8_lossy(&tail_bytes(&kept, OUTPUT_LIMIT)).into_owned()),
    })
}

/// Is stdin the output of a command piped into us, as in `make 2>&1 | why`?
///
/// Not just "stdin is not a terminal". `ssh host omni why`, an editor's task
/// runner or a supervisor can hand us a pipe that nobody will ever write to
/// or close, and reading it would hang forever. So it counts as piped when
/// something is already waiting on it (data, or the end of it), or when a
/// process in our own pipeline -- our process group -- holds its write end.
fn piped_into_us() -> bool {
    if std::io::stdin().is_terminal() {
        return false;
    }
    let Ok(target) = std::fs::read_link("/proc/self/fd/0") else {
        return false;
    };
    let target = target.to_string_lossy().into_owned();
    if !target.starts_with("pipe:") {
        // A file redirected in (`why < log`) has an end; /dev/null is empty.
        return true;
    }
    // A pipeline's members start together, and the writer may not have set
    // up its output yet. Two looks, a moment apart.
    for wait_ms in [20, 200] {
        if stdin_ready(wait_ms) || writer_in_our_pipeline(&target) {
            return true;
        }
    }
    false
}

/// Data, or the end of the pipe, is waiting on stdin.
fn stdin_ready(wait_ms: i32) -> bool {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }
    const POLLIN: i16 = 0x1;
    const POLLHUP: i16 = 0x10;
    let mut fd = PollFd {
        fd: 0,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, and its count says one.
    let ready = unsafe { poll(&mut fd, 1, wait_ms) };
    ready > 0 && fd.revents & (POLLIN | POLLHUP) != 0
}

/// Does another process in our process group write into our stdin?
fn writer_in_our_pipeline(pipe: &str) -> bool {
    let Some(group) = process_group("self") else {
        return false;
    };
    let me = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.filter_map(std::io::Result::ok).any(|entry| {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if pid == me || !pid.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if process_group(&pid) != Some(group) {
            return false;
        }
        ["1", "2"].iter().any(|fd| {
            std::fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                .is_ok_and(|link| link.to_string_lossy() == pipe)
        })
    })
}

fn process_group(pid: &str) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // pid (comm) state ppid pgrp ...; comm may hold spaces and parentheses.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(2)?.parse().ok()
}

/// Whatever was piped in, echoed through so it is not lost from the screen.
fn read_piped() -> Result<Option<String>> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    let mut stdin = std::io::stdin().lock();
    let mut terminal = std::io::stderr();
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = terminal.write_all(&buf[..n]);
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > OUTPUT_LIMIT * 2 {
                    kept.drain(..kept.len() - OUTPUT_LIMIT);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::io("reading what was piped in", e)),
        }
    }
    let text = String::from_utf8_lossy(&tail_bytes(&kept, OUTPUT_LIMIT)).into_owned();
    Ok(Some(text).filter(|t| !t.trim().is_empty()))
}

/// The hook's record of the last failure in the shell that ran us.
fn from_record() -> std::result::Result<Option<Failure>, String> {
    let dir = match checked_dir(&omnia_core::paths::runtime_dir().join("why")) {
        Ok(Some(dir)) => dir,
        Ok(None) => return Ok(None),
        Err(e) => return Err(e),
    };
    let shell = shell_pid();
    let record = dir.join(format!("{shell}.failure"));
    let Ok(text) = read_owned(&record) else {
        return Ok(None);
    };
    let Some(mut record) = parse_record(&text) else {
        return Err(format!(
            "{} is not a record this version understands",
            record.display()
        ));
    };

    let log = dir.join(format!("{shell}.stderr"));
    if let (Some(start), Ok(bytes)) = (record.stderr_start, read_owned_bytes(&log)) {
        let end = record.stderr_end.unwrap_or(bytes.len() as u64);
        let (start, end) = (start as usize, (end as usize).min(bytes.len()));
        if start < end {
            let slice = tail_bytes(&bytes[start..end], OUTPUT_LIMIT);
            record.failure.output = Some(String::from_utf8_lossy(&slice).into_owned());
        }
    }
    Ok(Some(record.failure))
}

struct Record {
    failure: Failure,
    stderr_start: Option<u64>,
    stderr_end: Option<u64>,
}

/// `key value` lines, `command` last because it runs to the end of the file:
/// a command can span lines, and nothing after it needs to be found.
fn parse_record(text: &str) -> Option<Record> {
    let mut status = None;
    let mut time = None;
    let mut cwd = None;
    let mut stderr_start = None;
    let mut stderr_end = None;
    let mut command = None;

    let mut rest = text;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "status" => status = value.trim().parse().ok(),
            "time" => time = value.trim().parse().ok(),
            "cwd" => cwd = Some(PathBuf::from(value)),
            "stderr_start" => stderr_start = value.trim().parse().ok(),
            "stderr_end" => stderr_end = value.trim().parse().ok(),
            "command" => {
                let full = &rest["command ".len().min(rest.len())..];
                command = Some(full.trim_end_matches('\n').to_string());
                break;
            }
            _ => {}
        }
        rest = after;
    }

    Some(Record {
        failure: Failure {
            command: command?,
            status: Some(status?),
            cwd: cwd.unwrap_or_else(|| PathBuf::from("/")),
            time,
            output: None,
        },
        stderr_start,
        stderr_end,
    })
}

/// The shell that ran us. The hook's `why` function passes its own PID; run
/// as `omni why`, the parent is the shell.
fn shell_pid() -> u32 {
    if let Some(pid) = std::env::var("OMNIA_WHY_SHELL")
        .ok()
        .and_then(|pid| pid.parse().ok())
    {
        return pid;
    }
    extern "C" {
        fn getppid() -> i32;
    }
    // SAFETY: getppid takes no arguments and cannot fail.
    unsafe { getppid() as u32 }
}

/// A directory only this user controls, made if missing: where the request to
/// a model is staged.
pub(crate) fn private_dir() -> std::io::Result<PathBuf> {
    let base = omnia_core::paths::runtime_dir();
    for dir in [base.clone(), base.join("why")] {
        if !dir.exists() {
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
    }
    let dir = base.join("why");
    match checked_dir(&dir) {
        Ok(Some(dir)) => Ok(dir),
        Ok(None) => Err(std::io::Error::other(format!("{} vanished", dir.display()))),
        Err(e) => Err(std::io::Error::other(e)),
    }
}

/// The directory, if it exists and nobody else could have written into it.
///
/// The fallback runtime directory is under /tmp, where anyone could create
/// `/tmp/omnia-1000` first and fill it with a record of their choosing. So a
/// directory that is not ours, or that others can write, is refused outright.
fn checked_dir(dir: &Path) -> std::result::Result<Option<PathBuf>, String> {
    let euid = crate::context::effective_uid();
    for path in [dir.parent(), Some(dir)].into_iter().flatten() {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.is_dir() || meta.uid() != euid || meta.permissions().mode() & 0o022 != 0 {
                    return Err(format!(
                        "{} is not a private directory owned by you; refusing to read it",
                        path.display()
                    ));
                }
            }
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(dir.to_path_buf()))
}

fn read_owned_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.uid() != crate::context::effective_uid() {
        return Err(std::io::Error::other("not a file of ours"));
    }
    std::fs::read(path)
}

fn read_owned(path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&read_owned_bytes(path)?).into_owned())
}

// --- what goes to a model --------------------------------------------------

fn request(failure: &Failure, evidence: &Evidence) -> String {
    let mut out = String::new();
    if failure.command.is_empty() {
        out.push_str("command: not known (its output was piped in)\n");
    } else {
        let _ = writeln!(out, "command: {}", failure.command);
    }
    match failure.status {
        Some(status) => {
            let _ = writeln!(out, "exit status: {}", evidence::status_meaning(status));
        }
        None => out.push_str("exit status: not known\n"),
    }
    let _ = writeln!(out, "working directory: {}", failure.cwd.display());
    match &failure.output {
        Some(output) => {
            let _ = writeln!(out, "\nwhat it printed:\n{}", excerpt(output));
        }
        None => out.push_str(
            "\nwhat it printed: not captured. Reason from the command, the status and the \
             evidence, and say that the error message itself was not available.\n",
        ),
    }
    let _ = write!(out, "\nevidence:\n{}", evidence.render());
    out
}

/// The start and the end of long output, with the cut marked.
fn excerpt(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() <= HEAD_LINES + TAIL_LINES {
        return output.trim_end().to_string();
    }
    format!(
        "{}\n[... {} lines omitted ...]\n{}",
        lines[..HEAD_LINES].join("\n"),
        lines.len() - HEAD_LINES - TAIL_LINES,
        lines[lines.len() - TAIL_LINES..].join("\n")
    )
}

/// The machine, briefly: what release, what kernel, what architecture. The
/// same on every request, so it sits in the cacheable half of the prompt.
fn system_facts() -> String {
    let release = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map(|name| name.trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "Linux".into());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|k| k.trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    format!(
        "{release}, kernel {kernel}, {}. The person's shell is {}.",
        std::env::consts::ARCH,
        std::env::var("SHELL").unwrap_or_else(|_| "bash".into())
    )
}

/// Terminal output as text: colours and cursor movement removed, and each
/// progress bar reduced to its last frame.
fn clean_output(text: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    let ansi = ANSI.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
            .expect("escape pattern is valid")
    });
    let stripped = ansi.replace_all(text, "");
    stripped
        .lines()
        .map(|line| {
            line.rsplit('\r')
                .find(|part| !part.is_empty())
                .unwrap_or("")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// --- showing the answer ----------------------------------------------------

fn render(
    failure: &Failure,
    evidence: &Evidence,
    answer: Option<&Answer>,
    source: &Source,
    misses: &Misses,
    no_model: bool,
) -> String {
    let mut out = String::new();
    let width = 78;

    let command = if failure.command.is_empty() {
        "Output piped into why".to_string()
    } else {
        format!("`{}`", redact::redact(&one_line(&failure.command, 60)))
    };
    let mut header = format!("\n{command}");
    if let Some(status) = failure.status {
        let _ = write!(header, " failed, exit {status}");
    }
    if let Some(time) = failure.time {
        let _ = write!(header, " · {}", crate::render::relative(time, now()));
    }
    let _ = writeln!(out, "{header}\n");

    match answer {
        Some(answer) => {
            block(
                &mut out,
                "What failed",
                &redact::redact(&answer.what),
                width,
            );
            block(&mut out, "Why", &redact::redact(&answer.why), width);
            for (i, item) in answer.try_these.iter().enumerate() {
                let label = if i == 0 { "Try" } else { "" };
                block(&mut out, label, &redact::redact(item), width);
            }
        }
        None => {
            let what = match (failure.status, failure.command.is_empty()) {
                (Some(status), false) => format!(
                    "`{}` exited with status {status}",
                    redact::redact(&one_line(&failure.command, 50))
                ),
                (Some(status), true) => format!("it exited with status {status}"),
                (None, _) => "the output alone does not say".into(),
            };
            block(&mut out, "What failed", &what, width);
            block(
                &mut out,
                "Why",
                "Not settled. The evidence below is what this machine shows; no rule fits it \
                 and no model was available to reason about it.",
                width,
            );
        }
    }

    if failure.output.is_none() {
        block(
            &mut out,
            "",
            "(Its error message was not captured. For a fuller answer: why -- <command>, or \
             set OMNIA_WHY_CAPTURE=1 for this shell.)",
            width,
        );
    }

    if !evidence.items.is_empty() {
        out.push_str("\nEvidence\n");
        for line in redact::redact(&evidence.render()).lines() {
            let _ = writeln!(out, "  {line}");
        }
    }

    out.push('\n');
    match source {
        Source::Rules => {
            out.push_str("Explained by rules, from the evidence above. No model was needed.\n")
        }
        Source::Model(Reasoner::Local(name)) => {
            let _ = writeln!(
                out,
                "Explained by the local model ({name}). Nothing left this machine."
            );
        }
        Source::Model(Reasoner::Cloud(model)) => {
            let _ = writeln!(
                out,
                "Explained by Claude ({model}) through the Claude API. The command, its output \
                 and the evidence were sent, with secrets stripped first."
            );
        }
        Source::Nobody if no_model => out.push_str("No model asked (--no-model).\n"),
        Source::Nobody => out.push_str("No model answered.\n"),
    }
    if matches!(source, Source::Nobody) || matches!(source, Source::Rules) {
        for note in &misses.notes {
            let _ = writeln!(out, "  · {note}");
        }
    }
    out.push_str("Nothing was changed. The suggestions are yours to run, or not.\n");
    out
}

/// A labelled paragraph, wrapped with a hanging indent.
fn block(out: &mut String, label: &str, text: &str, width: usize) {
    let indent = 15;
    let mut line = format!("  {label:<12} ");
    let mut empty = true;
    for word in text.split_whitespace() {
        if !empty && line.chars().count() + 1 + word.chars().count() > width {
            out.push_str(line.trim_end());
            out.push('\n');
            line = " ".repeat(indent);
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        line.push_str(word);
        empty = false;
    }
    out.push_str(line.trim_end());
    out.push('\n');
}

fn to_json(
    failure: &Failure,
    evidence: &Evidence,
    answer: Option<&Answer>,
    source: &Source,
    misses: &Misses,
) -> serde_json::Value {
    let (kind, name) = match source {
        Source::Rules => ("rules", None),
        Source::Model(Reasoner::Local(name)) => ("local", Some(name.clone())),
        Source::Model(Reasoner::Cloud(model)) => ("cloud", Some(model.clone())),
        Source::Nobody => ("none", None),
    };
    json!({
        "command": redact::redact(&failure.command),
        "status": failure.status,
        "cwd": failure.cwd.display().to_string(),
        "time": failure.time,
        "output_captured": failure.output.is_some(),
        "what": answer.map(|a| redact::redact(&a.what)),
        "why": answer.map(|a| redact::redact(&a.why)),
        "try": answer.map(|a| a.try_these.iter().map(|t| redact::redact(t)).collect::<Vec<_>>()),
        "evidence": evidence.items.iter().enumerate().map(|(i, item)| json!({
            "id": format!("E{}", i + 1),
            "check": item.check,
            "finding": redact::redact(&item.finding),
        })).collect::<Vec<_>>(),
        "explained_by": {"kind": kind, "name": name},
        "notes": misses.notes,
    })
}

// --- small helpers ---------------------------------------------------------

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn tail_bytes(bytes: &[u8], limit: usize) -> Vec<u8> {
    if bytes.len() <= limit {
        bytes.to_vec()
    } else {
        bytes[bytes.len() - limit..].to_vec()
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let line = text.lines().next().unwrap_or("");
    let more = text.lines().nth(1).is_some();
    if line.chars().count() > limit {
        format!("{}…", line.chars().take(limit).collect::<String>())
    } else if more {
        format!("{line} …")
    } else {
        line.to_string()
    }
}

fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=@%:,".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_read_with_a_multi_line_command() {
        let record = parse_record(
            "status 2\ntime 1760000000\ncwd /home/a\nstderr_start 10\nstderr_end 90\n\
             command for f in *.txt; do\n  wc -l \"$f\"\ndone\n",
        )
        .unwrap();
        assert_eq!(record.failure.status, Some(2));
        assert_eq!(record.failure.cwd, PathBuf::from("/home/a"));
        assert_eq!(
            record.failure.command,
            "for f in *.txt; do\n  wc -l \"$f\"\ndone"
        );
        assert_eq!(
            (record.stderr_start, record.stderr_end),
            (Some(10), Some(90))
        );
    }

    #[test]
    fn a_record_without_a_status_or_command_is_refused() {
        assert!(parse_record("time 1\ncwd /\n").is_none());
        assert!(parse_record("status 1\n").is_none());
    }

    #[test]
    fn terminal_noise_is_removed_from_output() {
        assert_eq!(
            clean_output("\x1b[31merror\x1b[0m: bad\nDownloading 10%\rDownloading 100%\n"),
            "error: bad\nDownloading 100%"
        );
    }

    #[test]
    fn long_output_keeps_its_start_and_its_end() {
        let output: String = (1..=500).map(|n| format!("line {n}\n")).collect();
        let cut = excerpt(&output);
        assert!(cut.contains("line 1\n"));
        assert!(cut.contains("line 500"));
        assert!(cut.contains("400 lines omitted"));
        assert!(!cut.contains("line 200\n"));
    }

    #[test]
    fn the_request_says_when_output_was_not_captured() {
        let failure = Failure {
            command: "make".into(),
            status: Some(2),
            cwd: PathBuf::from("/src"),
            time: None,
            output: None,
        };
        let text = request(&failure, &Evidence::default());
        assert!(text.contains("command: make"));
        assert!(text.contains("not captured"));
    }

    #[test]
    fn paragraphs_wrap_under_their_label() {
        let mut out = String::new();
        block(&mut out, "Why", &"word ".repeat(40), 40);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.len() > 1);
        assert!(lines[0].starts_with("  Why"));
        assert!(lines[1].starts_with(&" ".repeat(15)));
        assert!(lines.iter().all(|l| l.chars().count() <= 40), "{out}");
    }

    #[test]
    fn arguments_are_quoted_only_when_needed() {
        assert_eq!(shell_word("ls"), "ls");
        assert_eq!(shell_word("my file"), "'my file'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }
}
