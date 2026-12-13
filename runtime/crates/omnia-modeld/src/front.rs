//! The front door: every request for the model comes through here.
//!
//! llama-server listens on a unix socket in a directory only this service can
//! enter, so nothing reaches the model except through this. Two doors lead in:
//!
//! * **127.0.0.1:9111** (`[model] host` and `port`), as before. Whoever
//!   connects over TCP is treated as a person: agents' units deny them IP
//!   entirely, loopback included.
//! * **`/run/omnia-modeld/model.sock`** (`[model] socket`). The kernel says
//!   which uid is on the other end. `omnia-agent-<name>` is that agent, and
//!   gets its manifest's budget; anyone else is a person.
//!
//! A request for a completion is queued (`queue.rs`), an agent's is capped to
//! what its budget allows, and when it is its turn it runs. An agent's
//! plain-text request can be interrupted for a person and resumed afterwards:
//! it is streamed from llama-server whatever the caller asked for, so it can
//! be stopped between tokens, and continued by sending the prompt with what
//! had been generated appended. The caller sees one answer, a little later.
//!
//! Only the endpoints Omnia uses are offered. Every other one -- the OpenAI
//! routes, /infill, /embedding, /slots -- answers 501, because each would be
//! a way to generate tokens around the queue and the budgets.

use std::io::{self, BufReader};
use std::net::TcpListener;
use std::os::fd::{AsRawFd as _, RawFd};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnia_http::server::{self, ChunkedWriter, Request};
use omnia_http::{Client, HttpError, Stream};
use serde_json::{json, Value};

use crate::queue::{Class, Scheduler};
use crate::usage::Usage;

/// More than this many connections at once, and the next is turned away.
const MAX_CONNECTIONS: usize = 64;
/// Reading a request, and writing to a person.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Writing to an agent. Short, because while the write blocks the request
/// holds the model, and a paused (frozen) agent never reads.
const AGENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// uids systemd hands out to DynamicUser services. A caller in this range
/// whose name cannot be found is refused rather than taken for a person.
const DYNAMIC_UIDS: std::ops::RangeInclusive<u32> = 61184..=65519;

pub struct Shared {
    upstream: Client,
    pub scheduler: Scheduler,
    usage: Mutex<Usage>,
    served: AtomicU64,
    refused: AtomicU64,
    connections: AtomicUsize,
    started: Instant,
    /// Where the model runs: the GPU or the CPU, and why (gpu.rs).
    compute: Mutex<Value>,
}

impl Shared {
    pub fn new(upstream: Client, usage: Usage) -> Shared {
        Shared {
            upstream,
            scheduler: Scheduler::default(),
            usage: Mutex::new(usage),
            served: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
            started: Instant::now(),
            compute: Mutex::new(Value::Null),
        }
    }

    pub fn set_compute(&self, compute: Value) {
        *self.compute.lock().unwrap_or_else(|p| p.into_inner()) = compute;
    }

    fn compute(&self) -> Value {
        self.compute
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn usage(&self) -> std::sync::MutexGuard<'_, Usage> {
        self.usage.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    Person,
    Agent(String),
    Refused(String),
}

/// Bind both doors and serve them on their own threads.
pub fn start(shared: Arc<Shared>, host: &str, port: u16, socket: &Path) -> io::Result<()> {
    let tcp = TcpListener::bind((host, port))
        .map_err(|e| io::Error::new(e.kind(), format!("{host}:{port}: {e}")))?;
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(socket);
    let unix = UnixListener::bind(socket)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", socket.display())))?;
    // Anyone may connect: the kernel says who they are, and that decides
    // what they get.
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666))?;

    {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            for conn in tcp.incoming().flatten() {
                let _ = conn.set_nodelay(true);
                spawn(Arc::clone(&shared), Stream::Tcp(conn), Who::Person);
            }
        });
    }
    std::thread::spawn(move || {
        for conn in unix.incoming().flatten() {
            let who = match peer_uid(conn.as_raw_fd()) {
                Some(uid) => identify(uid, user_name(uid).as_deref()),
                None => Who::Refused("the kernel did not say who is connecting".into()),
            };
            spawn(Arc::clone(&shared), Stream::Unix(conn), who);
        }
    });
    Ok(())
}

