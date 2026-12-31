//! The GPU: whether the model server may use one, and which.
//!
//! The server's sandbox hides every device (`PrivateDevices=yes` in
//! omnia-modeld.service). A GPU is used only when three things are true:
//!
//! * `[modeld] gpu` is `auto`, not `off`;
//! * llama.cpp's Vulkan backend is installed beside the server
//!   (`libggml-vulkan.so`, from the omnia-llama-vulkan package);
//! * an admin has given the service the GPU with `omnia-modeld gpu on`, which
//!   writes a systemd drop-in naming that GPU's device files and no others.
//!
//! The drop-in is the whole of the exception, in one file an admin can read:
//! each device file is bound into the service's private /dev, and the device
//! cgroup lets it open those and nothing else. Every other part of the
//! sandbox stays as it was. `omnia-modeld gpu off` removes the file.
//!
//! `gpu on` restarts the server, and if it does not come back, takes the
//! drop-in away again and says so. A server that was given a GPU but cannot
//! load the model on it is started again on the CPU (see `serve.rs`), so a
//! driver problem costs speed, not the model.

use std::path::{Path, PathBuf};

use omnia_core::config::ModeldConfig;

/// The drop-in `gpu on` writes. systemd reads drop-ins here for the unit.
pub const DROP_IN: &str = "/etc/systemd/system/omnia-modeld.service.d/50-omnia-gpu.conf";
/// llama.cpp's Vulkan backend, found beside llama-server.
pub const BACKEND: &str = "libggml-vulkan.so";
/// Where compiled GPU shaders are kept, so a restart does not compile them
/// again. The unit's CacheDirectory.
const SHADER_CACHE: &str = "/var/cache/omnia-modeld";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Setting {
    Auto,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Layers {
    /// As many as the GPU's memory holds; llama.cpp's `--fit` decides.
    Auto,
    All,
    Count(u32),
}

/// `[modeld] gpu`, `gpu_layers` and `gpu_headroom_mb`, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub setting: Setting,
    pub layers: Layers,
    pub headroom_mib: u64,
}

impl Settings {
    pub fn from_config(modeld: &ModeldConfig) -> Result<Settings, String> {
        let setting = match modeld.gpu.trim() {
            "auto" => Setting::Auto,
            "off" => Setting::Off,
            other => {
                return Err(format!(
                    "[modeld] gpu is {other:?}; it is \"auto\" or \"off\""
                ))
            }
        };
        let layers = match modeld.gpu_layers.trim() {
            "auto" => Layers::Auto,
            "all" => Layers::All,
            other => match other.parse::<u32>() {
                Ok(n) => Layers::Count(n),
                Err(_) => {
                    return Err(format!(
                        "[modeld] gpu_layers is {other:?}; it is \"auto\", \"all\" or a number"
                    ))
                }
            },
        };
        Ok(Settings {
            setting,
            layers,
            headroom_mib: modeld.gpu_headroom_mb,
        })
    }
}

/// Where the model will run, and why.
#[derive(Debug, Clone, PartialEq)]
pub enum Compute {
    Gpu {
        /// The device files the service was given.
        nodes: Vec<PathBuf>,
        layers: Layers,
        headroom_mib: u64,
    },
    Cpu {
        why: String,
    },
}

impl Compute {
    pub fn is_gpu(&self) -> bool {
        matches!(self, Compute::Gpu { .. })
    }

    /// The flags llama-server gets for it.
    pub fn argv(&self) -> Vec<String> {
        match self {
            // Even with no backend to find one, say so: a Vulkan backend
            // installed later must not start offloading without the sandbox
            // having been opened for it.
            Compute::Cpu { .. } => vec!["--device".into(), "none".into()],
            Compute::Gpu {
                layers,
                headroom_mib,
                ..
            } => {
                let mut argv = Vec::new();
                match layers {
                    // llama.cpp's default: --fit places as many as fit.
                    Layers::Auto => {}
                    Layers::All => argv.extend(["--n-gpu-layers".into(), "all".into()]),
                    Layers::Count(n) => argv.extend(["--n-gpu-layers".into(), n.to_string()]),
                }
                argv.extend(["--fit-target".into(), headroom_mib.to_string()]);
                // Level 4 is where llama.cpp says which device it uses and
                // how many layers it put there, which is how `serve` knows.
                // It logs the model's metadata, not what it is asked.
                argv.extend(["--log-verbosity".into(), "4".into()]);
                argv
            }
        }
    }

