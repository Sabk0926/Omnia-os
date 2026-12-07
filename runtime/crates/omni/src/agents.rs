//! `omni agent`: agents installed, run, paused and removed like applications.
//!
//! An agent is a directory: an `agent.toml` manifest (see
//! `omnia_agent::manifest`) and the files it runs. Installing it builds a
//! package, `omnia-agent-<name>`, from both, with the unit rendered from the
//! manifest, and installs that. So the package manager is what knows it is
//! there, an upgrade is a newer version of the package, and removing it is
//! `dpkg --remove`.
//!
//! Each step that changes the machine is an action in the ledger, recorded
//! before it runs with the command that takes it back, so `omni actions`
//! lists them and `omni undo <id>` reverses any one: a start by a stop, a
//! pause by a resume, an install by a purge, an upgrade by the version
//! before.
//!
//! The states, read from systemd and dpkg rather than kept here:
//!
//! ```text
//!   installed ──start──▶ running ──pause──▶ paused
//!       ▲                 │  ▲                │
//!       └──────stop───────┘  └─────resume─────┘
//!   (scheduled: start enables its timer, and it shows as scheduled)
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use omnia_agent::manifest::compare_versions;
use omnia_agent::{unit, Manifest};
use omnia_core::{Error, Result};
use omnia_forge::package::PackageSpec;
use serde_json::{json, Value};

use crate::actions::{record_and_run, Ran};
use crate::args::AgentCommand;
use crate::context::{effective_uid, Context};

/// Built packages are kept, so an upgrade can be taken back to the version
/// before and a removal undone.
const CACHE: &str = "/var/cache/omnia/agents";
/// What an agent's directory may hold, in all.
const MAX_FILES: usize = 2000;
const MAX_BYTES: u64 = 256 << 20;

pub fn run(command: &AgentCommand, context: &Context, json: bool) -> Result<i32> {
    match command {
        AgentCommand::Install { dir, start } => install(Path::new(dir), *start, json),
        AgentCommand::List => list(context, json),
        AgentCommand::Start { name } => start(name, json),
        AgentCommand::Stop { name } => stop(name, json),
        AgentCommand::Pause { name } => freeze(name, true, json),
        AgentCommand::Resume { name } => freeze(name, false, json),
        AgentCommand::Remove { name } => remove(name, json),
        AgentCommand::Logs { name } => logs(name),
        AgentCommand::Budget {
            name,
            tokens_per_day,
            max_tokens_per_request,
        } => budget(
            name,
            *tokens_per_day,
            *max_tokens_per_request,
            context,
            json,
        ),
    }
}

fn need_root(what: &str, retry: &str) -> Result<()> {
    if effective_uid() == 0 {
        return Ok(());
    }
    Err(Error::config_detail(
        format!("{what} changes the machine, so it needs root"),
        format!("run it as: sudo omni agent {retry}"),
    ))
}

/// The installed agent's manifest.
fn installed(name: &str) -> Result<Manifest> {
    if !omnia_agent::valid_name(name) {
        return Err(Error::config(format!("{name:?} is not an agent name")));
    }
    let path = omnia_agent::manifest_path(name);
    let text = std::fs::read_to_string(&path).map_err(|_| {
        Error::config_detail(
            format!("no agent called {name} is installed"),
            "omni agent list shows the ones that are",
        )
    })?;
    Manifest::parse(&text).map_err(|e| Error::config(format!("{}: {e}", path.display())))
}

/// The version dpkg has installed, if any.
fn installed_version(package: &str) -> Option<String> {
    let out = Command::new("dpkg-query")
        .args(["-W", "-f", "${Status}\t${Version}", package])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (status, version) = text.split_once('\t')?;
    (status.trim() == "install ok installed").then(|| version.trim().to_string())
}

fn cached_deb(package: &str, version: &str) -> PathBuf {
    Path::new(CACHE).join(format!("{package}_{version}_all.deb"))
}

/// Every file under `dir`, as (path relative to it, absolute path).
fn files_of(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = std::fs::read_dir(&current)
            .map_err(|e| Error::io(format!("reading {}", current.display()), e))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
            let relative = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    pending.push(path);
                }
            } else if kind.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
                files.push((relative, path));
            } else {
                return Err(Error::config(format!(
                    "{relative} is a link or a special file; an agent's directory may hold \
                     only files and directories"
                )));
            }
        }
        if files.len() > MAX_FILES || total > MAX_BYTES {
            return Err(Error::config(format!(
                "{} holds more than {MAX_FILES} files or {} MB; an agent is not that big",
                dir.display(),
                MAX_BYTES >> 20
            )));
        }
    }
    files.sort();
    Ok(files)
}

