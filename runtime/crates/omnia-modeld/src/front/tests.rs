//! The front door against a fake llama-server on a unix socket: one that
//! streams a token every few milliseconds and writes down what it was asked.

use std::io::{BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use serde_json::{json, Value};

use super::*;

/// Manifests for the agents these tests use, under a prefix of their own.
/// The environment is the process's, so it is set once for every test.
fn agents() {
    static SETUP: Once = Once::new();
    SETUP.call_once(|| {
        let root = std::env::temp_dir().join(format!("omnia-front-{}", std::process::id()));
        let manifests = root.join("share/omnia/agents");
        for (name, manifest) in [
            (
                "writer",
                "[model]\ntokens_per_day = 100000\nmax_tokens_per_request = 20\n",
            ),
            (
                "tight",
                "[model]\ntokens_per_day = 5\nmax_tokens_per_request = 20\n",
            ),
            ("silent", "name = \"silent\"\n"),
        ] {
            std::fs::create_dir_all(manifests.join(name)).unwrap();
            std::fs::write(manifests.join(name).join("agent.toml"), manifest).unwrap();
        }
        std::env::set_var("OMNIA_PREFIX", &root);
        std::env::set_var("OMNIA_ETC", root.join("etc"));
    });
}

/// A stand-in for llama-server: each token is "a", one every `pace`.
struct Fake {
    socket: PathBuf,
    asked: Arc<Mutex<Vec<Value>>>,
}

fn fake(name: &str, pace: Duration) -> Fake {
    let dir = std::env::temp_dir().join(format!("omnia-fake-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("llama.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    {
        let asked = Arc::clone(&asked);
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let asked = Arc::clone(&asked);
                std::thread::spawn(move || serve_one(conn, pace, &asked));
            }
        });
    }
    Fake { socket, asked }
}

fn serve_one(mut conn: UnixStream, pace: Duration, asked: &Mutex<Vec<Value>>) {
    let Ok(Some(request)) = server::read_request(&mut BufReader::new(conn.try_clone().unwrap()))
    else {
        return;
    };
    if request.path != "/completion" {
        let _ = server::write_response(&mut conn, 200, "application/json", b"{\"status\":\"ok\"}");
        return;
    }
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    asked.lock().unwrap().push(body.clone());
    let n = body["n_predict"].as_u64().unwrap_or(10).min(50);
    let prompt_n = body["prompt"].as_str().map_or(0, str::len) as u64;
    let last = json!({
        "content": "", "stop": true, "tokens_predicted": n, "prompt": body["prompt"],
        "timings": {"prompt_n": prompt_n, "predicted_n": n},
    });
    if body["stream"].as_bool() != Some(true) {
        let mut whole = last.clone();
        whole["content"] = json!("a".repeat(n as usize));
        let _ = server::write_response(
            &mut conn,
            200,
            "application/json",
            whole.to_string().as_bytes(),
        );
        return;
    }
    let Ok(mut writer) = ChunkedWriter::start(conn, 200, "text/event-stream") else {
        return;
    };
    for _ in 0..n {
        std::thread::sleep(pace);
        if writer
            .chunk(b"data: {\"content\":\"a\",\"stop\":false}\n\n")
            .is_err()
        {
            return; // the caller hung up: stop generating, as llama-server does
        }
    }
    let _ = writer.chunk(format!("data: {last}\n\n").as_bytes());
    let _ = writer.finish();
}

fn shared(fake: &Fake) -> Arc<Shared> {
    Arc::new(Shared::new(
        Client::unix(&fake.socket, Duration::from_secs(10)),
        Usage::load(None),
    ))
}

/// Send a request as `who`, return the status and the body.
fn ask(shared: &Arc<Shared>, who: Who, method: &str, path: &str, body: &Value) -> (u16, String) {
    let (mut client, server_end) = UnixStream::pair().unwrap();
    let handler = {
        let shared = Arc::clone(shared);
        std::thread::spawn(move || handle(&shared, Stream::Unix(server_end), &who))
    };
    let text = body.to_string();
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{text}",
        text.len()
    )
    .unwrap();
    let mut reader = BufReader::new(client);
    let (status, headers) = omnia_http::read_head(&mut reader).unwrap();
    let mut body = String::new();
    if omnia_http::is_chunked(&headers) {
        body = omnia_http::read_body(&mut reader, &headers).unwrap();
    } else {
        reader.read_to_string(&mut body).unwrap();
    }
    handler.join().unwrap();
    (status, body)
}