/// Who a uid is, from its user name.
pub fn identify(uid: u32, name: Option<&str>) -> Who {
    match name {
        Some(name) => match omnia_agent::agent_of_user(name) {
            Some(agent) => Who::Agent(agent.to_string()),
            None if name.starts_with(omnia_agent::USER_PREFIX) => {
                Who::Refused(format!("{name} is not a valid agent user"))
            }
            None => Who::Person,
        },
        None if DYNAMIC_UIDS.contains(&uid) => Who::Refused(format!(
            "uid {uid} is a dynamic user whose name could not be found; systemd's \
             dynamic users are named through libnss-systemd, which must be installed"
        )),
        None => Who::Person,
    }
}

fn spawn(shared: Arc<Shared>, stream: Stream, who: Who) {
    if shared.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
        shared.connections.fetch_sub(1, Ordering::SeqCst);
        let mut stream = stream;
        let _ = server::write_response(
            &mut stream,
            503,
            "application/json",
            &server::error_body(503, "too many connections to the model server"),
        );
        return;
    }
    std::thread::spawn(move || {
        handle(&shared, stream, &who);
        shared.connections.fetch_sub(1, Ordering::SeqCst);
    });
}

fn handle(shared: &Shared, mut stream: Stream, who: &Who) {
    let _ = stream.set_timeouts(CLIENT_TIMEOUT);
    let request = match stream
        .try_clone()
        .map_err(HttpError::Io)
        .and_then(|read| server::read_request(&mut BufReader::new(read)))
    {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(e) => {
            let _ = reply_error(&mut stream, 400, &e.to_string());
            return;
        }
    };
    if matches!(who, Who::Agent(_)) {
        if let Stream::Unix(s) = &stream {
            let _ = s.set_write_timeout(Some(AGENT_WRITE_TIMEOUT));
        }
    }

    let result = match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health" | "/props")
        | ("POST", "/apply-template" | "/tokenize" | "/detokenize") => {
            forward(shared, &request, &mut stream)
        }
        ("GET", "/scheduler") => {
            let body = status(shared).to_string();
            server::write_response(&mut stream, 200, "application/json", body.as_bytes())
        }
        ("POST", "/completion" | "/completions") => completion(shared, &request, who, &mut stream),
        _ => reply_error(
            &mut stream,
            501,
            &format!(
                "{} {} is not offered here; omnia-modeld serves /completion, /health, /props, \
                 /apply-template, /tokenize, /detokenize and /scheduler",
                request.method, request.path
            ),
        ),
    };
    if let Err(e) = result {
        omnia_core::debug!("modeld", "writing to a caller: {e}");
    }
}

fn reply_error(stream: &mut Stream, status: u16, message: &str) -> io::Result<()> {
    server::write_response(
        stream,
        status,
        "application/json",
        &server::error_body(status, message),
    )
}

fn forward(shared: &Shared, request: &Request, stream: &mut Stream) -> io::Result<()> {
    let body = String::from_utf8_lossy(&request.body);
    match shared
        .upstream
        .request(&request.method, &request.path, &body)
    {
        Ok(response) => {
            let kind = response
                .header("content-type")
                .unwrap_or("application/json")
                .to_string();
            server::write_response(stream, response.status, &kind, response.body.as_bytes())
        }
        Err(e) => reply_error(
            stream,
            503,
            &format!("the model server is not answering: {e}"),
        ),
    }
}

/// The work a request cost, from llama-server's own account of it.
fn tokens_of(result: &Value) -> u64 {
    let timings = &result["timings"];
    match (
        timings["prompt_n"].as_u64(),
        timings["predicted_n"].as_u64(),
    ) {
        (Some(prompt), Some(predicted)) => prompt + predicted,
        _ => {
            result["tokens_evaluated"].as_u64().unwrap_or(0)
                + result["tokens_predicted"].as_u64().unwrap_or(0)
        }
    }
}

