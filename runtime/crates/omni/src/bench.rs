//! `omni doctor --benchmark`: how fast the local model is on this machine.
//!
//! The design is sized around numbers nobody had measured on the hardware it
//! targets ("a Pi 5 does roughly 5 tokens a second"). This measures them, on
//! whatever machine it runs on, against the server `omnia-modeld` is running,
//! so a board's real figures replace an estimate. `--json` prints the same
//! numbers for collecting across machines.
//!
//! What it measures, and why each:
//!
//! * **prefill, cold**: a prompt with a unique marker at its start, so nothing
//!   can come from the cache. Prefill is compute-bound and dominates this
//!   workload: thousands of tokens of state in, a short answer out.
//! * **prefill, cached**: the same prefix with a different request, which is
//!   every real request after the first. The gap between the two is what the
//!   prompt cache is worth here.
//! * **generation**: exactly 128 tokens, three times, the median. Generation
//!   is memory-bandwidth-bound, so it is the number that moves most between
//!   a laptop and a board.
//! * **a real plan**: one attempt by the actual planner, schema and all.
//! * **memory**: what the server holds, split into its own and the mapped
//!   model file, which the kernel can drop and re-read under pressure.
//!
//! Nothing here changes the machine. It only asks the model questions.

use std::fmt::Write as _;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use omnia_core::{Error, Result};
use omnia_model::{Completion, ModelClient, Prompt};
use serde_json::json;

use crate::args::PlannerChoice;
use crate::context::Context;

/// Tokens generated per generation run.
const GENERATED: u32 = 128;
const GENERATION_RUNS: usize = 3;
/// What an `omni why` explanation typically runs to, measured on Gemma 4 E2B.
const WHY_TOKENS: f64 = 150.0;

pub fn run(context: &Context, json: bool) -> Result<i32> {
    let settings = &context.config.settings.model;
    let client = ModelClient::from_config(settings);
    if !client.reachable() {
        return Err(Error::BackendUnavailable {
            message: format!(
                "nothing is answering at {}, so there is nothing to measure. Fetch a model \
                 and start the server with: sudo omnia-modeld fetch",
                settings.base_url()
            ),
        });
    }
    let model = client
        .loaded_model()
        .ok()
        .flatten()
        .unwrap_or_else(|| "unknown model".into());
    let machine = Machine::this_one();
    // Where the server put the model, in its own words: "on Vulkan0 (NVIDIA
    // GeForce RTX 5090 Laptop GPU), 31 of 31 layers", or "on the CPU: why".
    // The figures mean little without it.
    let compute = client
        .scheduler()
        .ok()
        .map(|queue| queue["compute"].clone())
        .filter(|c| c["sentence"].is_string());
    let runs = compute
        .as_ref()
        .and_then(|c| c["sentence"].as_str())
        .map(str::to_string);

    if !json {
        println!(
            "Measuring {model} on {}{}. About a minute on a desktop, a few on a board.\n",
            machine.describe(),
            runs.as_deref()
                .map(|r| format!(", {r}"))
                .unwrap_or_default()
        );
    }

    let failed = |what: &str, e: omnia_model::ModelError| {
        let message = e.to_string();
        // The server answered, but the prompt did not fit. That is a setting,
        // not an outage, and the fix is one line.
        if message.contains("exceed_context_size") || message.contains("context size") {
            return Error::config_detail(
                format!("the model's context is too small for the benchmark's {what}"),
                "it sends about 500 tokens of prompt and 128 of answer. Raise \
                 [modeld] context to 2048 or more and restart omnia-modeld",
            );
        }
        Error::BackendUnavailable {
            message: format!("{what} failed: {message}"),
        }
    };

    // Not reported: the server only says it is ready once the model has
    // loaded, so this is fast. It keeps one-off costs (the first request's
    // buffers, pages the kernel dropped) out of the figures that are.
    client
        .complete_exactly(&Prompt::new().volatile("Request", "Say yes."), 1)
        .map_err(|e| failed("warm-up", e))?;

    let stable = system_prompt();
    let cold = client
        .complete_exactly(
            &Prompt::new()
                .stable("System", &stable)
                .volatile("Request", "Answer with one word."),
            1,
        )
        .map_err(|e| failed("cold prefill", e))?;
    let cached = client
        .complete_exactly(
            &Prompt::new()
                .stable("System", &stable)
                .volatile("Request", "Name one colour."),
            1,
        )
        .map_err(|e| failed("cached prefill", e))?;

    let mut generation: Vec<f64> = Vec::new();
    for run in 0..GENERATION_RUNS {
        let completion = client
            .complete_exactly(
                &Prompt::new().stable("System", &stable).volatile(
                    "Request",
                    &format!("Tell a long story about lighthouse keeper number {run}."),
                ),
                GENERATED,
            )
            .map_err(|e| failed("generation", e))?;
        generation.push(tokens_per_second(
            completion.stats.generated,
            completion.stats.generate_ms,
        ));
    }
    let generation_rate = median(&mut generation);

    let plan = plan_attempt(context);
    let memory = server_memory(&context.config.settings.modeld.upstream);

    let cold_rate = tokens_per_second(cold.stats.evaluated, cold.stats.prefill_ms);
    let why_estimate = seconds(cached.stats.prefill_ms) + WHY_TOKENS / generation_rate.max(0.01);

    let result = Results {
        model,
        machine,
        runs,
        compute,
        cold,
        cold_rate,
        cached,
        generation_rate,
        plan,
        memory,
        why_estimate,
    };
    if json {
        println!("{}", result.to_json());
    } else {
        print!("{}", result.render());
    }
    Ok(0)
}