/// Everything the manifest says that can only be checked on this machine.
fn check_here(manifest: &Manifest, dir: &Path) -> Result<()> {
    let program = &manifest.run.exec[0];
    let path = if program.starts_with('/') {
        PathBuf::from(program)
    } else {
        dir.join(program.trim_start_matches("./"))
    };
    let executable = std::fs::metadata(&path).is_ok_and(|m| {
        use std::os::unix::fs::PermissionsExt as _;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    });
    if !executable {
        return Err(Error::config(format!(
            "run.exec: {} is not an executable file",
            path.display()
        )));
    }
    for read in &manifest.reach.read {
        if let Some(reason) = omnia_sandbox::refusal(read) {
            return Err(Error::config(format!("reach.read: {read}: {reason}")));
        }
    }
    Ok(())
}

fn scripts(manifest: &Manifest) -> Vec<(String, String)> {
    let name = &manifest.name;
    let service = manifest.unit();
    let units = match manifest.timer() {
        Some(timer) => format!("'{timer}' '{service}'"),
        None => format!("'{service}'"),
    };
    vec![
        (
            "postinst".into(),
            format!(
                "#!/bin/sh\nset -e\n\
                 if [ \"$1\" = configure ] && [ -d /run/systemd/system ]; then\n\
                 \tsystemctl daemon-reload || true\n\
                 \t# An upgrade: a running agent restarts on its new files and unit.\n\
                 \tif [ -n \"$2\" ]; then\n\
                 \t\tdeb-systemd-invoke try-restart '{service}' >/dev/null || true\n\
                 \tfi\n\
                 fi\n"
            ),
        ),
        (
            "prerm".into(),
            format!(
                "#!/bin/sh\nset -e\n\
                 if [ \"$1\" = remove ] && [ -d /run/systemd/system ]; then\n\
                 \tsystemctl thaw '{service}' >/dev/null 2>&1 || true\n\
                 \tsystemctl disable --now {units} >/dev/null 2>&1 || true\n\
                 fi\n"
            ),
        ),
        (
            "postrm".into(),
            format!(
                "#!/bin/sh\nset -e\n\
                 if [ -d /run/systemd/system ]; then\n\
                 \tsystemctl daemon-reload || true\n\
                 fi\n\
                 # Purge takes its state and an administrator's budget with it.\n\
                 if [ \"$1\" = purge ]; then\n\
                 \trm -rf '/var/lib/private/omnia-agent/{name}' '/var/lib/omnia-agent/{name}'\n\
                 \trm -f '/etc/omnia/agents/{name}.toml'\n\
                 fi\n"
            ),
        ),
    ]
}

