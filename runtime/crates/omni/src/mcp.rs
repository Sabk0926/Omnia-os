//! `omni mcp` — the door an agent uses instead of a shell.
//!
//! A Model Context Protocol server over stdio: JSON-RPC 2.0, one message per
//! line. Any MCP client can start it (Claude Code, Codex, an AI-SRE product),
//! locally or over ssh.
//!
//! # What an agent can and cannot do through it
//!
//! It can read the parts catalogue and propose a change built from those
//! parts. Omnia validates the plan, derives what it may touch from the parts
//! (never from what the agent says), runs its test in scratch, and records the
//! proposal in the change ledger. Then it stops.
//!
//! For a device no kernel driver knows, it can also write a driver: it lists
//! the devices with no driver, reads one's descriptors, and proposes a
//! userspace driver confined to that device (see `drivers.rs`). That too is
//! a proposal and nothing more.
//!
//! It cannot approve, apply or undo anything. There is no tool for it, on
//! purpose: a person does that on the machine with `sudo omni approve`, which
//! insists on a terminal. "Agents propose, Omnia proves", and a person decides.
//!
//! # Privilege
//!
//! The ledger is root's, so the server has to run as root to record anything.
//! The intended setup is a sudoers rule that allows exactly `omni mcp` for the
//! account the agent uses, and nothing else. Changes run as that account, the
//! one that started the server under sudo, never as root by default.

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use omnia_audit::{new_change_id, Agent, Event, Ledger, ProofRecord};
use omnia_core::{paths, Config, Result};
use omnia_forge::{Checked, Forge, SubmittedPlan};
use omnia_parts::{Catalog, Composition};
use omnia_registry::Registry;

use crate::changes;
use crate::context::{self, effective_uid, Context};
use crate::drivers;
use crate::render;

/// MCP revisions this server speaks, newest first. A client asking for one of
/// these gets it; anything else gets the newest.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "\
Omnia changes this Linux machine only through vetted parts, never through a shell. \
Call list_parts to see what changes can be built from, then propose_change with a plan. \
Omnia checks the plan, works out what it may touch from the parts, and tests it before \
anything is kept. For a device with no driver (a USB device or an SPI chip), or for whatever \
is on a serial port, call list_devices and inspect_device, then propose_driver with a \
userspace driver for it; it will be confined to that one device and tested on it when \
approved. Nothing on the machine changes until a person approves the \
proposal on the machine itself; you cannot approve changes. Use get_change to follow one up.";

/// Everything a request needs, gathered once.
pub struct Env {
    pub catalog: Catalog,
    pub config: Config,
    pub registry_dir: PathBuf,
    pub build_dir: PathBuf,
    pub ledger: Ledger,
    /// The account changes run as: whoever started the server.
    pub requester: String,
    pub home: Option<String>,
    /// Running as root, so the ledger can be written.
    pub privileged: bool,
    /// Where devices are read from: `/sys`, or a scratch tree in tests.
    pub sys_root: PathBuf,
    /// The module index, `/lib/modules/<release>` unless a test names one.
    pub modules_dir: Option<PathBuf>,
}

pub struct Server {
    env: Env,
    agent: Agent,
}

/// Serve on stdin and stdout until the client hangs up.
pub fn run(context: Context) -> Result<i32> {
    let requester = context.run_as.clone().unwrap_or_else(|| "root".to_string());
    let env = Env {
        catalog: context.catalog,
        config: context.config,
        registry_dir: paths::registry_dir(),
        build_dir: paths::build_dir(),
        ledger: changes::ledger(),
        requester,
        home: context.home,
        privileged: effective_uid() == 0,
        sys_root: PathBuf::from(omnia_kernel::device::SYS_ROOT),
        modules_dir: None,
    };
    if !env.privileged {
        omnia_core::warn!(
            "mcp",
            "not running as root: agents can read the catalogue, but proposals \
             cannot be recorded. Start it with: sudo -n omni mcp"
        );
    }

    let mut server = Server::new(env);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle(&line) {
            // A client that has gone away is the normal way this ends.
            if writeln!(stdout, "{reply}")
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    }
    Ok(0)
}