/// Frees the slot however the request ends.
struct Slot<'a> {
    scheduler: &'a Scheduler,
    id: u64,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.scheduler.finish(self.id);
    }
}

fn completion(
    shared: &Shared,
    request: &Request,
    who: &Who,
    stream: &mut Stream,
) -> io::Result<()> {
    let mut body: Value = match serde_json::from_slice(&request.body) {
        Ok(body @ Value::Object(_)) => body,
        _ => return reply_error(stream, 400, "the body must be a JSON object"),
    };

    let (class, agent) = match who {
        Who::Person => (Class::Person, None),
        Who::Refused(why) => {
            shared.refused.fetch_add(1, Ordering::SeqCst);
            return reply_error(stream, 403, why);
        }
        Who::Agent(name) => match omnia_agent::model_budget(name) {
            Ok(Some(budget)) => (Class::Agent(name.clone()), Some((name.clone(), budget))),
            Ok(None) => {
                shared.refused.fetch_add(1, Ordering::SeqCst);
                return reply_error(
                    stream,
                    403,
                    &format!("agent {name}'s manifest asks for no model ([model] is absent)"),
                );
            }
            Err(e) => {
                shared.refused.fetch_add(1, Ordering::SeqCst);
                return reply_error(stream, 403, &e);
            }
        },
    };

    if let Some((name, budget)) = &agent {
        let used = shared.usage().used(name);
        if used >= budget.tokens_per_day {
            shared.refused.fetch_add(1, Ordering::SeqCst);
            return reply_error(
                stream,
                429,
                &format!(
                    "agent {name} has used {used} of its {} tokens today; the count starts \
                     again at 00:00 UTC",
                    budget.tokens_per_day
                ),
            );
        }
        let cap = u64::from(budget.max_tokens_per_request).min(budget.tokens_per_day - used);
        let asked = body["n_predict"]
            .as_i64()
            .filter(|n| *n >= 0)
            .map(|n| n as u64);
        body["n_predict"] = json!(asked.map_or(cap, |n| n.min(cap)).max(1));
    }

    let to_client_as_stream = body["stream"].as_bool().unwrap_or(false);
    let resumable = agent.is_some()
        && body["prompt"].is_string()
        && body.get("grammar").map_or(true, Value::is_null)
        && body.get("json_schema").map_or(true, Value::is_null);

    let fd = stream.as_raw_fd();
    let gone = move || hung_up(fd);
    let id = shared.scheduler.enqueue(class.clone(), resumable);
    let Some(flag) = shared.scheduler.wait(id, &gone) else {
        return Ok(());
    };
    let slot = Slot {
        scheduler: &shared.scheduler,
        id,
    };

    let (tokens, result) = if resumable {
        run_resumable(
            shared,
            &slot,
            flag,
            &body,
            to_client_as_stream,
            stream,
            &gone,
        )
    } else {
        run_once(shared, &body, to_client_as_stream, stream)
    };
    drop(slot);

    shared.served.fetch_add(1, Ordering::SeqCst);
    shared
        .usage()
        .charge(agent.as_ref().map(|(name, _)| name.as_str()), tokens);
    result
}

fn relay_failure(stream: &mut Stream, error: HttpError) -> io::Result<()> {
    match error {
        HttpError::Status { code, body } => {
            server::write_response(stream, code, "application/json", body.as_bytes())
        }
        other => reply_error(stream, 502, &format!("the model server failed: {other}")),
    }
}

