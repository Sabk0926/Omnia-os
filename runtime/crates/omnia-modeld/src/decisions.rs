//! The decision model's server: `omnia-modeld decisions`.
//!
//! The same llama-server binary as the tiers, run a second time with the
//! pinned decision model (Laya), which it serves through `/v1/systemone`.
//! It is a separate process, not a second model in the first one, so that
//! the language model's queue, budgets and restarts never touch it and a
//! classifier answer never waits behind a minute of generation.
//!
//! There is no queue in front of it. A decision is one forward pass of a
//! small encoder, milliseconds, and nothing an agent could hog. It listens on
//! a unix socket only, never TCP, and the socket is opened to every local
//! user once the model has loaded, as the language model's door is.

use std::path::PathBuf;

use omnia_core::config::Settings;
use omnia_model::PinnedModel;

use crate::plan::{human_size, is_executable, Machine, Refusal};

/// What `omnia-modeld decisions` will run.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionPlan {
    pub server: PathBuf,
    pub model: PathBuf,
    /// `None` when an admin named a file with `[decisions] model_file`.
    pub pinned: Option<&'static PinnedModel>,
    pub socket: PathBuf,
    pub context: u32,
    pub threads: u32,
}

pub fn resolve(settings: &Settings, machine: &Machine) -> Result<DecisionPlan, Refusal> {
    let decisions = &settings.decisions;
    let socket = PathBuf::from(decisions.socket.trim());
    if !socket.is_absolute() || socket.extension().map_or(true, |e| e != "sock") {
        return Err(Refusal::Misconfigured(format!(
            "[decisions] socket is {:?}; it must be an absolute path ending in .sock, \
             which is how llama-server knows to listen on a unix socket and not on TCP",
            decisions.socket
        )));
    }
    // sun_path is 108 bytes with its NUL; longer, and llama-server only says
    // it could not bind.
    if socket.as_os_str().len() > 107 {
        return Err(Refusal::Misconfigured(format!(
            "[decisions] socket is {} bytes long; a unix socket's path may be at most 107",
            socket.as_os_str().len()
        )));
    }
    let server = PathBuf::from(&settings.modeld.server);
    if !is_executable(&server) {
        return Err(Refusal::Misconfigured(format!(
            "llama-server is not at {} (from [modeld] server). It comes with the \
             omnia-llama package.",
            server.display()
        )));
    }
    if decisions.context < 512 {
        return Err(Refusal::Misconfigured(format!(
            "[decisions] context is {}; one request is the line, the question and its \
             options, which is several hundred tokens on its own",
            decisions.context
        )));
    }

    let (model, pinned) = if decisions.model_file.trim().is_empty() {
        let pin = &omnia_model::DECISIONS;
        let path = machine.models_dir.join(pin.file);
        if !path.is_file() {
            return Err(Refusal::NotFetched {
                tier: None,
                model: pin,
                path,
            });
        }
        (path, Some(pin))
    } else {
        let path = PathBuf::from(decisions.model_file.trim());
        if !path.is_file() {
            return Err(Refusal::Misconfigured(format!(
                "[decisions] model_file is {}, which is not a file",
                path.display()
            )));
        }
        (path, None)
    };

    // Only its own size counts here, plus the headroom: the language model
    // makes its own check against the same memory when it starts.
    let size = std::fs::metadata(&model).map(|m| m.len()).unwrap_or(0);
    let headroom = settings.modeld.memory_headroom_mb.saturating_mul(1 << 20);
    if let Some(memory) = machine.memory {
        if memory < size.saturating_add(headroom) {
            return Err(Refusal::Misconfigured(format!(
                "this machine has {} of memory, and the decision model needs {} plus {} \
                 for everything else ([modeld] memory_headroom_mb)",
                human_size(memory),
                human_size(size),
                human_size(headroom),
            )));
        }
    }

    Ok(DecisionPlan {
        server,
        model,
        pinned,
        socket,
        context: decisions.context,
        threads: crate::plan::threads(decisions.threads, machine),
    })
}