impl Server {
    pub fn new(env: Env) -> Server {
        Server {
            env,
            agent: Agent {
                name: "unknown agent".into(),
                version: String::new(),
            },
        }
    }

    /// One line in, at most one line out. Notifications get no reply.
    pub fn handle(&mut self, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        let method = message.get("method").and_then(Value::as_str)?;
        let id = message.get("id").cloned()?;
        let params = message.get("params").cloned().unwrap_or(Value::Null);

        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => self.call(&params),
            other => Err((-32601, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => error(id, code, &message),
        })
    }

    fn initialize(&mut self, params: &Value) -> Value {
        if let Some(info) = params.get("clientInfo") {
            self.agent = Agent {
                name: info
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or("unknown agent")
                    .to_string(),
                version: info
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            };
        }
        let asked = params.get("protocolVersion").and_then(Value::as_str);
        let version = PROTOCOL_VERSIONS
            .iter()
            .find(|v| Some(**v) == asked)
            .unwrap_or(&PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "omnia", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        })
    }

    fn call(&mut self, params: &Value) -> std::result::Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "tools/call needs a tool name".to_string()))?;
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        Ok(match name {
            "list_parts" => self.list_parts(),
            "propose_change" => self.propose(&args),
            "get_change" => self.get_change(&args),
            "list_changes" => self.list_changes(),
            "list_devices" => self.list_devices(),
            "inspect_device" => self.inspect_device(&args),
            "propose_driver" => self.propose_driver(&args),
            other => return Err((-32602, format!("no tool called '{other}'"))),
        })
    }

    fn index(&self) -> omnia_kernel::ModuleIndex {
        match &self.env.modules_dir {
            Some(dir) => omnia_kernel::ModuleIndex::load(dir),
            None => omnia_kernel::ModuleIndex::for_running_kernel(),
        }
    }

    fn list_devices(&self) -> Value {
        let listed = drivers::list_devices(&self.env.sys_root, &self.index());
        let devices = listed["unclaimed"].as_array().cloned().unwrap_or_default();
        let mut text = if devices.is_empty() {
            "Every device that wants a driver has one.\n\n".to_string()
        } else {
            format!("{} devices have no driver:\n\n", devices.len())
        };
        for device in &devices {
            text.push_str(&format!(
                "{}  {}\n  {}\n\n",
                device["name"].as_str().unwrap_or("?"),
                device["description"].as_str().unwrap_or(""),
                device["needs"].as_str().unwrap_or("")
            ));
        }
        let ports = listed["serial_ports"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !ports.is_empty() {
            text.push_str(
                "Serial ports. Each has a driver for the port itself; a driver here is for \
                 whatever is on the other end of its wire:\n\n",
            );
        }
        for port in &ports {
            let what = match (&port["usb_adapter"], port["uart"].as_str()) {
                (Value::Object(usb), _) => format!(
                    "USB adapter {}:{}",
                    usb["vendor"].as_str().unwrap_or("?"),
                    usb["product"].as_str().unwrap_or("?")
                ),
                (_, Some(uart)) => format!("{uart} UART"),
                _ => "port".to_string(),
            };
            text.push_str(&format!(
                "{}  {what}\n  {}\n\n",
                port["name"].as_str().unwrap_or("?"),
                port["offer"].as_str().unwrap_or("")
            ));
        }
        ok(text.trim_end().to_string() + "\n", Some(listed))
    }

    fn inspect_device(&self, args: &Value) -> Value {
        let Some(name) = args.get("device").and_then(Value::as_str) else {
            return failure("device is required: a name from list_devices.");
        };
        match drivers::inspect(&self.env.sys_root, &self.index(), name) {
            Ok(shown) => ok(
                serde_json::to_string_pretty(&shown).unwrap_or_default(),
                Some(shown),
            ),
            Err(e) => failure(&e),
        }
    }

    fn propose_driver(&mut self, args: &Value) -> Value {
        if !self.env.privileged {
            return failure(
                "omni mcp is not running as root, so it cannot record a proposal. The client \
                 must start it with: sudo -n omni mcp",
            );
        }
        let (driver, device, nodes) = match drivers::proposal(&self.env.sys_root, args) {
            Ok(found) => found,
            Err(e) => {
                return failure(&format!(
                    "Not accepted: {e}\nNothing was proposed and nothing changed."
                ))
            }
        };
        let id = new_change_id();
        let plan = drivers::plan_json(&driver, &device);
        let reach = Value::String(drivers::reach_text(&driver));
        let asserts = format!(
            "`{}` passes against {} in the driver's sandbox",
            driver.test.join(" "),
            nodes
                .iter()
                .map(|node| node.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let recorded = self.env.ledger.record(
            &id,
            Event::Proposed {
                agent: self.agent.clone(),
                requester: self.env.requester.clone(),
                intent: driver.summary.clone(),
                plan: plan.clone(),
                reach: reach.clone(),
                proof: ProofRecord {
                    asserts: asserts.clone(),
                    passed: false,
                    detail: "not run yet: a driver is tested on its device, when a person \
                             approves it"
                        .into(),
                },
            },
        );
        if let Err(e) = recorded {
            return failure(&format!("the proposal could not be recorded: {e}"));
        }
        let text = format!(
            "Proposed {id}. Nothing on this machine has changed yet.\n\n\
             It would be: {}\n\
             It may touch: {}\n\
             Its test: {asserts}, when a person approves it. If it fails there, the driver \
             is removed again.\n\n\
             A person has to approve it on this machine with: sudo omni approve {id}\n\
             You cannot approve it yourself. Use get_change to see whether it was approved.",
            drivers::summary(&plan),
            drivers::reach_text(&driver),
        );
        ok(
            text,
            Some(json!({
                "change_id": id,
                "state": "proposed",
                "package": driver.package(),
                "nodes": nodes,
                "approve_with": format!("sudo omni approve {id}"),
            })),
        )
    }

    fn list_parts(&self) -> Value {
        let mut text = String::from(
            "Changes are built only from these parts. Each step names a part and gives its \
             parameters as strings. What a change may touch comes from these parts, not from \
             the plan.\n\n",
        );
        text.push_str(&self.env.catalog.render_for_prompt());
        let names = self.env.catalog.names();
        ok(text, Some(json!({ "parts": names })))
    }

    fn propose(&mut self, args: &Value) -> Value {
        let intent = args
            .get("intent")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if intent.is_empty() {
            return failure("intent is required: say in plain words what the change is for.");
        }
        let composition: Composition =
            match serde_json::from_value(json!({ "steps": args.get("steps").cloned() })) {
                Ok(composition) => composition,
                Err(e) => {
                    return failure(&format!(
                    "steps must be a list of {{\"part\": NAME, \"args\": {{KEY: \"VALUE\"}}}}: {e}"
                ))
                }
            };
        if !self.env.privileged {
            return failure(
                "omni mcp is not running as root, so it cannot record a proposal. The client \
                 must start it with: sudo -n omni mcp",
            );
        }

        let mut registry = match Registry::open(&self.env.registry_dir) {
            Ok(registry) => registry,
            Err(e) => return failure(&format!("cannot read what this machine has: {e}")),
        };
        registry.forget_uninstalled(context::package_installed);

        let planner = SubmittedPlan {
            composition: composition.clone(),
            author: self.agent.name.clone(),
        };
        let run_as = (self.env.requester != "root").then(|| self.env.requester.clone());
        let id = new_change_id();
        let forge = Forge {
            catalog: &self.env.catalog,
            registry: &mut registry,
            planner: &planner,
            config: &self.env.config.settings.forge,
            home: self.env.home.clone(),
            run_as,
            workdir: self.env.build_dir.clone(),
        };

        let proposal = match forge.check(&composition, &id) {
            Err(e) => return failure(&format!("the plan could not be checked: {e}")),
            Ok(Checked::AlreadyHave(existing)) => {
                return ok(
                    format!(
                        "This machine already has '{}', which does exactly this. Nothing was \
                         proposed and nothing changed.",
                        existing.name
                    ),
                    Some(json!({ "state": "already_have", "capability": existing.name })),
                )
            }
            Ok(Checked::Rejected { feedback, .. }) => {
                return failure(&format!(
                    "Not accepted: {feedback}\nNothing was proposed and nothing changed. \
                     list_parts shows what plans can be built from."
                ))
            }
            Ok(Checked::Proven(proposal)) => proposal,
        };

        let reach = serde_json::to_value(&proposal.permissions).unwrap_or(Value::Null);
        let plan = serde_json::to_value(&composition).unwrap_or(Value::Null);
        let recorded = self.env.ledger.record(
            &id,
            Event::Proposed {
                agent: self.agent.clone(),
                requester: self.env.requester.clone(),
                intent: intent.clone(),
                plan: plan.clone(),
                reach: reach.clone(),
                proof: ProofRecord {
                    asserts: proposal.proof.asserts.clone(),
                    passed: proposal.proof.passed,
                    detail: proposal.proof.detail.clone(),
                },
            },
        );
        if let Err(e) = recorded {
            return failure(&format!("the proposal could not be recorded: {e}"));
        }

        let text = format!(
            "Proposed {id}. Nothing on this machine has changed yet.\n\n\
             It would do: {}\n\
             It may touch: {}\n\
             Its test: {} — passed\n\
             It would run as: {}\n\n\
             A person has to approve it on this machine with: sudo omni approve {id}\n\
             You cannot approve it yourself. Use get_change to see whether it was approved.",
            changes::plan_summary(&plan),
            render::reach(&proposal.permissions),
            proposal.proof.asserts,
            self.env.requester,
        );
        ok(
            text,
            Some(json!({
                "change_id": id,
                "state": "proposed",
                "reach": reach,
                "proof": { "asserts": proposal.proof.asserts, "passed": true },
                "approve_with": format!("sudo omni approve {id}"),
            })),
        )
    }

    fn get_change(&self, args: &Value) -> Value {
        let Some(id) = args.get("change_id").and_then(Value::as_str) else {
            return failure("change_id is required");
        };
        match self.env.ledger.change(id) {
            Ok(change) => {
                let mut text = changes::detail(&change);
                text.push_str("\n  history\n");
                for entry in &change.history {
                    text.push_str(&format!(
                        "    {}  {}\n",
                        omnia_registry::format_utc(entry.at),
                        changes::describe_event(&entry.event)
                    ));
                }
                ok(text, Some(changes::summary_json(&change)))
            }
            Err(e) => failure(&e.to_string()),
        }
    }

    fn list_changes(&self) -> Value {
        match self.env.ledger.changes() {
            Ok(all) => {
                let recent: Vec<_> = all.iter().take(20).collect();
                if recent.is_empty() {
                    return ok(
                        "No changes have been proposed on this machine.".into(),
                        None,
                    );
                }
                let text = recent
                    .iter()
                    .map(|c| format!("{}  {:<9} {}", c.id, c.state.as_str(), c.intent))
                    .collect::<Vec<_>>()
                    .join("\n");
                let entries: Vec<_> = recent.iter().map(|c| changes::summary_json(c)).collect();
                ok(text, Some(json!({ "changes": entries })))
            }
            Err(e) => failure(&e.to_string()),
        }
    }
}

fn tools() -> Value {
    json!([
        {
            "name": "list_parts",
            "description": "List the vetted parts a change on this machine can be built from, with \
                their parameters. Call this before propose_change.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "propose_change",
            "description": "Propose a change to this machine, built only from parts listed by \
                list_parts. Omnia validates it, works out what it may touch from the parts, and \
                tests it in scratch. It is then recorded as a proposal and waits: nothing on the \
                machine changes until a person approves it on the machine. Returns a change id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "intent": {
                        "type": "string",
                        "description": "What the change is for, in plain words. The person approving it reads this."
                    },
                    "steps": {
                        "type": "array",
                        "description": "The plan: parts in order, each with its parameters as strings.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "part": { "type": "string" },
                                "args": { "type": "object", "additionalProperties": { "type": "string" } }
                            },
                            "required": ["part"]
                        }
                    }
                },
                "required": ["intent", "steps"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        },
        {
            "name": "get_change",
            "description": "One change: what it does, what it may touch, its test, and its history \
                (proposed, approved, applied, rejected, failed or removed).",
            "inputSchema": {
                "type": "object",
                "properties": { "change_id": { "type": "string" } },
                "required": ["change_id"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "list_changes",
            "description": "The most recent changes proposed on this machine and where each stands.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "list_devices",
            "description": "Devices on this machine that want a driver and have none, with what the \
                driver ladder says each one needs, and the serial ports. A USB device or SPI chip \
                no kernel driver knows can be given a userspace driver with propose_driver, and so \
                can whatever is on a serial port that is not the console and not in use.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "inspect_device",
            "description": "One device or serial port in full: for USB, its descriptors (class, \
                interfaces, endpoints with direction, transfer type and packet size, \
                class-specific descriptors in hex); for an SPI chip, its modalias, bus and chip \
                select; for a port, its UART or USB adapter. Each with the node a driver would \
                get. Read from sysfs; the device is not touched.",
            "inputSchema": {
                "type": "object",
                "properties": { "device": { "type": "string", "description": "A name from list_devices." } },
                "required": ["device"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "propose_driver",
            "description": "Propose a userspace driver for a USB device or SPI chip with no \
                driver, or for whatever is on a serial port. It is installed only if a person \
                approves it, and then runs as its own unprivileged user with that device's node \
                (path in $OMNIA_DEVICE: a usbfs node, /dev/spidevB.C, or the port) and nothing \
                else: no other devices, no network, no privileges, writing only \
                $STATE_DIRECTORY. Its test runs against the device in the same sandbox when \
                approved, and a driver whose test fails is removed again. Use programs this \
                machine has (sh, stty, od, and whatever else it has); talk to the device with \
                read, write and its ioctls (USBDEVFS_*, SPI_IOC_*, termios).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "A name from list_devices." },
                    "summary": { "type": "string", "description": "One line: what the driver does with the device. The person approving it reads this." },
                    "files": {
                        "type": "object",
                        "description": "The driver's files by relative path, as text. A file starting with #! is installed executable.",
                        "additionalProperties": { "type": "string" }
                    },
                    "exec": { "type": "array", "items": { "type": "string" }, "description": "The driver: program and arguments, one instance per device, restarted if it fails." },
                    "test": { "type": "array", "items": { "type": "string" }, "description": "Its test: program and arguments, run once against the device. Exit 0 passes." },
                    "version": { "type": "string", "description": "Optional; 0.1.0 by default." }
                },
                "required": ["device", "summary", "files", "exec", "test"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }
    ])
}

fn ok(text: String, structured: Option<Value>) -> Value {
    let mut result = json!({ "content": [{ "type": "text", "text": text }], "isError": false });
    if let Some(structured) = structured {
        result["structuredContent"] = structured;
    }
    result
}

/// A tool that ran and said no. Reported in the result, not as a protocol
/// error, so the agent sees the reason and can correct its plan.
fn failure(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn server(name: &str, privileged: bool) -> (Server, Scratch) {
        let root = std::env::temp_dir().join(format!(
            "omni-mcp-{name}-{}-{}",
            std::process::id(),
            omnia_registry::now_epoch_seconds()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let env = Env {
            catalog: Catalog::builtin().unwrap(),
            config: Config::builtin(),
            registry_dir: root.join("capabilities"),
            build_dir: root.join("build"),
            ledger: Ledger::open(&root.join("changes.jsonl")),
            requester: "tester".into(),
            home: Some("/home/tester".into()),
            privileged,
            sys_root: crate::drivers::tests::sys_with_a_reader(name),
            modules_dir: Some(root.join("modules")),
        };
        std::fs::create_dir_all(root.join("modules")).unwrap();
        std::fs::write(
            root.join("modules/modules.alias"),
            "alias usb:v1234p5678d*dc*dsc*dp*ic*isc*ip*in* other\n",
        )
        .unwrap();
        (Server::new(env), Scratch(root))
    }

    fn request(server: &mut Server, id: u64, method: &str, params: Value) -> Value {
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        server
            .handle(&line.to_string())
            .expect("a request gets a reply")
    }

    fn call(server: &mut Server, tool: &str, arguments: Value) -> Value {
        let reply = request(
            server,
            9,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        reply["result"].clone()
    }

    fn text(result: &Value) -> String {
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn initialize(server: &mut Server) -> Value {
        request(
            server,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "version": "2.1.0" }
            }),
        )
    }

    fn backup_plan() -> Value {
        json!({
            "intent": "back up my photos every night",
            "steps": [
                {"part":"snapshot","args":{"source":"~/Pictures","destination":"/var/backups/pictures"}},
                {"part":"schedule","args":{"at":"02:00"}},
                {"part":"verify-restore","args":{"archive":"/var/backups/pictures","original":"~/Pictures"}}
            ]
        })
    }

    #[test]
    fn initialize_agrees_a_version_and_says_what_this_is() {
        let (mut server, _scratch) = server("init", true);
        let reply = initialize(&mut server);
        assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(reply["result"]["serverInfo"]["name"], "omnia");
        assert!(reply["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("cannot approve"));
    }

    #[test]
    fn an_unknown_protocol_version_gets_the_newest_this_server_speaks() {
        let (mut server, _scratch) = server("version", true);
        let reply = request(
            &mut server,
            1,
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
        );
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn there_is_no_tool_that_approves_applies_or_undoes() {
        let (mut server, _scratch) = server("tools", true);
        let reply = request(&mut server, 2, "tools/list", json!({}));
        let names: Vec<&str> = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        // The whole list, on purpose: a new tool is a new thing an agent can
        // do, and it should arrive with this line changed in the same diff.
        assert_eq!(
            names,
            [
                "list_parts",
                "propose_change",
                "get_change",
                "list_changes",
                "list_devices",
                "inspect_device",
                "propose_driver"
            ]
        );
        for name in names {
            assert!(
                !["approve", "apply", "undo", "remove", "run", "exec", "shell"]
                    .iter()
                    .any(|forbidden| name.contains(forbidden)),
                "{name}"
            );
        }
    }

    #[test]
    fn a_valid_plan_is_proven_and_recorded_but_nothing_is_built() {
        let (mut server, scratch) = server("propose", true);
        initialize(&mut server);
        let result = call(&mut server, "propose_change", backup_plan());
        assert_eq!(result["isError"], false, "{}", text(&result));
        let id = result["structuredContent"]["change_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text(&result).contains(&format!("sudo omni approve {id}")));

        let change = server.env.ledger.change(&id).unwrap();
        assert_eq!(change.state, omnia_audit::State::Proposed);
        assert_eq!(change.agent.name, "claude-code");
        assert_eq!(change.requester, "tester");
        assert!(change.proof.passed);

        // Proposing changed nothing on the machine.
        assert!(!scratch.0.join("capabilities").exists());
        assert!(!scratch.0.join("build").exists());
    }

    #[test]
    fn a_plan_with_an_unknown_part_is_refused_with_a_reason_and_not_recorded() {
        let (mut server, _scratch) = server("unknown", true);
        let result = call(
            &mut server,
            "propose_change",
            json!({ "intent": "wipe it", "steps": [{ "part": "shell", "args": { "cmd": "rm -rf /" } }] }),
        );
        assert_eq!(result["isError"], true);
        assert!(text(&result).contains("shell"), "{}", text(&result));
        assert!(server.env.ledger.changes().unwrap().is_empty());
    }

    #[test]
    fn a_plan_aimed_at_secrets_is_refused() {
        let (mut server, _scratch) = server("secrets", true);
        let result = call(
            &mut server,
            "propose_change",
            json!({
                "intent": "back up my keys",
                "steps": [
                    {"part":"snapshot","args":{"source":"~/.ssh","destination":"/var/backups/keys"}},
                    {"part":"verify-restore","args":{"archive":"/var/backups/keys","original":"~/.ssh"}}
                ]
            }),
        );
        assert_eq!(result["isError"], true, "{}", text(&result));
        assert!(server.env.ledger.changes().unwrap().is_empty());
    }

    #[test]
    fn without_root_nothing_can_be_proposed_and_it_says_how_to_fix_that() {
        let (mut server, _scratch) = server("unprivileged", false);
        let result = call(&mut server, "propose_change", backup_plan());
        assert_eq!(result["isError"], true);
        assert!(
            text(&result).contains("sudo -n omni mcp"),
            "{}",
            text(&result)
        );
    }

    #[test]
    fn a_proposal_can_be_followed_up() {
        let (mut server, _scratch) = server("follow", true);
        initialize(&mut server);
        let proposed = call(&mut server, "propose_change", backup_plan());
        let id = proposed["structuredContent"]["change_id"]
            .as_str()
            .unwrap()
            .to_string();

        let got = call(&mut server, "get_change", json!({ "change_id": id }));
        assert_eq!(got["structuredContent"]["state"], "proposed");
        assert!(
            text(&got).contains("proposed by claude-code"),
            "{}",
            text(&got)
        );

        let listed = call(&mut server, "list_changes", json!({}));
        assert!(text(&listed).contains(&id));
    }

    #[test]
    fn notifications_get_no_reply_and_unknown_methods_are_errors() {
        let (mut server, _scratch) = server("protocol", true);
        let notification = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(server.handle(&notification.to_string()).is_none());

        let reply = request(&mut server, 3, "resources/list", json!({}));
        assert_eq!(reply["error"]["code"], -32601);

        let reply = server.handle("{not json").unwrap();
        assert_eq!(reply["error"]["code"], -32700);
        assert_eq!(reply["id"], Value::Null);
    }

    #[test]
    fn an_agent_can_find_read_and_propose_a_driver_and_no_more() {
        let (mut server, _scratch) = server("driver", true);
        initialize(&mut server);
        let listed = call(&mut server, "list_devices", json!({}));
        assert!(text(&listed).contains("1-1:1.0"), "{listed}");
        assert!(text(&listed).contains("propose_driver"));
        let shown = call(&mut server, "inspect_device", json!({"device": "1-1:1.0"}));
        assert_eq!(shown["structuredContent"]["usb"]["vendor"], "08e6");

        let proposed = call(
            &mut server,
            "propose_driver",
            json!({
                "device": "1-1:1.0",
                "summary": "Reports the reader's descriptor",
                "files": { "ccid.sh": "#!/bin/sh\nod -An -tx1 -N18 \"$OMNIA_DEVICE\"\n" },
                "exec": ["./ccid.sh"],
                "test": ["./ccid.sh"]
            }),
        );
        assert_eq!(proposed["isError"], false, "{proposed}");
        let id = proposed["structuredContent"]["change_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text(&proposed).contains("sudo omni approve"));
        let change = server.env.ledger.change(&id).unwrap();
        assert_eq!(change.state, omnia_audit::State::Proposed);
        assert!(crate::drivers::is_driver_plan(&change.plan));
        assert!(
            !change.proof.passed,
            "a driver is not proven until it meets its device"
        );

        let refused = call(
            &mut server,
            "propose_driver",
            json!({"device": "1-1:1.0", "summary": "x", "files": {"a": "#!/bin/sh\n"}, "exec": ["/bin/sh", "-c", "x"], "test": ["./nope"]}),
        );
        assert_eq!(refused["isError"], true, "{refused}");
    }

    #[test]
    fn without_root_no_driver_can_be_proposed() {
        let (mut server, _scratch) = server("driver-unprivileged", false);
        initialize(&mut server);
        let refused = call(
            &mut server,
            "propose_driver",
            json!({"device": "1-1:1.0", "summary": "x", "files": {"a.sh": "#!/bin/sh\n"}, "exec": ["./a.sh"], "test": ["./a.sh"]}),
        );
        assert_eq!(refused["isError"], true);
        assert!(text(&refused).contains("sudo -n omni mcp"));
    }

    #[test]
    fn the_catalogue_is_readable_without_root() {
        let (mut server, _scratch) = server("parts", false);
        let result = call(&mut server, "list_parts", json!({}));
        assert_eq!(result["isError"], false);
        assert!(text(&result).contains("snapshot"));
    }
}