fn install(dir: &Path, start_after: bool, json: bool) -> Result<i32> {
    need_root("installing an agent", &format!("install {}", dir.display()))?;
    let dir = dir
        .canonicalize()
        .map_err(|e| Error::io(format!("{}", dir.display()), e))?;
    let manifest_path = dir.join("agent.toml");
    let text = std::fs::read_to_string(&manifest_path).map_err(|e| {
        Error::io(
            format!(
                "{} (an agent's directory holds its agent.toml)",
                manifest_path.display()
            ),
            e,
        )
    })?;
    let manifest = Manifest::parse(&text).map_err(Error::config)?;
    check_here(&manifest, &dir)?;
    let package = manifest.package();

    let before = installed_version(&package);
    if let Some(version) = &before {
        match compare_versions(&manifest.version, version) {
            std::cmp::Ordering::Equal => {
                println!(
                    "Agent {} {version} is already installed. To install a change, raise the \
                     version in its agent.toml.",
                    manifest.name
                );
                return Ok(0);
            }
            std::cmp::Ordering::Less => {
                return Err(Error::config(format!(
                    "agent {} {version} is installed, which is newer than {}. An older \
                     version is not installed over a newer one: take the upgrade back with \
                     omni undo, or remove the agent first",
                    manifest.name, manifest.version
                )))
            }
            std::cmp::Ordering::Greater => {}
        }
    }

    let mut files = vec![(
        format!("/usr/share/omnia/agents/{}/agent.toml", manifest.name),
        text.clone(),
    )];
    files.push((
        format!("/usr/lib/systemd/system/{}", manifest.unit()),
        unit::render_service(&manifest),
    ));
    if let (Some(timer), Some(rendered)) = (manifest.timer(), unit::render_timer(&manifest)) {
        files.push((format!("/usr/lib/systemd/system/{timer}"), rendered));
    }
    let copies = files_of(&dir)?
        .into_iter()
        .map(|(relative, source)| (format!("{}/{relative}", manifest.home()), source))
        .collect();
    let spec = PackageSpec {
        name: package.clone(),
        version: manifest.version.clone(),
        description: format!(
            "Omnia agent {}: {}",
            manifest.name,
            manifest.description.trim()
        ),
        files,
        executable: Vec::new(),
        copies,
        extended: Some(format!(
            "Built by omni agent install from {}. Runs as its own dynamic user in \
             omnia-agents.slice, under the guard.",
            dir.display()
        )),
        directories: Vec::new(),
        scripts: scripts(&manifest),
    };

    let work = Path::new(CACHE).join(format!("build-{}", manifest.name));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| Error::io(format!("{}", work.display()), e))?;
    let built = spec
        .build(&work)
        .map_err(|e| Error::config(format!("building {package}: {e}")))?;
    let deb = cached_deb(&package, &manifest.version);
    std::fs::rename(&built, &deb).map_err(|e| Error::io(format!("{}", deb.display()), e))?;
    let _ = std::fs::remove_dir_all(&work);

    // Taking it back: the version before, or nothing at all.
    let undo = match &before {
        Some(version) if cached_deb(&package, version).is_file() => Some(vec![
            "dpkg".into(),
            "-i".into(),
            cached_deb(&package, version).display().to_string(),
        ]),
        Some(_) => None,
        None => Some(vec!["dpkg".into(), "--purge".into(), package.clone()]),
    };
    let command = vec!["dpkg".into(), "-i".into(), deb.display().to_string()];
    let ran = record_and_run(
        "agent-install",
        Some(manifest.name.clone()),
        "",
        &command,
        undo,
    )?;
    if !ran.succeeded {
        return report(&ran, json, &format!("installing agent {}", manifest.name));
    }

    let limits = manifest.limits();
    let model = match manifest.budget() {
        Some(b) => format!(
            "{} model tokens a day, {} a request",
            b.tokens_per_day, b.max_tokens_per_request
        ),
        None => "no model".into(),
    };
    if json {
        println!(
            "{}",
            json!({
                "change": ran.change, "agent": manifest.name, "version": manifest.version,
                "upgraded_from": before, "package": package,
            })
        );
    } else {
        match &before {
            Some(old) => println!(
                "Upgraded agent {} from {old} to {}. Recorded as {}.",
                manifest.name, manifest.version, ran.change
            ),
            None => println!(
                "Installed agent {} {}. Recorded as {}.",
                manifest.name, manifest.version, ran.change
            ),
        }
        println!(
            "It runs as omnia-agent-{}, in omnia-agents.slice, with {} of memory, {} of a \
             CPU, {} tasks, {}{}.",
            manifest.name,
            limits.memory_max,
            limits.cpu_quota,
            limits.tasks_max,
            model,
            if manifest.reach.network {
                ", and the network"
            } else {
                ", and no network"
            }
        );
        if !start_after && before.is_none() {
            println!("Start it with: sudo omni agent start {}", manifest.name);
        }
    }
    if start_after {
        return start(&manifest.name, json);
    }
    Ok(0)
}

fn report(ran: &Ran, json: bool, what: &str) -> Result<i32> {
    if json {
        println!(
            "{}",
            json!({"change": ran.change, "succeeded": ran.succeeded, "detail": ran.detail})
        );
    } else if ran.succeeded {
        println!(
            "Done: {what}. Recorded as {}; omni undo {} takes it back.",
            ran.change, ran.change
        );
    } else {
        println!(
            "Failed: {what}: {}. Recorded as {}.",
            ran.detail, ran.change
        );
    }
    Ok(if ran.succeeded { 0 } else { 1 })
}

/// What starting an agent starts: its timer if it has one.
fn target(manifest: &Manifest) -> String {
    manifest.timer().unwrap_or_else(|| manifest.unit())
}