    /// One line for `check` and the logs.
    pub fn describe(&self) -> String {
        match self {
            Compute::Cpu { why } => format!("the CPU: {why}"),
            Compute::Gpu {
                nodes,
                layers,
                headroom_mib,
            } => format!(
                "the GPU, given {}; {}, leaving {headroom_mib} MiB of its memory free",
                join(nodes),
                match layers {
                    Layers::Auto => "as many layers as fit".to_string(),
                    Layers::All => "every layer".to_string(),
                    Layers::Count(n) => format!("{n} layers"),
                },
            ),
        }
    }
}

/// What the machine shows, separated out so the decision can be tested.
#[derive(Debug, Clone)]
pub struct View {
    /// The root of the device tree: /dev.
    pub dev: PathBuf,
    /// The drop-in `gpu on` writes.
    pub drop_in: PathBuf,
}

impl View {
    pub fn this_one() -> View {
        View {
            dev: PathBuf::from("/dev"),
            drop_in: PathBuf::from(DROP_IN),
        }
    }
}

pub fn backend(server: &Path) -> PathBuf {
    server.with_file_name(BACKEND)
}

/// Decide where the model runs. Inside the sandbox only the device files the
/// service was given exist, so the same call answers for the unit and for an
/// admin running `check` by hand.
pub fn decide(settings: &Settings, server: &Path, view: &View) -> Compute {
    if settings.setting == Setting::Off {
        return Compute::Cpu {
            why: "[modeld] gpu is off".into(),
        };
    }
    if !backend(server).is_file() {
        return Compute::Cpu {
            why: "llama.cpp's Vulkan backend is not installed \
                  (sudo apt install omnia-llama-vulkan)"
                .into(),
        };
    }
    let Some(given) = granted(&view.drop_in) else {
        return Compute::Cpu {
            why: "the server has not been given the GPU (sudo omnia-modeld gpu on)".into(),
        };
    };
    let present: Vec<PathBuf> = given
        .iter()
        .filter(|node| rebase(node, &view.dev).exists())
        .cloned()
        .collect();
    if present.is_empty() {
        return Compute::Cpu {
            why: format!(
                "it was given {}, which {} not here now: is the GPU's driver loaded? \
                 (sudo omnia-modeld gpu on, again, once it is)",
                join(&given),
                if given.len() == 1 { "is" } else { "are" }
            ),
        };
    }
    Compute::Gpu {
        nodes: present,
        layers: settings.layers,
        headroom_mib: settings.headroom_mib,
    }
}

/// A device path such as /dev/dri/renderD128, under another root for tests.
fn rebase(node: &Path, dev: &Path) -> PathBuf {
    match node.strip_prefix("/dev") {
        Ok(rest) => dev.join(rest),
        Err(_) => node.to_path_buf(),
    }
}

/// The device files the drop-in gives the service, or `None` without one.
pub fn granted(drop_in: &Path) -> Option<Vec<PathBuf>> {
    let text = std::fs::read_to_string(drop_in).ok()?;
    Some(
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("BindPaths="))
            .flat_map(|paths| paths.split_whitespace())
            .map(|path| PathBuf::from(path.trim_start_matches('-')))
            .collect(),
    )
}

