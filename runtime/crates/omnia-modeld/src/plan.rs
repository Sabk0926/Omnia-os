//! What the server will run, decided before anything runs.
//!
//! Every refusal happens here, from configuration and the state of the disk,
//! so that `omnia-modeld check` can say exactly what `serve` would do and why
//! it would not. Nothing in this module starts a process or writes a file.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use omnia_core::config::Settings;
use omnia_model::{PinnedModel, Tier};

use crate::gpu::{self, Compute};

/// The server, its model and how it is started.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub tier: Tier,
    pub server: PathBuf,
    pub model: PathBuf,
    /// The pin this file must match. `None` when an admin named a file with
    /// `[modeld] model_file`, which is served as it is.
    pub pinned: Option<&'static PinnedModel>,
    /// Where the front door answers: loopback TCP, and a unix socket.
    pub host: String,
    pub port: u16,
    pub socket: PathBuf,
    /// Where llama-server itself listens, behind the front door.
    pub upstream: PathBuf,
    pub context: u32,
    pub threads: u32,
    /// The GPU or the CPU, and why.
    pub compute: Compute,
}

/// Why there is nothing to serve.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// The usual state of a fresh machine: the tier is pinned, but its file
    /// has not been downloaded. Not an error, and the unit is skipped rather
    /// than failed.
    NotFetched {
        /// `None` for the decision model.
        tier: Option<Tier>,
        model: &'static PinnedModel,
        path: PathBuf,
    },
    /// Something an admin has to change.
    Misconfigured(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotFetched {
                tier: Some(tier),
                model,
                path,
            } => write!(
                f,
                "no model to serve: the {tier} tier runs {} ({}), which is not at {} yet. \
                 Fetch it with: sudo omnia-modeld fetch",
                model.file,
                model.size_gb(),
                path.display()
            ),
            Refusal::NotFetched {
                tier: None,
                model,
                path,
            } => write!(
                f,
                "no decision model to serve: {} ({}) is not at {} yet. \
                 Fetch it with: sudo omnia-modeld fetch decisions",
                model.file,
                model.size_gb(),
                path.display()
            ),
            Refusal::Misconfigured(why) => f.write_str(why),
        }
    }
}

/// What the machine offers, separated out so the decision can be tested.
#[derive(Debug, Clone)]
pub struct Machine {
    pub models_dir: PathBuf,
    /// Total memory in bytes, when it could be read.
    pub memory: Option<u64>,
    /// Its GPU device files, and the drop-in that gives them to the server.
    pub gpu: gpu::View,
    /// CPU threads for matrix work, as Omnia counts them (cpu.rs), when the
    /// cores could be read: what `threads = 0` means.
    pub math_cores: Option<u32>,
}

impl Machine {
    pub fn this_one() -> Machine {
        Machine {
            models_dir: omnia_core::paths::models_dir(),
            memory: total_memory(),
            gpu: gpu::View::this_one(),
            math_cores: crate::cpu::math_cores(Path::new("/sys")),
        }
    }
}