#[test]
fn a_person_is_served_as_asked() {
    let fake = fake("person", Duration::from_millis(1));
    let shared = shared(&fake);
    let (status, body) = ask(
        &shared,
        Who::Person,
        "POST",
        "/completion",
        &json!({"prompt": "hi", "n_predict": 3}),
    );
    assert_eq!(status, 200, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["content"], "aaa");
    // A person's request is not capped and not rewritten.
    assert_eq!(fake.asked.lock().unwrap()[0]["n_predict"], 3);
    assert_eq!(fake.asked.lock().unwrap()[0].get("stream"), None);
}

#[test]
fn an_agent_is_capped_to_its_manifest() {
    agents();
    let fake = fake("capped", Duration::from_millis(1));
    let shared = shared(&fake);
    let (status, body) = ask(
        &shared,
        Who::Agent("writer".into()),
        "POST",
        "/completion",
        &json!({"prompt": "hi", "n_predict": 5000}),
    );
    assert_eq!(status, 200, "{body}");
    let asked = fake.asked.lock().unwrap();
    assert_eq!(asked[0]["n_predict"], 20, "{asked:?}");
    // Streamed from the model so it could be interrupted, though the agent
    // asked for one answer.
    assert_eq!(asked[0]["stream"], true);
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["content"], "a".repeat(20));
    let used = shared.usage().used("writer");
    assert_eq!(used, 2 + 20, "prompt tokens read plus tokens generated");
}

#[test]
fn an_agent_over_its_budget_is_refused_until_tomorrow() {
    agents();
    let fake = fake("tight", Duration::from_millis(1));
    let shared = shared(&fake);
    let request = json!({"prompt": "hi", "n_predict": 10});
    // The first request is capped to what is left (5), and spends it.
    let (status, _) = ask(
        &shared,
        Who::Agent("tight".into()),
        "POST",
        "/completion",
        &request,
    );
    assert_eq!(status, 200);
    assert_eq!(fake.asked.lock().unwrap()[0]["n_predict"], 5);
    let (status, body) = ask(
        &shared,
        Who::Agent("tight".into()),
        "POST",
        "/completion",
        &request,
    );
    assert_eq!(status, 429, "{body}");
    assert!(body.contains("00:00 UTC"), "{body}");
    assert_eq!(
        fake.asked.lock().unwrap().len(),
        1,
        "the refused request reached the model"
    );
}

#[test]
fn an_agent_without_a_model_section_or_a_manifest_is_refused() {
    agents();
    let fake = fake("refused", Duration::from_millis(1));
    let shared = shared(&fake);
    let request = json!({"prompt": "hi"});
    let (status, body) = ask(
        &shared,
        Who::Agent("silent".into()),
        "POST",
        "/completion",
        &request,
    );
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("asks for no model"), "{body}");
    let (status, body) = ask(
        &shared,
        Who::Agent("nobody".into()),
        "POST",
        "/completion",
        &request,
    );
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("no manifest"), "{body}");
    assert!(fake.asked.lock().unwrap().is_empty());
}