/// One request, as the caller asked for it.
fn run_once(
    shared: &Shared,
    body: &Value,
    as_stream: bool,
    stream: &mut Stream,
) -> (u64, io::Result<()>) {
    let text = body.to_string();
    if !as_stream {
        return match shared.upstream.request("POST", "/completion", &text) {
            Ok(response) => {
                let tokens = serde_json::from_str::<Value>(&response.body)
                    .map(|v| tokens_of(&v))
                    .unwrap_or(0);
                let kind = response
                    .header("content-type")
                    .unwrap_or("application/json")
                    .to_string();
                (
                    tokens,
                    server::write_response(
                        stream,
                        response.status,
                        &kind,
                        response.body.as_bytes(),
                    ),
                )
            }
            Err(e) => (0, relay_failure(stream, e)),
        };
    }
    let events = match shared.upstream.post_sse("/completion", &text) {
        Ok(events) => events,
        Err(e) => return (0, relay_failure(stream, e)),
    };
    let mut writer = match stream
        .try_clone()
        .and_then(|out| ChunkedWriter::start(out, 200, "text/event-stream"))
    {
        Ok(writer) => writer,
        Err(e) => return (0, Err(e)),
    };
    let mut tokens = 0;
    let mut chunks = 0;
    for event in events {
        let Ok(event) = event else { break };
        if let Ok(value) = serde_json::from_str::<Value>(&event.data) {
            if value["stop"].as_bool() == Some(true) {
                tokens = tokens_of(&value);
            } else {
                chunks += 1;
            }
        }
        if let Err(e) = writer.chunk(format!("data: {}\n\n", event.data).as_bytes()) {
            return (tokens.max(chunks), Err(e));
        }
    }
    (tokens.max(chunks), writer.finish())
}

/// An agent's plain-text request: streamed from the model so it can be
/// stopped between tokens when a person asks, and resumed after.
fn run_resumable(
    shared: &Shared,
    slot: &Slot,
    mut flag: Arc<AtomicBool>,
    body: &Value,
    as_stream: bool,
    stream: &mut Stream,
    gone: &dyn Fn() -> bool,
) -> (u64, io::Result<()>) {
    let prompt = body["prompt"].as_str().unwrap_or_default().to_string();
    let limit = body["n_predict"].as_u64().unwrap_or(1);
    let mut generated = String::new();
    let mut predicted = 0u64;
    let mut tokens = 0u64;
    let mut segments = 0u64;
    // Once a stream has started, a failure is reported inside it.
    let mut writer: Option<ChunkedWriter<Stream>> = None;

    macro_rules! fail {
        ($error:expr) => {{
            let error: HttpError = $error;
            return match writer.take() {
                Some(mut w) => {
                    let message = json!({"error": {"code": 502, "message": error.to_string()}});
                    let _ = w.chunk(format!("data: {message}\n\n").as_bytes());
                    (tokens, w.finish())
                }
                None => (tokens, relay_failure(stream, error)),
            };
        }};
    }

    loop {
        segments += 1;
        let mut segment = body.clone();
        segment["stream"] = json!(true);
        segment["prompt"] = json!(format!("{prompt}{generated}"));
        segment["n_predict"] = json!(limit.saturating_sub(predicted).max(1));

        let events = match shared
            .upstream
            .post_sse("/completion", &segment.to_string())
        {
            Ok(events) => events,
            Err(e) => fail!(e),
        };
        if as_stream && writer.is_none() {
            match stream
                .try_clone()
                .and_then(|out| ChunkedWriter::start(out, 200, "text/event-stream"))
            {
                Ok(w) => writer = Some(w),
                Err(e) => return (tokens, Err(e)),
            }
        }

        let mut produced = 0u64;
        let mut last: Option<Value> = None;
        let mut yielded = false;
        for event in events {
            let Ok(event) = event else { break };
            let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            if value["stop"].as_bool() == Some(true) {
                last = Some(value);
                break;
            }
            if let Some(text) = value["content"].as_str() {
                generated.push_str(text);
            }
            produced += 1;
            if let Some(w) = writer.as_mut() {
                if let Err(e) = w.chunk(format!("data: {}\n\n", event.data).as_bytes()) {
                    return (tokens + produced, Err(e));
                }
            }
            if flag.load(Ordering::SeqCst) {
                yielded = true;
                break;
            }
        }
        // Dropping the events closes the connection, and llama-server stops
        // generating for a caller that has gone.

        if let Some(mut last) = last {
            tokens += tokens_of(&last);
            predicted += last["tokens_predicted"].as_u64().unwrap_or(produced);
            if last.get("prompt").is_some() {
                last["prompt"] = json!(prompt);
            }
            last["tokens_predicted"] = json!(predicted);
            last["omnia"] = json!({"segments": segments, "resumed": segments - 1});
            return match writer.take() {
                Some(mut w) => {
                    let _ = w.chunk(format!("data: {last}\n\n").as_bytes());
                    (tokens, w.finish())
                }
                None => {
                    last["content"] = json!(generated);
                    (
                        tokens,
                        server::write_response(
                            stream,
                            200,
                            "application/json",
                            last.to_string().as_bytes(),
                        ),
                    )
                }
            };
        }
        if !yielded {
            fail!(HttpError::Malformed(
                "the model server ended the stream without finishing".into()
            ));
        }

        // A person is waiting. Count what was done, give the slot up, and
        // wait for it back.
        tokens += produced;
        predicted += produced;
        if predicted >= limit {
            // Nothing left to generate: the person's arrival and the last
            // token crossed. Finish with what there is.
            let done = json!({
                "content": if writer.is_some() { String::new() } else { generated.clone() },
                "stop": true,
                "stop_type": "limit",
                "tokens_predicted": predicted,
                "omnia": {"segments": segments, "resumed": segments - 1},
            });
            return match writer.take() {
                Some(mut w) => {
                    let _ = w.chunk(format!("data: {done}\n\n").as_bytes());
                    (tokens, w.finish())
                }
                None => (
                    tokens,
                    server::write_response(
                        stream,
                        200,
                        "application/json",
                        done.to_string().as_bytes(),
                    ),
                ),
            };
        }
        slot.scheduler.yield_slot(slot.id);
        match slot.scheduler.wait(slot.id, gone) {
            Some(next) => flag = next,
            None => return (tokens, Ok(())),
        }
    }
}