/// About 500 tokens of the kind of text the real prompts carry: system facts
/// and instructions. That is the planner's prompt, and long enough that the
/// rate is not swamped by fixed per-request costs. Not longer, so that it fits
/// any context a server could reasonably be given. The marker at the start makes it unique to this run, so
/// the cold measurement cannot hit a cache left by an earlier one.
fn system_prompt() -> String {
    let marker = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut text = format!("Benchmark session {marker}.\n");
    for n in 1..=11 {
        let _ = writeln!(
            text,
            "Fact {n}: the machine runs Ubuntu 24.04 with a systemd service named \
             example-{n}.service, which writes its state under /var/lib/example-{n}."
        );
    }
    text.push_str("Answer briefly and only from the facts above.");
    text
}

/// One attempt by the real planner, on the request the system was built
/// around.
fn plan_attempt(context: &Context) -> PlanResult {
    const INTENT: &str = "back up my photos every night";
    let planner = match crate::ask::planner_for(PlannerChoice::Model, context) {
        Ok(planner) => planner,
        Err(e) => {
            return PlanResult {
                seconds: 0.0,
                outcome: format!("not run: {e}"),
                valid: false,
            }
        }
    };
    let started = Instant::now();
    let answer = planner.plan(INTENT, &context.catalog, None);
    let seconds = started.elapsed().as_secs_f64();
    let (outcome, valid) = match answer {
        Ok(plan) => match context.catalog.resolve(&plan) {
            Ok(steps) => (
                format!(
                    "valid: {}",
                    steps
                        .iter()
                        .map(|s| s.part.as_str())
                        .collect::<Vec<_>>()
                        .join(" + ")
                ),
                true,
            ),
            Err(e) => (format!("rejected by the catalogue: {e}"), false),
        },
        Err(e) => (format!("no plan: {e}"), false),
    };
    PlanResult {
        seconds,
        outcome,
        valid,
    }
}

struct PlanResult {
    seconds: f64,
    outcome: String,
    valid: bool,
}

/// The server's resident memory, if this user can see its process.
struct Memory {
    total_kb: u64,
    own_kb: u64,
    mapped_kb: u64,
}

/// Someone may run a llama-server of their own beside omnia-modeld's, so the
/// one listening on omnia-modeld's `upstream` socket is preferred, and any
/// other is the fallback.
fn server_memory(upstream: &str) -> Option<Memory> {
    let host_argument = format!("--host\0{upstream}\0");
    let mut fallback = None;
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let path = entry.path();
        let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        if comm.trim() != "llama-server" {
            continue;
        }
        let Some(memory) = std::fs::read_to_string(path.join("status"))
            .ok()
            .map(|status| Memory::from_status(&status))
        else {
            continue;
        };
        let cmdline = std::fs::read(path.join("cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&cmdline).contains(&host_argument) {
            return Some(memory);
        }
        fallback.get_or_insert(memory);
    }
    fallback
}

impl Memory {
    fn from_status(status: &str) -> Memory {
        let field = |name: &str| -> u64 {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|kb| kb.parse().ok())
                .unwrap_or(0)
        };
        Memory {
            total_kb: field("VmRSS:"),
            own_kb: field("RssAnon:"),
            mapped_kb: field("RssFile:"),
        }
    }
}