impl DecisionPlan {
    pub fn argv(&self) -> Vec<String> {
        let context = self.context.to_string();
        let mut argv = vec![
            self.server.display().to_string(),
            "--model".into(),
            self.model.display().to_string(),
            // A unix socket, which is all it ever listens on.
            "--host".into(),
            self.socket.display().to_string(),
            "--ctx-size".into(),
            context.clone(),
            // Laya reads a whole request in one batch, and llama.cpp refuses
            // one longer than the batch: the batch is the context.
            "--batch-size".into(),
            context.clone(),
            "--ubatch-size".into(),
            context,
            "--parallel".into(),
            "1".into(),
            "--no-webui".into(),
            // A prompt holds the line someone typed.
            "--no-slots".into(),
            "--alias".into(),
            "decisions".into(),
            // On the CPU always: a 0.4 GB classifier that reads one batch
            // gains little from a GPU, and the GPU is given to the language
            // model alone (gpu.rs).
            "--device".into(),
            "none".into(),
        ];
        if self.threads > 0 {
            argv.push("--threads".into());
            argv.push(self.threads.to_string());
        }
        argv
    }

    pub fn command_line(&self) -> String {
        self.argv().join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_core::config::Config;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("omnia-decisions-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("models")).unwrap();
            Scratch(dir)
        }

        fn settings(&self) -> Settings {
            let server = self.0.join("llama-server");
            std::fs::write(&server, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut settings = Config::builtin().settings;
            settings.modeld.server = server.display().to_string();
            settings
        }

        fn machine(&self, memory: u64) -> Machine {
            Machine {
                models_dir: self.0.join("models"),
                memory: Some(memory),
                gpu: crate::gpu::View {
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

    const PLENTY: u64 = 64 << 30;

    #[test]
    fn nothing_fetched_says_how_to_fetch_it() {
        let scratch = Scratch::new("fresh");
        let refusal = resolve(&scratch.settings(), &scratch.machine(PLENTY)).unwrap_err();
        assert!(matches!(refusal, Refusal::NotFetched { tier: None, .. }));
        assert!(
            refusal
                .to_string()
                .contains("sudo omnia-modeld fetch decisions"),
            "{refusal}"
        );
    }

    #[test]
    fn the_pin_is_served_on_its_own_socket_in_one_batch() {
        let scratch = Scratch::new("fetched");
        let settings = scratch.settings();
        let pin = &omnia_model::DECISIONS;
        std::fs::write(scratch.0.join("models").join(pin.file), b"gguf").unwrap();
        let plan = resolve(&settings, &scratch.machine(PLENTY)).unwrap();
        assert_eq!(plan.pinned, Some(pin));
        let argv = plan.argv();
        let after = |flag: &str| argv[argv.iter().position(|a| a == flag).unwrap() + 1].clone();
        assert_eq!(after("--host"), "/run/omnia-decisions/decisions.sock");
        assert!(!argv.contains(&"--port".to_string()));
        assert_eq!(after("--ubatch-size"), after("--ctx-size"));
        assert_eq!(after("--batch-size"), after("--ctx-size"));
        assert_eq!(after("--alias"), "decisions");
        assert!(argv.contains(&"--no-slots".to_string()));
        assert_eq!(after("--device"), "none");
    }

    #[test]
    fn a_socket_that_is_not_a_socket_is_refused() {
        let scratch = Scratch::new("socket");
        for socket in [
            "decisions.sock",
            "/run/omnia-decisions/decisions",
            "127.0.0.1",
        ] {
            let mut settings = scratch.settings();
            settings.decisions.socket = socket.into();
            let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
            assert!(refusal.to_string().contains(".sock"), "{socket}: {refusal}");
        }
        let mut settings = scratch.settings();
        settings.decisions.socket = format!("/run/{}/decisions.sock", "d".repeat(100));
        let refusal = resolve(&settings, &scratch.machine(PLENTY)).unwrap_err();
        assert!(refusal.to_string().contains("107"), "{refusal}");
    }

    #[test]
    fn a_named_file_is_served_unpinned_and_memory_is_checked() {
        let scratch = Scratch::new("named");
        let mut settings = scratch.settings();
        let model = scratch.0.join("tinylaya.gguf");
        std::fs::write(&model, vec![0u8; 4096]).unwrap();
        settings.decisions.model_file = model.display().to_string();
        settings.decisions.threads = 2;
        let plan = resolve(&settings, &scratch.machine(PLENTY)).unwrap();
        assert_eq!(plan.pinned, None);
        assert!(plan.command_line().contains("--threads 2"));
        assert!(resolve(&settings, &scratch.machine(512 << 20)).is_err());

        settings.decisions.model_file = Path::new("/nonexistent.gguf").display().to_string();
        assert!(matches!(
            resolve(&settings, &scratch.machine(PLENTY)),
            Err(Refusal::Misconfigured(_))
        ));
    }
}