pub fn resolve(settings: &Settings, machine: &Machine) -> Result<Plan, Refusal> {
    let tier: Tier = settings
        .model
        .tier
        .parse()
        .map_err(|e| Refusal::Misconfigured(format!("[model] tier: {e}")))?;
    if matches!(tier, Tier::Micro | Tier::Cloud) {
        return Err(Refusal::Misconfigured(format!(
            "[model] tier is {tier}, which omnia-modeld does not serve: micro has no pinned \
             model yet, and cloud never runs on this machine. Use orchestrator or desktop."
        )));
    }

    // The server has no authentication. Anything that can reach the port can
    // use the model and read what it was last asked, so the port is for this
    // machine and nobody else.
    let host = settings.model.host.trim().to_string();
    if !is_loopback(&host) {
        return Err(Refusal::Misconfigured(format!(
            "[model] host is {host}, but omnia-modeld only listens on loopback \
             (127.0.0.1, ::1 or localhost): llama-server has no authentication"
        )));
    }

    let modeld = &settings.modeld;
    let socket = PathBuf::from(settings.model.socket.trim());
    let upstream = PathBuf::from(modeld.upstream.trim());
    if !socket.is_absolute() {
        return Err(Refusal::Misconfigured(format!(
            "[model] socket is {:?}; it must be an absolute path",
            settings.model.socket
        )));
    }
    if !upstream.is_absolute() || upstream.extension().map_or(true, |e| e != "sock") {
        return Err(Refusal::Misconfigured(format!(
            "[modeld] upstream is {:?}; it must be an absolute path ending in .sock, \
             which is how llama-server knows to listen on a unix socket",
            modeld.upstream
        )));
    }
    if upstream.parent() == socket.parent() {
        return Err(Refusal::Misconfigured(
            "[modeld] upstream must be in a directory of its own, not beside [model] \
             socket: that directory is closed to everyone but this service, so nothing \
             reaches the model around the queue"
                .into(),
        ));
    }
    let server = PathBuf::from(&modeld.server);
    if !is_executable(&server) {
        return Err(Refusal::Misconfigured(format!(
            "llama-server is not at {} (from [modeld] server). It comes with the \
             omnia-llama package.",
            server.display()
        )));
    }
    let gpu_settings = gpu::Settings::from_config(modeld).map_err(Refusal::Misconfigured)?;
    if modeld.context < 512 {
        return Err(Refusal::Misconfigured(format!(
            "[modeld] context is {}; a request alone needs a few thousand tokens",
            modeld.context
        )));
    }

    let (model, pinned) = if modeld.model_file.trim().is_empty() {
        let Some(pin) = omnia_model::pinned(tier) else {
            return Err(Refusal::Misconfigured(format!(
                "the {tier} tier has no pinned model"
            )));
        };
        let path = machine.models_dir.join(pin.file);
        if !path.is_file() {
            return Err(Refusal::NotFetched {
                tier: Some(tier),
                model: pin,
                path,
            });
        }
        (path, Some(pin))
    } else {
        let path = PathBuf::from(modeld.model_file.trim());
        if !path.is_file() {
            return Err(Refusal::Misconfigured(format!(
                "[modeld] model_file is {}, which is not a file",
                path.display()
            )));
        }
        (path, None)
    };

    let size = std::fs::metadata(&model).map(|m| m.len()).unwrap_or(0);
    let headroom = modeld.memory_headroom_mb.saturating_mul(1 << 20);
    let compute = gpu::decide(&gpu_settings, &server, &machine.gpu);
    if let Some(memory) = machine.memory {
        if memory < needs_memory(size, headroom, compute.is_gpu()) {
            return Err(Refusal::Misconfigured(format!(
                "this machine has {} of memory, and {} needs {} for itself plus {} for \
                 everything else ([modeld] memory_headroom_mb). Serving it would push the \
                 machine into swap. Use a smaller tier, or a machine with more memory.",
                human_size(memory),
                model.file_name().unwrap_or_default().to_string_lossy(),
                human_size(size),
                human_size(headroom),
            )));
        }
    }

    Ok(Plan {
        tier,
        server,
        model,
        pinned,
        host,
        port: settings.model.port,
        socket,
        upstream,
        context: modeld.context,
        threads: threads(modeld.threads, machine),
        compute,
    })
}

/// The configured threads, or with 0 the ones Omnia counted (cpu.rs). Still 0
/// when the cores could not be read, which leaves it to llama.cpp.
pub fn threads(configured: u32, machine: &Machine) -> u32 {
    if configured > 0 {
        configured
    } else {
        machine.math_cores.unwrap_or(0)
    }
}