/// Has the caller hung up? Asked while it waits its turn, so a queue of
/// abandoned requests does not run for nobody.
fn hung_up(fd: RawFd) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: one valid pollfd, and a zero timeout.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// The uid on the other end of a unix socket, from the kernel.
fn peer_uid(fd: RawFd) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len describe a ucred-sized buffer the call fills.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(cred.uid)
}

/// The user name of a uid, through NSS: systemd's dynamic users included.
fn user_name(uid: u32) -> Option<String> {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is to a buffer of the size given, owned here.
    let r = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if r != 0 || result.is_null() {
        return None;
    }
    // SAFETY: on success pw_name points at a NUL-terminated string in buf.
    let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) };
    Some(name.to_string_lossy().into_owned())
}

/// What `GET /scheduler` returns.
pub fn status(shared: &Shared) -> Value {
    let (running, people_waiting, agents_waiting, preemptions) = {
        let state = shared.scheduler.lock();
        let running = state.running().map(|r| {
            json!({
                "who": r.class.label(),
                "resumable": r.preemptible,
                "seconds": (r.since.elapsed().as_secs_f32() * 10.0).round() / 10.0,
            })
        });
        let (people, agents) = state.waiting();
        (running, people, agents, state.preemptions)
    };
    let mut usage = shared.usage();
    let agents: serde_json::Map<String, Value> = usage
        .agents()
        .into_iter()
        .map(|(name, used)| {
            let budget = omnia_agent::model_budget(&name).ok().flatten();
            (
                name,
                json!({
                    "used": used,
                    "tokens_per_day": budget.map(|b| b.tokens_per_day),
                    "max_tokens_per_request": budget.map(|b| b.max_tokens_per_request),
                }),
            )
        })
        .collect();
    json!({
        "running": running,
        "waiting": {"people": people_waiting, "agents": agents_waiting},
        "served": shared.served.load(Ordering::SeqCst),
        "refused": shared.refused.load(Ordering::SeqCst),
        "resumed_after_a_person": preemptions,
        "uptime_seconds": shared.started.elapsed().as_secs(),
        "compute": shared.compute(),
        "today": {"people_tokens": usage.people(), "agents": agents},
    })
}

#[cfg(test)]
mod tests;