/// The GPU device files on this machine: DRM render nodes, which is what
/// Vulkan opens on AMD, Intel and the open NVIDIA driver, and the device
/// files of NVIDIA's own driver. Not the display nodes (/dev/dri/card*): those
/// drive the screen, and computing needs none of them.
pub fn nodes(dev: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let real = |name: &str| PathBuf::from("/dev").join(name);
    if let Ok(entries) = std::fs::read_dir(dev.join("dri")) {
        let mut render: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.strip_prefix("renderD")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
            .collect();
        render.sort_by_key(|name| name[7..].parse::<u32>().unwrap_or(u32::MAX));
        found.extend(render.iter().map(|name| real(&format!("dri/{name}"))));
    }
    if let Ok(entries) = std::fs::read_dir(dev) {
        let mut cards: Vec<u32> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_prefix("nvidia")
                    .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|n| n.parse().ok())
            })
            .collect();
        cards.sort_unstable();
        if !cards.is_empty() {
            // nvidiactl first: every NVIDIA program opens it before a card.
            for name in ["nvidiactl", "nvidia-modeset"] {
                if dev.join(name).exists() {
                    found.push(real(name));
                }
            }
            found.extend(cards.iter().map(|n| real(&format!("nvidia{n}"))));
        }
    }
    found
}

/// The drop-in for these device files. `groups` are those that may open them
/// ("render", on Ubuntu, for the render nodes), which the service's dynamic
/// user is given as well; NVIDIA's files are open to everyone and need none.
pub fn drop_in(nodes: &[PathBuf], groups: &[String]) -> String {
    let mut text = String::from(
        "# Written by `omnia-modeld gpu on`, and removed by `omnia-modeld gpu off`.\n\
         #\n\
         # omnia-modeld.service hides every device (PrivateDevices=yes). This gives\n\
         # it these GPU device files and nothing else: each is bound into its\n\
         # private /dev, and the device cgroup lets it open only these. The rest of\n\
         # its sandbox is unchanged. The leading - lets it start when one is gone,\n\
         # as when the GPU's driver is not loaded: it then runs on the CPU.\n\
         [Service]\n",
    );
    for node in nodes {
        text.push_str(&format!("BindPaths=-{}\n", node.display()));
        text.push_str(&format!("DeviceAllow={} rw\n", node.display()));
    }
    if !groups.is_empty() {
        text.push_str(&format!("SupplementaryGroups={}\n", groups.join(" ")));
    }
    text.push_str(&format!(
        "# Compiled GPU shaders, kept so a restart does not compile them again.\n\
         CacheDirectory=omnia-modeld\n\
         Environment=MESA_SHADER_CACHE_DIR={SHADER_CACHE}\n\
         Environment=__GL_SHADER_DISK_CACHE_PATH={SHADER_CACHE}\n"
    ));
    text
}

pub fn join(nodes: &[PathBuf]) -> String {
    nodes
        .iter()
        .map(|n| n.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What llama-server said about where it put the model, read from its log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// "Vulkan0 (NVIDIA GeForce RTX 5080)", one per device it used.
    pub devices: Vec<String>,
    /// Layers on the GPU, of all the model's layers.
    pub offloaded: Option<(u32, u32)>,
}

impl Report {
    /// Take in one line of llama-server's log.
    pub fn read(&mut self, line: &str) {
        if let Some(rest) = after(line, "using device ") {
            // "Vulkan0 (llvmpipe (LLVM 20.1.2, 256 bits)) (unknown id) - 15677 MiB free"
            let named = rest.rsplit_once(" - ").map_or(rest, |(name, _)| name);
            let named = without_id(named.trim()).trim().to_string();
            if !named.is_empty() && !self.devices.contains(&named) {
                self.devices.push(named);
            }
        } else if let Some(rest) = after(line, "offloaded ") {
            // "6/6 layers to GPU"
            let Some((done, rest)) = rest.split_once('/') else {
                return;
            };
            let total = rest.split_whitespace().next().unwrap_or("");
            if let (Ok(done), Ok(total)) = (done.trim().parse(), total.parse()) {
                self.offloaded = Some((done, total));
            }
        }
    }

    /// "Vulkan0 (NVIDIA GeForce RTX 5080), 49 of 49 layers"
    pub fn summary(&self) -> String {
        let devices = if self.devices.is_empty() {
            "the GPU".to_string()
        } else {
            self.devices.join(" and ")
        };
        match self.offloaded {
            Some((done, total)) => format!("{devices}, {done} of {total} layers"),
            None => devices,
        }
    }
}

/// Where the model runs, once llama-server has loaded it: what the plan
/// asked for, corrected by what the server said.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    pub on_gpu: bool,
    /// "on Vulkan0 (NVIDIA GeForce RTX 5080), 49 of 49 layers", or
    /// "on the CPU: why".
    pub sentence: String,
}