/// What the numbers are about.
struct Machine {
    cpu: String,
    cores: usize,
    memory_gb: f64,
    arch: &'static str,
    /// The vector instructions llama.cpp can use here, which explain most of
    /// the difference between two CPUs of the same core count.
    simd: Vec<&'static str>,
}

impl Machine {
    fn this_one() -> Machine {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let cpu = cpuinfo
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                matches!(key.trim(), "model name" | "Model" | "Hardware")
                    .then(|| value.trim().to_string())
            })
            .unwrap_or_else(|| "an unknown CPU".into());
        let flags: Vec<&str> = cpuinfo
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                matches!(key.trim(), "flags" | "Features").then_some(value)
            })
            .map(|value| value.split_whitespace().collect())
            .unwrap_or_default();
        let simd = [
            ("avx2", "AVX2"),
            ("avx512f", "AVX-512"),
            ("avx512_vnni", "VNNI"),
            ("amx_int8", "AMX"),
            ("asimd", "NEON"),
            ("asimddp", "dot product"),
            ("i8mm", "int8 matmul"),
            ("sve", "SVE"),
        ]
        .iter()
        .filter(|(flag, _)| flags.contains(flag))
        .map(|(_, name)| *name)
        .collect();
        let memory_gb = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| {
                m.lines()
                    .find_map(|l| l.strip_prefix("MemTotal:"))
                    .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok())
            })
            .map(|kb| kb * 1024.0 / 1e9)
            .unwrap_or(0.0);
        Machine {
            cpu,
            cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            memory_gb,
            arch: std::env::consts::ARCH,
            simd,
        }
    }

    fn describe(&self) -> String {
        let mut text = format!(
            "{} ({} cores, {:.1} GB, {}",
            self.cpu, self.cores, self.memory_gb, self.arch
        );
        if !self.simd.is_empty() {
            let _ = write!(text, ", {}", self.simd.join(" "));
        }
        text.push(')');
        text
    }
}

struct Results {
    model: String,
    machine: Machine,
    /// "on Vulkan0 (…), 31 of 31 layers" or "on the CPU: why", when the
    /// server said.
    runs: Option<String>,
    /// The server's whole account, for --json.
    compute: Option<serde_json::Value>,
    cold: Completion,
    cold_rate: f64,
    cached: Completion,
    generation_rate: f64,
    plan: PlanResult,
    memory: Option<Memory>,
    why_estimate: f64,
}

impl Results {
    fn render(&self) -> String {
        let mut out = String::new();
        let mut row = |label: &str, value: String| {
            let _ = writeln!(out, "    {label:<17} {value}");
        };
        row("model", self.model.clone());
        row("machine", self.machine.describe());
        if let Some(runs) = &self.runs {
            row("runs", runs.clone());
        }
        row(
            "prefill, cold",
            format!(
                "{} tokens in {:.2} s, {:.0} tokens/s",
                self.cold.stats.evaluated,
                seconds(self.cold.stats.prefill_ms),
                self.cold_rate
            ),
        );
        let total = self.cached.stats.prompt_tokens();
        row(
            "prefill, cached",
            format!(
                "{} of {} tokens reused ({:.0}%), {:.2} s",
                self.cached.stats.cached,
                total,
                self.cached.stats.hit_ratio() * 100.0,
                seconds(self.cached.stats.prefill_ms)
            ),
        );
        row(
            "generation",
            format!(
                "{:.1} tokens/s (median of {GENERATION_RUNS} runs of {GENERATED})",
                self.generation_rate
            ),
        );
        row(
            "plan",
            format!("{:.1} s, {}", self.plan.seconds, self.plan.outcome),
        );
        row(
            "memory",
            match &self.memory {
                Some(m) => format!(
                    "{} resident: {} its own, {} of mapped model file",
                    size(m.total_kb),
                    size(m.own_kb),
                    size(m.mapped_kb)
                ),
                None => "not visible to this user (run as root to see it)".into(),
            },
        );
        let _ = writeln!(out, "\nWhat that means on this machine");
        let _ = writeln!(
            out,
            "    omni why          about {} for a typical explanation of {WHY_TOKENS:.0} \
             tokens",
            duration(self.why_estimate)
        );
        let _ = writeln!(
            out,
            "    omni ask          about {} per plan attempt, up to three attempts",
            duration(self.plan.seconds)
        );
        if self.cached.stats.cached == 0 {
            let _ = writeln!(
                out,
                "\nThe prompt cache reused nothing. For a model with sliding-window \
                 attention, llama-server needs --swa-full, which omnia-modeld passes; a \
                 server started some other way may not."
            );
        }
        out
    }