impl Plan {
    /// The server's command line.
    ///
    /// Each flag is a decision, so each is explained:
    pub fn argv(&self) -> Vec<String> {
        let mut argv = vec![
            self.server.display().to_string(),
            "--model".into(),
            self.model.display().to_string(),
            // A unix socket only omnia-modeld can reach: everything goes
            // through its queue (front.rs). Its door is loopback; see
            // `resolve`.
            "--host".into(),
            self.upstream.display().to_string(),
            "--ctx-size".into(),
            self.context.to_string(),
            // One slot. The KV cache holds one conversation's prefix, and with
            // several slots consecutive requests can land in different ones
            // and miss the cache they were built to hit.
            "--parallel".into(),
            "1".into(),
            // Keep the whole sliding-window cache. Gemma 4 interleaves
            // sliding-window layers with global ones, and by default llama.cpp
            // keeps only the window for those, which it cannot roll back to a
            // shared prefix: every request then re-reads the whole prompt.
            // Measured on Gemma 4 E2B, 4 x86 cores, consecutive `omni why`
            // requests: 0% of the prompt reused without this, 62-66% with it,
            // prefill 1.2 s down to 0.55 s, for 92 MiB more memory. Models
            // without sliding windows ignore it.
            "--swa-full".into(),
            // The model's own chat template, which `omnia-model` applies
            // through /apply-template.
            "--jinja".into(),
            // No browser chat on a port meant for this machine's programs.
            "--no-webui".into(),
            // /slots shows the last prompt in each slot. Every local user can
            // reach the port, and a prompt holds someone's command and its
            // error output.
            "--no-slots".into(),
            // What /props and the logs call the model: the role, not a file.
            "--alias".into(),
            self.tier.to_string(),
        ];
        if self.threads > 0 {
            argv.push("--threads".into());
            argv.push(self.threads.to_string());
        }
        // The GPU, or `--device none`: see gpu.rs.
        argv.extend(self.compute.argv());
        argv
    }

    /// The same plan on the CPU, for a server that could not load the model
    /// on the GPU it was given.
    pub fn on_the_cpu(&self, why: String) -> Plan {
        Plan {
            compute: Compute::Cpu { why },
            ..self.clone()
        }
    }