pub fn running(compute: &Compute, report: &Report) -> Running {
    let cpu = |why: String| Running {
        on_gpu: false,
        sentence: format!("on the CPU: {why}"),
    };
    match compute {
        Compute::Cpu { why } => cpu(why.clone()),
        Compute::Gpu { nodes, .. } if report.devices.is_empty() => cpu(format!(
            "it was given {}, but llama.cpp found no Vulkan GPU there. Is the GPU's Vulkan \
             driver installed? (mesa-vulkan-drivers, or NVIDIA's own driver)",
            join(nodes)
        )),
        Compute::Gpu { headroom_mib, .. }
            if report.offloaded.is_some_and(|(done, _)| done == 0) =>
        {
            cpu(format!(
                "no layer fit in the GPU's memory with {headroom_mib} MiB left free \
                 ([modeld] gpu_headroom_mb)"
            ))
        }
        Compute::Gpu { .. } => Running {
            on_gpu: true,
            sentence: format!("on {}", report.summary()),
        },
    }
}

impl Running {
    /// What `GET /scheduler` says about it.
    pub fn json(&self, compute: &Compute, report: &Report) -> serde_json::Value {
        serde_json::json!({
            "on": if self.on_gpu { "gpu" } else { "cpu" },
            "sentence": self.sentence,
            "given": match compute {
                Compute::Gpu { nodes, .. } => nodes.iter().map(|n| n.display().to_string()).collect(),
                Compute::Cpu { .. } => Vec::new(),
            },
            "devices": report.devices,
            "layers": report.offloaded.map(|(done, total)| serde_json::json!([done, total])),
        })
    }
}

/// "Vulkan0 (name) (id)" without its last group, the id; a name alone, as it
/// is. The groups are matched, because a name can hold parentheses too.
fn without_id(named: &str) -> &str {
    if !named.ends_with(')') {
        return named;
    }
    let mut depth = 0;
    for (at, c) in named.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    let before = &named[..at];
                    return if before.contains('(') { before } else { named };
                }
            }
            _ => {}
        }
    }
    named
}