    fn to_json(&self) -> serde_json::Value {
        json!({
            "model": self.model,
            "machine": {
                "cpu": self.machine.cpu,
                "cores": self.machine.cores,
                "memory_gb": round(self.machine.memory_gb, 1),
                "arch": self.machine.arch,
                "simd": self.machine.simd,
            },
            "compute": self.compute,
            "prefill_cold": {
                "tokens": self.cold.stats.evaluated,
                "seconds": round(seconds(self.cold.stats.prefill_ms), 3),
                "tokens_per_second": round(self.cold_rate, 1),
            },
            "prefill_cached": {
                "tokens": self.cached.stats.prompt_tokens(),
                "reused": self.cached.stats.cached,
                "seconds": round(seconds(self.cached.stats.prefill_ms), 3),
            },
            "generation_tokens_per_second": round(self.generation_rate, 2),
            "plan": {
                "seconds": round(self.plan.seconds, 2),
                "valid": self.plan.valid,
                "outcome": self.plan.outcome,
            },
            "memory_kb": self.memory.as_ref().map(|m| json!({
                "resident": m.total_kb,
                "own": m.own_kb,
                "mapped_model": m.mapped_kb,
            })),
            "estimates_seconds": {
                "why": round(self.why_estimate, 1),
                "plan_attempt": round(self.plan.seconds, 1),
            },
        })
    }
}

fn tokens_per_second(tokens: u32, ms: u64) -> f64 {
    if ms == 0 {
        return 0.0;
    }
    f64::from(tokens) / seconds(ms)
}

fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// Resident sizes, in the units `free` and the doctor use.
fn size(kb: u64) -> String {
    let bytes = kb as f64 * 1024.0;
    if bytes >= 1e9 {
        format!("{:.1} GB", bytes / 1e9)
    } else {
        format!("{:.0} MB", bytes / 1e6)
    }
}

/// Whole seconds once it is long enough for that to be the useful precision.
fn duration(seconds: f64) -> String {
    if seconds >= 10.0 {
        format!("{seconds:.0} s")
    } else {
        format!("{seconds:.1} s")
    }
}

fn round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    values[values.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_medians_are_computed_safely() {
        assert_eq!(tokens_per_second(128, 8000), 16.0);
        assert_eq!(tokens_per_second(5, 0), 0.0, "no division by zero");
        assert_eq!(median(&mut [9.0, 1.0, 5.0]), 5.0);
        assert_eq!(median(&mut []), 0.0);
        assert_eq!(round(16.2549, 2), 16.25);
        assert_eq!(size(5_097_256), "5.2 GB");
        assert_eq!(size(9_000), "9 MB");
        assert_eq!(duration(9.27), "9.3 s");
        assert_eq!(duration(46.4), "46 s");
    }

    #[test]
    fn each_cold_prompt_is_unique_and_free_of_cache_breaking_markers() {
        let first = system_prompt();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = system_prompt();
        assert_ne!(first, second, "the cold measurement must not hit a cache");
        // The stable-half checker flags clocks and durations; the marker is a
        // plain number and must not trip it.
        let prompt = Prompt::new().stable("System", &first);
        assert!(
            prompt.check_stability().is_empty(),
            "{:?}",
            prompt.check_stability()
        );
        // Roughly the size of a real request's prompt.
        let words = first.split_whitespace().count();
        assert!((200..400).contains(&words), "{words} words");
    }

    #[test]
    fn memory_is_read_from_proc_status() {
        let status = "Name:\tllama-server\nVmRSS:\t 5097256 kB\nRssAnon:\t 1825636 kB\n\
                      RssFile:\t 3271620 kB\nRssShmem:\t 0 kB\n";
        let memory = Memory::from_status(status);
        assert_eq!(
            (memory.total_kb, memory.own_kb, memory.mapped_kb),
            (5_097_256, 1_825_636, 3_271_620)
        );
        assert_eq!(Memory::from_status("Name:\tx\n").total_kb, 0);
    }

    #[test]
    fn the_machine_is_described_with_what_explains_its_speed() {
        let machine = Machine {
            cpu: "Cortex-A76".into(),
            cores: 4,
            memory_gb: 8.2,
            arch: "aarch64",
            simd: vec!["NEON", "dot product"],
        };
        assert_eq!(
            machine.describe(),
            "Cortex-A76 (4 cores, 8.2 GB, aarch64, NEON dot product)"
        );
    }
}