    /// The command line as one line a person can read.
    pub fn command_line(&self) -> String {
        self.argv()
            .iter()
            .map(|word| {
                if word.is_empty() || word.contains(char::is_whitespace) {
                    format!("'{word}'")
                } else {
                    word.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The memory a model needs beside everything else. On a GPU the weights
/// are on the GPU, or in memory as far as llama.cpp's `--fit` puts them there
/// because the GPU could not hold them; it checks that against what is free,
/// and a server that cannot load there starts again on the CPU (serve.rs).
pub fn needs_memory(size: u64, headroom: u64, on_gpu: bool) -> u64 {
    if on_gpu {
        headroom
    } else {
        size.saturating_add(headroom)
    }
}

/// Whether the language model would run on a GPU here: given one, with the
/// backend, and `[modeld] gpu` not off. For checks made outside the server.
pub fn on_gpu(settings: &Settings) -> bool {
    gpu::Settings::from_config(&settings.modeld).is_ok_and(|gpu_settings| {
        gpu::decide(
            &gpu_settings,
            Path::new(&settings.modeld.server),
            &gpu::View::this_one(),
        )
        .is_gpu()
    })
}

fn is_loopback(host: &str) -> bool {
    if host == "localhost" || host == "::1" || host == "[::1]" {
        return true;
    }
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(address) => address.is_loopback(),
        Err(_) => false,
    }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// MemTotal, in bytes.
pub fn total_memory() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_memtotal(&meminfo)
}

fn parse_memtotal(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// Gigabytes for models, megabytes for anything smaller, one decimal.
pub fn human_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.1} MB", bytes as f64 / 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_core::config::Config;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("omnia-modeld-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("models")).unwrap();
            Scratch(dir)
        }

        fn server(&self) -> PathBuf {
            let path = self.0.join("llama-server");
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn machine(&self, memory: u64) -> Machine {
            Machine {
                models_dir: self.0.join("models"),
                memory: Some(memory),
                gpu: gpu::View {
                    dev: self.0.join("dev"),
                    drop_in: self.0.join("50-omnia-gpu.conf"),
                },
                math_cores: None,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn settings(server: &Path) -> Settings {
        let mut settings = Config::load(false).unwrap().settings;
        settings.modeld.server = server.display().to_string();
        settings
    }

    const PLENTY: u64 = 64 << 30;

    #[test]
    fn a_fresh_machine_has_nothing_fetched_and_says_how_to_fix_it() {
        let scratch = Scratch::new("fresh");
        let settings = settings(&scratch.server());
        let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
        assert!(matches!(
            refusal,
            Refusal::NotFetched {
                tier: Some(Tier::Orchestrator),
                ..
            }
        ));
        assert!(
            refusal.to_string().contains("sudo omnia-modeld fetch"),
            "{refusal}"
        );
    }

    #[test]
    fn a_fetched_pin_is_served_on_loopback_with_one_slot() {
        let scratch = Scratch::new("fetched");
        let settings = settings(&scratch.server());
        let pin = omnia_model::pinned(Tier::Orchestrator).unwrap();
        std::fs::write(scratch.0.join("models").join(pin.file), b"gguf").unwrap();

        let plan = resolve(&settings, &scratch.machine(PLENTY)).unwrap();
        assert_eq!(plan.pinned, Some(pin));
        let argv = plan.argv();
        let after = |flag: &str| argv[argv.iter().position(|a| a == flag).unwrap() + 1].clone();
        assert_eq!(after("--host"), "/run/omnia-modeld/llama/llama.sock");
        assert!(
            !argv.contains(&"--port".to_string()),
            "no TCP port of its own"
        );
        assert_eq!((plan.host.as_str(), plan.port), ("127.0.0.1", 9111));
        assert_eq!(plan.socket, Path::new("/run/omnia-modeld/model.sock"));
        assert_eq!(after("--parallel"), "1");
        assert_eq!(after("--alias"), "orchestrator");
        assert!(argv.contains(&"--no-slots".to_string()));
        assert!(argv.contains(&"--no-webui".to_string()));
        assert!(
            argv.contains(&"--swa-full".to_string()),
            "without it Gemma 4 reuses none of a shared prefix"
        );
        assert!(
            !argv.contains(&"--threads".to_string()),
            "0, with cores that could not be read, leaves it to llama.cpp"
        );
        assert!(
            argv.windows(2).any(|w| w == ["--device", "none"]),
            "no backend, no grant: the CPU, said out loud"
        );
    }

    #[test]
    fn a_gpu_given_to_the_server_is_used_and_can_be_turned_off() {
        let scratch = Scratch::new("gpu");
        let server = scratch.server();
        std::fs::write(server.with_file_name("libggml-vulkan.so"), b"").unwrap();
        std::fs::create_dir_all(scratch.0.join("dev/dri")).unwrap();
        std::fs::write(scratch.0.join("dev/dri/renderD128"), b"").unwrap();
        let node = PathBuf::from("/dev/dri/renderD128");
        std::fs::write(
            scratch.0.join("50-omnia-gpu.conf"),
            gpu::drop_in(&[node], &["render".to_string()]),
        )
        .unwrap();
        let mut settings = settings(&server);
        let model = scratch.0.join("stories.gguf");
        std::fs::write(&model, b"gguf").unwrap();
        settings.modeld.model_file = model.display().to_string();

        let plan = resolve(&settings, &scratch.machine(PLENTY)).unwrap();
        assert!(plan.compute.is_gpu(), "{:?}", plan.compute);
        let argv = plan.argv();
        assert!(!argv.contains(&"none".to_string()));
        assert!(argv.windows(2).any(|w| w == ["--fit-target", "1024"]));

        let cpu = plan.on_the_cpu("it failed".into());
        assert!(cpu.argv().windows(2).any(|w| w == ["--device", "none"]));
        assert_eq!(cpu.model, plan.model);

        settings.modeld.gpu = "off".into();
        let plan = resolve(&settings, &scratch.machine(PLENTY)).unwrap();
        assert!(!plan.compute.is_gpu());
        settings.modeld.gpu = "yes".into();
        assert!(matches!(
            resolve(&settings, &scratch.machine(PLENTY)),
            Err(Refusal::Misconfigured(_))
        ));
    }

    #[test]
    fn the_server_is_kept_behind_the_queue() {
        let scratch = Scratch::new("sockets");
        let mut settings = settings(&scratch.server());
        settings.modeld.upstream = "/run/omnia-modeld/llama.sock".into();
        let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
        assert!(
            refusal.to_string().contains("directory of its own"),
            "{refusal}"
        );
        settings.modeld.upstream = "/run/omnia-modeld/llama/llama".into();
        let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
        assert!(refusal.to_string().contains(".sock"), "{refusal}");
        let mut settings = self::settings(&scratch.server());
        settings.model.socket = "model.sock".into();
        let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
        assert!(refusal.to_string().contains("absolute"), "{refusal}");
    }

    #[test]
    fn a_host_anyone_could_reach_is_refused() {
        let scratch = Scratch::new("host");
        for host in ["0.0.0.0", "192.168.1.10", "example.com", "::"] {
            let mut settings = settings(&scratch.server());
            settings.model.host = host.into();
            let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
            assert!(
                refusal.to_string().contains("loopback"),
                "{host}: {refusal}"
            );
        }
        for host in ["127.0.0.1", "127.0.0.2", "::1", "localhost"] {
            assert!(is_loopback(host), "{host}");
        }
    }

    #[test]
    fn too_little_memory_is_refused_with_the_numbers() {
        let scratch = Scratch::new("memory");
        let mut settings = settings(&scratch.server());
        let model = scratch.0.join("tiny.gguf");
        std::fs::write(&model, vec![0u8; 4096]).unwrap();
        settings.modeld.model_file = model.display().to_string();
        settings.modeld.memory_headroom_mb = 1024;

        let refusal = resolve(&settings, &scratch.machine(512 << 20)).unwrap_err();
        assert!(refusal.to_string().contains("memory"), "{refusal}");
        assert!(resolve(&settings, &scratch.machine(2 << 30)).is_ok());
    }

    #[test]
    fn threads_are_the_counted_cores_unless_configured() {
        let scratch = Scratch::new("threads");
        let mut settings = settings(&scratch.server());
        let model = scratch.0.join("stories.gguf");
        std::fs::write(&model, b"gguf").unwrap();
        settings.modeld.model_file = model.display().to_string();
        let mut machine = scratch.machine(PLENTY);
        machine.math_cores = Some(8);
        assert!(resolve(&settings, &machine)
            .unwrap()
            .command_line()
            .contains("--threads 8"));
        settings.modeld.threads = 3;
        assert!(resolve(&settings, &machine)
            .unwrap()
            .command_line()
            .contains("--threads 3"));
    }

    #[test]
    fn a_named_file_is_served_unpinned() {
        let scratch = Scratch::new("named");
        let mut settings = settings(&scratch.server());
        let model = scratch.0.join("stories.gguf");
        std::fs::write(&model, b"gguf").unwrap();
        settings.modeld.model_file = model.display().to_string();
        settings.modeld.threads = 2;

        let plan = resolve(&settings, &scratch.machine(PLENTY)).unwrap();
        assert_eq!(plan.pinned, None);
        assert_eq!(plan.model, model);
        assert!(plan.command_line().contains("--threads 2"));
    }

    #[test]
    fn missing_server_and_unservable_tiers_are_configuration_errors() {
        let scratch = Scratch::new("config");
        let settings_without = settings(&scratch.0.join("nope"));
        let refusal = resolve(&settings_without, &scratch.machine(PLENTY)).unwrap_err();
        assert!(refusal.to_string().contains("omnia-llama"), "{refusal}");

        for tier in ["cloud", "micro"] {
            let mut settings = settings(&scratch.server());
            settings.model.tier = tier.into();
            let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
            assert!(matches!(refusal, Refusal::Misconfigured(_)), "{tier}");
        }
    }

    #[test]
    fn sizes_read_in_the_unit_that_fits() {
        assert_eq!(human_size(3_349_516_256), "3.3 GB");
        assert_eq!(human_size(1_185_376), "1.2 MB");
    }

    #[test]
    fn memtotal_is_read_in_bytes() {
        let meminfo = "MemTotal:        8041228 kB\nMemFree:  100 kB\n";
        assert_eq!(parse_memtotal(meminfo), Some(8_041_228 * 1024));
        assert_eq!(parse_memtotal("nothing"), None);
    }
}