fn start(name: &str, json: bool) -> Result<i32> {
    need_root("starting an agent", &format!("start {name}"))?;
    let manifest = installed(name)?;
    let target = target(&manifest);
    let ran = record_and_run(
        "agent-start",
        Some(name.into()),
        "",
        &[
            "systemctl".into(),
            "enable".into(),
            "--now".into(),
            target.clone(),
        ],
        Some(vec![
            "systemctl".into(),
            "disable".into(),
            "--now".into(),
            target,
        ]),
    )?;
    report(&ran, json, &format!("started agent {name}"))
}

fn stop(name: &str, json: bool) -> Result<i32> {
    need_root("stopping an agent", &format!("stop {name}"))?;
    let manifest = installed(name)?;
    let target = target(&manifest);
    // A paused agent cannot stop until it is thawed.
    let _ = Command::new("systemctl")
        .args(["thaw", &manifest.unit()])
        .stderr(std::process::Stdio::null())
        .status();
    let ran = record_and_run(
        "agent-stop",
        Some(name.into()),
        "",
        &[
            "systemctl".into(),
            "disable".into(),
            "--now".into(),
            target.clone(),
        ],
        Some(vec![
            "systemctl".into(),
            "enable".into(),
            "--now".into(),
            target,
        ]),
    )?;
    report(&ran, json, &format!("stopped agent {name}"))
}

fn freeze(name: &str, pause: bool, json: bool) -> Result<i32> {
    let verb = if pause { "pause" } else { "resume" };
    need_root(&format!("{verb} an agent"), &format!("{verb} {name}"))?;
    let manifest = installed(name)?;
    let service = manifest.unit();
    if show(&service).get("ActiveState").map(String::as_str) != Some("active") {
        return Err(Error::config(format!(
            "agent {name} is not running, so there is nothing to {verb}"
        )));
    }
    let (doing, undoing) = if pause {
        ("freeze", "thaw")
    } else {
        ("thaw", "freeze")
    };
    let ran = record_and_run(
        &format!("agent-{verb}"),
        Some(name.into()),
        "",
        &["systemctl".into(), doing.into(), service.clone()],
        Some(vec!["systemctl".into(), undoing.into(), service]),
    )?;
    report(
        &ran,
        json,
        &format!("{} agent {name}", if pause { "paused" } else { "resumed" }),
    )
}

fn remove(name: &str, json: bool) -> Result<i32> {
    need_root("removing an agent", &format!("remove {name}"))?;
    let manifest = installed(name)?;
    let package = manifest.package();
    let version = installed_version(&package).unwrap_or_else(|| manifest.version.clone());
    let deb = cached_deb(&package, &version);
    let undo = deb
        .is_file()
        .then(|| vec!["dpkg".into(), "-i".into(), deb.display().to_string()]);
    let ran = record_and_run(
        "agent-remove",
        Some(name.into()),
        "",
        &["dpkg".into(), "--remove".into(), package.clone()],
        undo,
    )?;
    report(
        &ran,
        json,
        &format!("removed agent {name}; its state stays until: sudo dpkg --purge {package}"),
    )
}

fn logs(name: &str) -> Result<i32> {
    let manifest = installed(name)?;
    let mut command = Command::new("journalctl");
    command.args(["--no-pager", "-n", "100", "-u", &manifest.unit()]);
    if let Some(timer) = manifest.timer() {
        command.args(["-u", &timer]);
    }
    let status = command
        .status()
        .map_err(|e| Error::io("running journalctl".to_string(), e))?;
    Ok(status.code().unwrap_or(1))
}

/// `systemctl show` for one unit, as key=value.
fn show(unit: &str) -> BTreeMap<String, String> {
    let out = Command::new("systemctl")
        .args([
            "show",
            "-p",
            "ActiveState",
            "-p",
            "SubState",
            "-p",
            "FreezerState",
            "-p",
            "UnitFileState",
            "-p",
            "MainPID",
            unit,
        ])
        .output();
    let text = out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// One word for where an agent stands.
pub fn state_of(
    service: &BTreeMap<String, String>,
    timer: Option<&BTreeMap<String, String>>,
) -> &'static str {
    let get = |map: &BTreeMap<String, String>, key: &str| map.get(key).cloned().unwrap_or_default();
    if get(service, "FreezerState") == "frozen" {
        return "paused";
    }
    match get(service, "ActiveState").as_str() {
        "active" | "activating" | "reloading" | "deactivating" => return "running",
        "failed" => return "failed",
        _ => {}
    }
    if timer.is_some_and(|t| get(t, "ActiveState") == "active") {
        return "scheduled";
    }
    "stopped"
}