fn after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.find(marker).map(|at| &line[at + marker.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("omnia-gpu-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("dev/dri")).unwrap();
            std::fs::create_dir_all(dir.join("llama")).unwrap();
            Scratch(dir)
        }
        fn touch(&self, rel: &str) {
            std::fs::write(self.0.join(rel), b"").unwrap();
        }
        fn server(&self) -> PathBuf {
            self.0.join("llama/llama-server")
        }
        fn view(&self) -> View {
            View {
                dev: self.0.join("dev"),
                drop_in: self.0.join("50-omnia-gpu.conf"),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn auto() -> Settings {
        Settings {
            setting: Setting::Auto,
            layers: Layers::Auto,
            headroom_mib: 1024,
        }
    }

    #[test]
    fn render_nodes_and_nvidias_files_are_found_and_display_nodes_are_not() {
        let s = Scratch::new("nodes");
        for f in [
            "dev/dri/card0",
            "dev/dri/card1",
            "dev/dri/renderD129",
            "dev/dri/renderD128",
            "dev/nvidia0",
            "dev/nvidiactl",
            "dev/nvidia-uvm",
            "dev/nvidia-modeset",
            "dev/nvidia10",
            "dev/sda",
        ] {
            s.touch(f);
        }
        let found: Vec<String> = nodes(&s.0.join("dev"))
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(
            found,
            [
                "/dev/dri/renderD128",
                "/dev/dri/renderD129",
                "/dev/nvidiactl",
                "/dev/nvidia-modeset",
                "/dev/nvidia0",
                "/dev/nvidia10",
            ]
        );
    }

    #[test]
    fn nvidias_control_files_alone_are_no_gpu() {
        let s = Scratch::new("ctl");
        s.touch("dev/nvidiactl");
        assert!(nodes(&s.0.join("dev")).is_empty());
    }

    #[test]
    fn the_gpu_is_used_only_when_set_installed_and_given() {
        let s = Scratch::new("decide");
        let view = s.view();
        let why = |c: Compute| match c {
            Compute::Cpu { why } => why,
            other => panic!("{other:?}"),
        };

        let off = Settings {
            setting: Setting::Off,
            ..auto()
        };
        assert!(why(decide(&off, &s.server(), &view)).contains("gpu is off"));
        assert!(why(decide(&auto(), &s.server(), &view)).contains("apt install omnia-llama-vulkan"));

        s.touch("llama/libggml-vulkan.so");
        assert!(why(decide(&auto(), &s.server(), &view)).contains("sudo omnia-modeld gpu on"));

        let given = [PathBuf::from("/dev/dri/renderD128")];
        std::fs::write(&view.drop_in, drop_in(&given, &["render".to_string()])).unwrap();
        assert!(why(decide(&auto(), &s.server(), &view)).contains("is not here now"));

        s.touch("dev/dri/renderD128");
        assert_eq!(
            decide(&auto(), &s.server(), &view),
            Compute::Gpu {
                nodes: given.to_vec(),
                layers: Layers::Auto,
                headroom_mib: 1024
            }
        );
        assert!(why(decide(&off, &s.server(), &view)).contains("gpu is off"));
    }

    #[test]
    fn the_drop_in_names_each_file_and_reads_back_the_same() {
        let given = [
            PathBuf::from("/dev/nvidiactl"),
            PathBuf::from("/dev/nvidia0"),
        ];
        let text = drop_in(&given, &[]);
        assert!(text.contains("BindPaths=-/dev/nvidia0\nDeviceAllow=/dev/nvidia0 rw\n"));
        assert!(!text.contains("SupplementaryGroups"));
        assert!(!text.contains("PrivateDevices=no"), "the sandbox stays");
        let s = Scratch::new("dropin");
        std::fs::write(s.0.join("d.conf"), &text).unwrap();
        assert_eq!(granted(&s.0.join("d.conf")).unwrap(), given);
        assert!(granted(&s.0.join("none.conf")).is_none());
        assert!(
            drop_in(&given[..1], &["render".to_string()]).contains("SupplementaryGroups=render\n")
        );
    }

    #[test]
    fn the_cpu_says_none_and_the_gpu_says_how_much_to_leave() {
        assert_eq!(
            Compute::Cpu { why: "x".into() }.argv(),
            ["--device", "none"]
        );
        let gpu = |layers| Compute::Gpu {
            nodes: vec![],
            layers,
            headroom_mib: 2048,
        };
        let argv = gpu(Layers::Auto).argv();
        assert!(
            !argv.contains(&"--n-gpu-layers".to_string()),
            "--fit decides"
        );
        assert!(argv.windows(2).any(|w| w == ["--fit-target", "2048"]));
        assert!(argv.windows(2).any(|w| w == ["--log-verbosity", "4"]));
        assert!(gpu(Layers::Count(20))
            .argv()
            .windows(2)
            .any(|w| w == ["--n-gpu-layers", "20"]));
        assert!(gpu(Layers::All)
            .argv()
            .windows(2)
            .any(|w| w == ["--n-gpu-layers", "all"]));
    }

    #[test]
    fn settings_are_checked() {
        let mut modeld = omnia_core::config::Config::builtin().settings.modeld;
        assert_eq!(Settings::from_config(&modeld).unwrap(), auto());
        modeld.gpu_layers = "24".into();
        assert_eq!(
            Settings::from_config(&modeld).unwrap().layers,
            Layers::Count(24)
        );
        modeld.gpu_layers = "most".into();
        assert!(Settings::from_config(&modeld)
            .unwrap_err()
            .contains("gpu_layers"));
        modeld.gpu_layers = "auto".into();
        modeld.gpu = "cuda".into();
        assert!(Settings::from_config(&modeld)
            .unwrap_err()
            .contains("\"auto\" or \"off\""));
    }

    #[test]
    fn the_log_says_which_device_and_how_many_layers() {
        let mut report = Report::default();
        for line in [
            "0.00.030.230 I cmn  common_param:   - Vulkan0 : llvmpipe (LLVM 20.1.2, 256 bits) (16087 MiB, 15686 MiB free)",
            "0.00.046.059 I llama_prepare_model_devices: using device Vulkan0 (llvmpipe (LLVM 20.1.2, 256 bits)) (unknown id) - 15677 MiB free",
            "0.00.046.878 I load_tensors: offloaded 6/6 layers to GPU",
            "0.00.046.879 I load_tensors:      Vulkan0 model buffer size =     0.99 MiB",
        ] {
            report.read(line);
        }
        assert_eq!(
            report.devices,
            ["Vulkan0 (llvmpipe (LLVM 20.1.2, 256 bits))"]
        );
        assert_eq!(report.offloaded, Some((6, 6)));
        assert_eq!(
            report.summary(),
            "Vulkan0 (llvmpipe (LLVM 20.1.2, 256 bits)), 6 of 6 layers"
        );

        let mut report = Report::default();
        report.read("llama_prepare_model_devices: using device Vulkan0 (NVIDIA GeForce RTX 5080) (0000:01:00.0) - 23000 MiB free");
        report.read("load_tensors: offloaded 31/49 layers to GPU");
        assert_eq!(
            report.summary(),
            "Vulkan0 (NVIDIA GeForce RTX 5080), 31 of 49 layers"
        );

        assert_eq!(
            without_id("Vulkan0 (llvmpipe (LLVM 20.1.2, 256 bits))"),
            "Vulkan0 (llvmpipe (LLVM 20.1.2, 256 bits))"
        );
        assert_eq!(without_id("Vulkan1"), "Vulkan1");
    }

    #[test]
    fn what_runs_is_what_the_server_said_not_what_was_asked() {
        let given = Compute::Gpu {
            nodes: vec![PathBuf::from("/dev/dri/renderD128")],
            layers: Layers::Auto,
            headroom_mib: 1024,
        };
        let mut report = Report::default();
        let none = running(&given, &report);
        assert!(!none.on_gpu);
        assert!(
            none.sentence.contains("found no Vulkan GPU"),
            "{}",
            none.sentence
        );

        report.read(
            "using device Vulkan0 (AMD Radeon 780M (RADV PHOENIX)) (0000:c4:00.0) - 8000 MiB free",
        );
        report.read("load_tensors: offloaded 0/36 layers to GPU");
        assert!(running(&given, &report).sentence.contains("no layer fit"));

        report.read("load_tensors: offloaded 36/36 layers to GPU");
        let on = running(&given, &report);
        assert!(on.on_gpu);
        assert_eq!(
            on.sentence,
            "on Vulkan0 (AMD Radeon 780M (RADV PHOENIX)), 36 of 36 layers"
        );
        let json = on.json(&given, &report);
        assert_eq!(json["on"], "gpu");
        assert_eq!(json["layers"], serde_json::json!([36, 36]));
        assert_eq!(json["given"][0], "/dev/dri/renderD128");

        let cpu = Compute::Cpu {
            why: "[modeld] gpu is off".into(),
        };
        assert_eq!(
            running(&cpu, &report).sentence,
            "on the CPU: [modeld] gpu is off"
        );
    }
}