#[test]
fn a_person_interrupts_an_agent_which_then_finishes_its_answer() {
    agents();
    let fake = fake("interrupt", Duration::from_millis(25));
    let shared = shared(&fake);

    let agent = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            ask(
                &shared,
                Who::Agent("writer".into()),
                "POST",
                "/completion",
                &json!({"prompt": "Once", "n_predict": 20}),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(150));
    let (status, _) = ask(
        &shared,
        Who::Person,
        "POST",
        "/completion",
        &json!({"prompt": "quick", "n_predict": 2}),
    );
    assert_eq!(status, 200);

    let (status, body) = agent.join().unwrap();
    assert_eq!(status, 200, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    // The agent gets its whole answer, as one response.
    assert_eq!(body["content"], "a".repeat(20), "{body}");
    assert_eq!(body["tokens_predicted"], 20);
    assert_eq!(body["prompt"], "Once");
    assert_eq!(body["omnia"]["resumed"], 1, "{body}");

    // The model saw: the agent's start, the person, then the agent resumed
    // from where it stopped, with only the rest left to generate.
    let asked = fake.asked.lock().unwrap();
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert_eq!(asked[1]["prompt"], "quick");
    let resumed = asked[2]["prompt"].as_str().unwrap();
    let done = resumed.len() - "Once".len();
    assert!(
        resumed.starts_with("Once") && done > 0 && done < 20,
        "{resumed}"
    );
    assert_eq!(asked[2]["n_predict"].as_u64().unwrap() as usize, 20 - done);
    assert_eq!(shared.scheduler.lock().preemptions, 1);
}

#[test]
fn a_grammar_request_runs_to_the_end() {
    agents();
    let fake = fake("grammar", Duration::from_millis(20));
    let shared = shared(&fake);
    let agent = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            ask(
                &shared,
                Who::Agent("writer".into()),
                "POST",
                "/completion",
                &json!({"prompt": "x", "n_predict": 10, "json_schema": {"type": "object"}}),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    let (status, _) = ask(
        &shared,
        Who::Person,
        "POST",
        "/completion",
        &json!({"prompt": "y"}),
    );
    assert_eq!(status, 200);
    let (status, _) = agent.join().unwrap();
    assert_eq!(status, 200);
    let asked = fake.asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "the grammar request was split: {asked:?}");
    assert_eq!(asked[0]["prompt"], "x");
    assert_eq!(shared.scheduler.lock().preemptions, 0);
}

#[test]
fn a_stream_is_relayed_as_one() {
    agents();
    let fake = fake("stream", Duration::from_millis(1));
    let shared = shared(&fake);
    let (status, body) = ask(
        &shared,
        Who::Agent("writer".into()),
        "POST",
        "/completion",
        &json!({"prompt": "hi", "n_predict": 4, "stream": true}),
    );
    assert_eq!(status, 200);
    let tokens = body.matches("\"content\":\"a\"").count();
    assert_eq!(tokens, 4, "{body}");
    assert!(body.contains("\"stop\":true"), "{body}");
}

#[test]
fn routes_around_the_queue_are_closed() {
    let fake = fake("closed", Duration::from_millis(1));
    let shared = shared(&fake);
    for path in [
        "/v1/chat/completions",
        "/v1/completions",
        "/infill",
        "/embedding",
        "/slots",
    ] {
        let (status, body) = ask(&shared, Who::Person, "POST", path, &json!({}));
        assert_eq!(status, 501, "{path}: {body}");
    }
    let (status, _) = ask(&shared, Who::Person, "GET", "/slots", &json!({}));
    assert_eq!(status, 501);
    let (status, body) = ask(&shared, Who::Person, "GET", "/health", &json!({}));
    assert_eq!(status, 200, "{body}");
    assert!(fake.asked.lock().unwrap().is_empty());
}

#[test]
fn the_status_shows_the_queue_and_the_day() {
    agents();
    let fake = fake("status", Duration::from_millis(1));
    let shared = shared(&fake);
    ask(
        &shared,
        Who::Agent("writer".into()),
        "POST",
        "/completion",
        &json!({"prompt": "hi"}),
    );
    let (status, body) = ask(&shared, Who::Person, "GET", "/scheduler", &json!({}));
    assert_eq!(status, 200);
    let status: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status["served"], 1);
    assert_eq!(
        status["today"]["agents"]["writer"]["tokens_per_day"],
        100000
    );
    assert!(
        status["today"]["agents"]["writer"]["used"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn callers_are_known_by_their_user() {
    assert_eq!(identify(1000, Some("ada")), Who::Person);
    assert_eq!(identify(0, Some("root")), Who::Person);
    assert_eq!(
        identify(61200, Some("omnia-agent-writer")),
        Who::Agent("writer".into())
    );
    assert!(matches!(
        identify(61200, Some("omnia-agent-BAD")),
        Who::Refused(_)
    ));
    // A dynamic user nobody can name is not taken for a person.
    assert!(matches!(identify(61200, None), Who::Refused(_)));
    assert_eq!(identify(1000, None), Who::Person);
}