/// Today's model use per agent, from the scheduler, when it answers.
fn usage_today(context: &Context) -> BTreeMap<String, u64> {
    let client = omnia_model::ModelClient::from_config(&context.config.settings.model);
    client
        .scheduler()
        .ok()
        .and_then(|status| status["today"]["agents"].as_object().cloned())
        .map(|agents| {
            agents
                .into_iter()
                .map(|(name, v)| (name, v["used"].as_u64().unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default()
}

fn installed_manifests() -> Vec<std::result::Result<Manifest, (String, String)>> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(omnia_agent::manifests_dir()) else {
        return found;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let path = omnia_agent::manifest_path(&name);
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| Manifest::parse(&t))
        {
            Ok(manifest) => found.push(Ok(manifest)),
            Err(e) => found.push(Err((name, e))),
        }
    }
    found
}

fn list(context: &Context, json: bool) -> Result<i32> {
    let used = usage_today(context);
    let mut rows: Vec<Value> = Vec::new();
    for entry in installed_manifests() {
        match entry {
            Ok(manifest) => {
                let service = show(&manifest.unit());
                let timer = manifest.timer().map(|t| show(&t));
                let budget = manifest.budget();
                rows.push(json!({
                    "name": manifest.name,
                    "version": installed_version(&manifest.package()).unwrap_or(manifest.version.clone()),
                    "state": state_of(&service, timer.as_ref()),
                    "schedule": manifest.run.schedule,
                    "description": manifest.description.trim(),
                    "model_used_today": used.get(&manifest.name).copied().unwrap_or(0),
                    "tokens_per_day": omnia_agent::model_budget(&manifest.name).ok().flatten().map(|b| b.tokens_per_day).or(budget.map(|b| b.tokens_per_day)),
                    "pid": service.get("MainPID").and_then(|p| p.parse::<u32>().ok()).filter(|p| *p > 0),
                }));
            }
            Err((name, error)) => {
                rows.push(json!({"name": name, "state": "unreadable", "error": error}))
            }
        }
    }
    if json {
        println!("{}", Value::Array(rows));
        return Ok(0);
    }
    if rows.is_empty() {
        println!("No agents are installed. Install one from its directory:");
        println!("  sudo omni agent install <dir>      (the directory holding agent.toml)");
        println!("An example: /usr/share/omnia/examples/agents/hello");
        return Ok(0);
    }
    println!(
        "  {:<16} {:<10} {:<10} {:<18} DESCRIPTION",
        "AGENT", "VERSION", "STATE", "MODEL TODAY"
    );
    for row in &rows {
        let model = match (
            row["model_used_today"].as_u64(),
            row["tokens_per_day"].as_u64(),
        ) {
            (Some(used), Some(budget)) => format!("{used}/{budget}"),
            (_, None) => "no model".into(),
            (None, Some(budget)) => format!("0/{budget}"),
        };
        println!(
            "  {:<16} {:<10} {:<10} {:<18} {}",
            row["name"].as_str().unwrap_or("?"),
            row["version"].as_str().unwrap_or("?"),
            row["state"].as_str().unwrap_or("?"),
            model,
            row["description"]
                .as_str()
                .or(row["error"].as_str())
                .unwrap_or("")
        );
    }
    Ok(0)
}

fn budget(
    name: &str,
    tokens_per_day: Option<u64>,
    per_request: Option<u32>,
    context: &Context,
    json: bool,
) -> Result<i32> {
    let manifest = installed(name)?;
    if manifest.budget().is_none() {
        return Err(Error::config(format!(
            "agent {name}'s manifest asks for no model, so it has no budget to show or set"
        )));
    }
    if tokens_per_day.is_none() {
        let effective = omnia_agent::model_budget(name).map_err(Error::config)?;
        let used = usage_today(context).get(name).copied().unwrap_or(0);
        let path = omnia_agent::override_path(name);
        if json {
            println!(
                "{}",
                json!({
                    "agent": name,
                    "used_today": used,
                    "tokens_per_day": effective.map(|b| b.tokens_per_day),
                    "max_tokens_per_request": effective.map(|b| b.max_tokens_per_request),
                    "overridden": path.is_file(),
                })
            );
        } else if let Some(b) = effective {
            println!(
                "Agent {name}: {used} of {} model tokens used today (UTC); at most {} a request.",
                b.tokens_per_day, b.max_tokens_per_request
            );
            if path.is_file() {
                println!("Set by an administrator in {}.", path.display());
            } else {
                println!("As its manifest asks. Change it with: sudo omni agent budget {name} <tokens a day> [<tokens a request>]");
            }
        }
        return Ok(0);
    }

    need_root("setting an agent's budget", &format!("budget {name} ..."))?;
    let mut text = String::from(
        "# Written by omni agent budget. Overrides the agent's manifest; the model\n\
         # server reads it on every request.\n[model]\n",
    );
    if let Some(n) = tokens_per_day {
        text.push_str(&format!("tokens_per_day = {n}\n"));
    }
    if let Some(n) = per_request {
        text.push_str(&format!("max_tokens_per_request = {n}\n"));
    }
    // Checked with the parser the model server uses, before anything moves.
    omnia_agent::budget_from("[model]\n", Some(&text)).map_err(Error::config)?;

    let path = omnia_agent::override_path(name);
    std::fs::create_dir_all(Path::new(CACHE)).map_err(|e| Error::io(CACHE.to_string(), e))?;
    let stamp = omnia_registry::now_epoch_seconds();
    let new = Path::new(CACHE).join(format!("{name}.budget.{stamp}.toml"));
    std::fs::write(&new, &text).map_err(|e| Error::io(format!("{}", new.display()), e))?;
    let undo = if path.is_file() {
        let old = Path::new(CACHE).join(format!("{name}.budget.{stamp}.before.toml"));
        std::fs::copy(&path, &old).map_err(|e| Error::io(format!("{}", old.display()), e))?;
        vec![
            "install".into(),
            "-D".into(),
            "-m".into(),
            "0644".into(),
            old.display().to_string(),
            path.display().to_string(),
        ]
    } else {
        vec!["rm".into(), "-f".into(), path.display().to_string()]
    };
    let ran = record_and_run(
        "agent-budget",
        Some(name.into()),
        "",
        &[
            "install".into(),
            "-D".into(),
            "-m".into(),
            "0644".into(),
            new.display().to_string(),
            path.display().to_string(),
        ],
        Some(undo),
    )?;
    report(&ran, json, &format!("set agent {name}'s model budget"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn states_read_from_systemd() {
        let running = map(&[("ActiveState", "active"), ("FreezerState", "running")]);
        let frozen = map(&[("ActiveState", "active"), ("FreezerState", "frozen")]);
        let idle = map(&[("ActiveState", "inactive"), ("FreezerState", "running")]);
        let failed = map(&[("ActiveState", "failed")]);
        let timer_on = map(&[("ActiveState", "active")]);
        assert_eq!(state_of(&running, None), "running");
        assert_eq!(state_of(&frozen, None), "paused");
        assert_eq!(state_of(&idle, None), "stopped");
        assert_eq!(state_of(&failed, None), "failed");
        assert_eq!(state_of(&idle, Some(&timer_on)), "scheduled");
        assert_eq!(state_of(&running, Some(&timer_on)), "running");
    }

    #[test]
    fn an_agent_directory_holds_files_and_directories_only() {
        let dir = std::env::temp_dir().join(format!("omnia-agent-files-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("agent.toml"), "x").unwrap();
        std::fs::write(dir.join("lib/helper.py"), "x").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "x").unwrap();
        let files: Vec<String> = files_of(&dir)
            .unwrap()
            .into_iter()
            .map(|(r, _)| r)
            .collect();
        assert_eq!(files, ["agent.toml", "lib/helper.py"]);
        std::os::unix::fs::symlink("/etc/shadow", dir.join("shadow")).unwrap();
        assert!(files_of(&dir).is_err(), "a link was packaged");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_maintainer_scripts_stop_it_and_purge_its_state() {
        let manifest = Manifest::parse(
            "name = \"hello\"\nversion = \"1\"\ndescription = \"x\"\n[run]\nexec = [\"./a\"]\nschedule = \"daily\"\n",
        )
        .unwrap();
        let scripts: BTreeMap<String, String> = scripts(&manifest).into_iter().collect();
        assert!(scripts["prerm"].contains(
            "systemctl disable --now 'omnia-agent-hello.timer' 'omnia-agent-hello.service'"
        ));
        assert!(scripts["postinst"].contains("try-restart 'omnia-agent-hello.service'"));
        assert!(scripts["postrm"].contains("rm -rf '/var/lib/private/omnia-agent/hello'"));
    }
}
