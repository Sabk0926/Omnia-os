//! First-boot setup for a GPU: its driver, llama.cpp's Vulkan backend, the
//! server's access to it, and a model sized to it.
//!
//! `omnia-modeld setup` calls [`run`] after Laya and before Gemma. With no GPU
//! that can compute, it does nothing and Gemma is sized to memory as before.
//! With one:
//!
//! 1. AMD: Mesa's Vulkan driver (`mesa-vulkan-drivers`). NVIDIA: NVIDIA's
//!    own driver, chosen by `ubuntu-drivers install`, which picks the series
//!    the card needs and Ubuntu's prebuilt, signed kernel modules, so Secure
//!    Boot keeps working. It is proprietary; Omnia installs it because a
//!    GPU that cannot compute is no use to the model.
//! 2. `omnia-llama-vulkan`: the image's copy of this build's, in
//!    /var/cache/omnia/packages, or Omnia's repository's where there is none.
//!    Its kernel modules come for Ubuntu's newest kernel, which it brings
//!    in; that kernel's headers and tools come with it ([`companions`]), or
//!    the next boot runs a kernel Omnia's own module was never built for and
//!    the guard has no bpftool to load with.
//! 3. NVIDIA's kernel module is loaded only from the next boot, so here setup
//!    stops, says to restart, and does the rest on that boot. It never
//!    restarts a machine itself: someone may be using it.
//! 4. `omnia-modeld gpu on`, which gives the server that GPU's device files.
//! 5. The tier, from the GPU's memory as Vulkan reports it, and the
//!    machine's: see [`tier_for`].
//!
//! Intel's GPUs are left alone for now. An integrated one shares the
//! machine's memory and has not been measured against the CPU beside it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use omnia_core::config::Settings;
use omnia_model::Tier;

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
/// An AMD GPU with less memory of its own than this is an APU's carve-out,
/// not a GPU to put a model on.
const AMD_MIN_VRAM: u64 = 2 * GIB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
}

impl Vendor {
    fn name(self) -> &'static str {
        match self {
            Vendor::Nvidia => "NVIDIA",
            Vendor::Amd => "AMD",
        }
    }
}

/// A GPU on the PCI bus that can hold a model.
#[derive(Debug, Clone, PartialEq)]
pub struct PciGpu {
    pub vendor: Vendor,
    /// "0000:01:00.0"
    pub slot: String,
    /// The kernel driver bound to it now: "nvidia", "nouveau", "amdgpu".
    pub driver: Option<String>,
    /// Its own memory, where the kernel says (amdgpu does; NVIDIA's driver
    /// does not, and Vulkan is asked instead).
    pub vram: Option<u64>,
}

/// The GPUs under `sys` (/sys) worth setting up: NVIDIA's, and AMD's with
/// memory of their own. Display adapters of virtual machines, Intel's and
/// anything else are not.
pub fn gpus(sys: &Path) -> Vec<PciGpu> {
    let Ok(entries) = std::fs::read_dir(sys.join("bus/pci/devices")) else {
        return Vec::new();
    };
    let mut found: Vec<PciGpu> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let dir = e.path();
            let read = |name: &str| {
                std::fs::read_to_string(dir.join(name))
                    .map(|s| s.trim().to_lowercase())
                    .unwrap_or_default()
            };
            // 0x0300 VGA, 0x0302 3D controller (a GPU with no display), 0x0380.
            let class = read("class");
            if !(class.starts_with("0x0300")
                || class.starts_with("0x0302")
                || class.starts_with("0x0380"))
            {
                return None;
            }
            let (vendor, vram) = match read("vendor").as_str() {
                "0x10de" => (Vendor::Nvidia, None),
                "0x1002" => {
                    let vram: u64 = read("mem_info_vram_total").parse().unwrap_or(0);
                    if vram < AMD_MIN_VRAM {
                        return None;
                    }
                    (Vendor::Amd, Some(vram))
                }
                _ => return None,
            };
            let driver = std::fs::read_link(dir.join("driver"))
                .ok()
                .and_then(|link| link.file_name().map(|n| n.to_string_lossy().into_owned()));
            Some(PciGpu {
                vendor,
                slot: e.file_name().to_string_lossy().into_owned(),
                driver,
                vram,
            })
        })
        .collect();
    found.sort_by(|a, b| a.slot.cmp(&b.slot));
    found
}

/// Which Gemma a machine gets, from its GPU's memory and its own, in bytes.
///
/// * 16 GB of GPU memory: the 26B (xlarge), all of it on the GPU.
/// * 8 GB: the 12B (large), all or most of it on the GPU.
/// * Less, beside 32 GB of memory: the 26B anyway, its experts in memory and
///   the rest on the GPU, which llama.cpp's `--fit` arranges; with only about
///   4B of it working per token, that is still quick.
/// * Otherwise the tier memory alone would give, partly on the GPU.
///
/// The thresholds sit a little under the sizes cards are sold by, which is
/// what they report: a 16 GB card shows about 16 300 MiB, an 8 GB one 8 100.
pub fn tier_for(vram: u64, memory: Option<u64>) -> Option<Tier> {
    let memory_tier = crate::setup::tier_for(memory);
    if vram >= 15 * GIB + 512 * MIB {
        return Some(Tier::XLarge);
    }
    if vram >= 7 * GIB + 512 * MIB {
        return Some(Tier::Large);
    }
    match memory {
        Some(m) if m >= 31 * GIB => Some(Tier::XLarge),
        _ => memory_tier,
    }
}

/// The one GPU setup gives the server: NVIDIA's if there is one (a machine
/// with both has an AMD APU beside it), else the AMD GPU with the most memory.
pub fn choose(found: &[PciGpu]) -> Option<&PciGpu> {
    found
        .iter()
        .find(|g| g.vendor == Vendor::Nvidia)
        .or_else(|| found.iter().max_by_key(|g| g.vram.unwrap_or(0)))
}

/// That GPU's device files: its DRM render node, from sysfs, and for NVIDIA
/// the driver's control files and the card's own, whose number NVIDIA's
/// driver gives under /proc. Not another GPU's, so an integrated one beside
/// it is never handed to the server.
pub fn files_of(gpu: &PciGpu, sys: &Path, proc_: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let dev = |name: &str| PathBuf::from("/dev").join(name);
    if let Ok(entries) = std::fs::read_dir(sys.join("bus/pci/devices").join(&gpu.slot).join("drm"))
    {
        let mut render: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("renderD"))
            .collect();
        render.sort();
        files.extend(render.iter().map(|n| dev(&format!("dri/{n}"))));
    }
    if gpu.vendor == Vendor::Nvidia {
        let information = proc_
            .join("driver/nvidia/gpus")
            .join(&gpu.slot)
            .join("information");
        let minor = std::fs::read_to_string(information).ok().and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix("Device Minor:"))
                .and_then(|n| n.trim().parse::<u32>().ok())
        });
        if let Some(minor) = minor {
            files.push(dev("nvidiactl"));
            files.push(dev("nvidia-modeset"));
            files.push(dev(&format!("nvidia{minor}")));
        }
    }
    files
}

/// The most memory a Vulkan GPU named with `vendor` has, in bytes, from
/// `llama-server --list-devices`: "Vulkan0: NAME (24463 MiB, 23110 MiB free)".
pub fn vram(listing: &[String], vendor: &str) -> Option<u64> {
    listing
        .iter()
        .filter(|line| line.contains(vendor))
        .filter_map(|line| {
            let open = line.rfind('(')?;
            let mib = line[open + 1..].split_whitespace().next()?;
            mib.parse::<u64>().ok().map(|m| m * MIB)
        })
        .max()
}

/// What the GPU step came to.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// No GPU to set up: size Gemma to memory, as before.
    NoGpu,
    /// The GPU is the server's, and this is the tier for it.
    Ready(Option<Tier>),
    /// NVIDIA's driver is installed and loads from the next boot.
    RestartFirst,
    /// Something failed that trying later may fix (the network, apt).
    TryLater(String),
}

/// The GPU step of first-boot setup. `say` records what it is doing.
pub fn run(settings: &Settings, say: &dyn Fn(&str)) -> Outcome {
    let found = gpus(Path::new("/sys"));
    let Some(gpu) = choose(&found) else {
        return Outcome::NoGpu;
    };
    let nvidia = gpu.vendor == Vendor::Nvidia;
    say(&format!(
        "setting up the {} GPU at {}",
        gpu.vendor.name(),
        gpu.slot
    ));

    let backend = backend_package();
    let mut packages = vec![backend.as_str()];
    if !nvidia {
        packages.push("mesa-vulkan-drivers");
    }
    if let Err(e) = apt_install(&packages) {
        return Outcome::TryLater(format!("could not install the GPU's packages: {e}"));
    }
    if nvidia && !nvidia_installed() {
        say("installing NVIDIA's driver for the GPU");
        if let Err(e) = apt_install(&["ubuntu-drivers-common"]).and_then(|()| ubuntu_drivers()) {
            return Outcome::TryLater(format!("could not install NVIDIA's driver: {e}"));
        }
    }
    if nvidia {
        // Also when the driver was there already: a setup that stopped after
        // it, on an earlier boot, may have left the new kernel without them.
        let wanted = companions(&package_installed);
        if !wanted.is_empty() {
            if let Err(e) = apt_install(&wanted) {
                return Outcome::TryLater(format!(
                    "could not install the new kernel's headers and tools: {e}"
                ));
            }
        }
    }
    if nvidia && !nvidia_loaded() {
        return Outcome::RestartFirst;
    }

    let mut files = files_of(gpu, Path::new("/sys"), Path::new("/proc"));
    files.retain(|f| f.exists());
    if files.is_empty() {
        println!(
            "omnia-modeld: the GPU at {} has no device files to give the server",
            gpu.slot
        );
        return Outcome::Ready(crate::setup::tier_for(crate::plan::total_memory()));
    }
    let names: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let code = crate::gpucmd::on(settings, &names);
    if code != 0 {
        // The server keeps the CPU; the model is still worth having.
        println!("omnia-modeld: the GPU could not be given to the server (exit {code})");
        return Outcome::Ready(crate::setup::tier_for(crate::plan::total_memory()));
    }
    let server = PathBuf::from(&settings.modeld.server);
    let listing = crate::gpucmd::vulkan_devices(&server);
    let found_vram = match gpu.vendor {
        Vendor::Amd => gpu.vram,
        Vendor::Nvidia => vram(&listing, "NVIDIA"),
    };
    let Some(vram) = found_vram else {
        println!(
            "omnia-modeld: Vulkan found no GPU; is its driver working? \
             The model is sized to memory."
        );
        return Outcome::Ready(crate::setup::tier_for(crate::plan::total_memory()));
    };
    println!(
        "The {} GPU has {} of memory of its own",
        gpu.vendor.name(),
        crate::plan::human_size(vram)
    );
    Outcome::Ready(tier_for(vram, crate::plan::total_memory()))
}

/// omnia-llama-vulkan as apt is to be given it: the image's copy for the
/// omnia-llama installed here, whose version it must match, or its name.
fn backend_package() -> String {
    let version = Command::new("dpkg-query")
        .args(["-W", "-f", "${Version}", "omnia-llama"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    cached_backend(Path::new(PACKAGES), &version)
        .map(|deb| deb.display().to_string())
        .unwrap_or_else(|| "omnia-llama-vulkan".into())
}

/// Where Omnia keeps its packages' files (omni update's CACHE).
const PACKAGES: &str = "/var/cache/omnia/packages";

fn cached_backend(dir: &Path, version: &str) -> Option<PathBuf> {
    if version.is_empty() {
        return None;
    }
    let prefix = format!("omnia-llama-vulkan_{version}_");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".deb"))
        })
}

/// The headers and tools that go with the kernel the machine boots.
///
/// NVIDIA's driver comes from Ubuntu as modules prebuilt for the newest
/// kernel, and depends on that kernel's image metapackage, so installing it
/// moves the machine to a newer kernel. The headers and tools metapackages
/// stay behind: the next boot then has no headers to build omnia-kmod for
/// (no /dev/omnia), and no bpftool for the guard. Installing the matching
/// metapackages brings both up to the same kernel, and DKMS builds the
/// module as the headers go in. Only for the image flavour this machine has.
pub fn companions(installed: &dyn Fn(&str) -> bool) -> Vec<&'static str> {
    const FLAVOURS: [(&str, [&str; 2]); 2] = [
        (
            "linux-image-generic-hwe-24.04",
            [
                "linux-headers-generic-hwe-24.04",
                "linux-tools-generic-hwe-24.04",
            ],
        ),
        (
            "linux-image-generic",
            ["linux-headers-generic", "linux-tools-generic"],
        ),
    ];
    FLAVOURS
        .iter()
        .find(|(image, _)| installed(image))
        .map(|(_, with)| with.to_vec())
        .unwrap_or_default()
}

/// A package is installed (dpkg says "install ok installed").
fn package_installed(name: &str) -> bool {
    Command::new("dpkg-query")
        .args(["-W", "-f", "${Status}", name])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "install ok installed")
}

/// NVIDIA's kernel module is installed for the running kernel.
fn nvidia_installed() -> bool {
    Command::new("modinfo")
        .args(["-n", "nvidia"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// ...and loaded, which it is only from the boot after it was installed.
fn nvidia_loaded() -> bool {
    Path::new("/sys/module/nvidia").is_dir()
}

fn apt_install(packages: &[&str]) -> Result<(), String> {
    run_quietly(Command::new("apt-get").args(["update", "-q"]))?;
    run_quietly(
        Command::new("apt-get")
            .args(["install", "-y", "-q", "--no-install-recommends"])
            .args(packages)
            .env("DEBIAN_FRONTEND", "noninteractive"),
    )
}

fn ubuntu_drivers() -> Result<(), String> {
    run_quietly(
        Command::new("ubuntu-drivers")
            .arg("install")
            .env("DEBIAN_FRONTEND", "noninteractive"),
    )
}

fn run_quietly(command: &mut Command) -> Result<(), String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    let last = err
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    Err(format!("{} ({})", output.status, last.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_kernel_gets_headers_and_tools_of_its_flavour() {
        let hwe = |p: &str| p == "linux-image-generic-hwe-24.04" || p == "linux-image-generic";
        assert_eq!(
            companions(&hwe),
            [
                "linux-headers-generic-hwe-24.04",
                "linux-tools-generic-hwe-24.04"
            ]
        );
        let ga = |p: &str| p == "linux-image-generic";
        assert_eq!(
            companions(&ga),
            ["linux-headers-generic", "linux-tools-generic"]
        );
        assert!(companions(&|_: &str| false).is_empty());
    }

    struct Sys(PathBuf);

    impl Sys {
        fn new(name: &str) -> Sys {
            let dir =
                std::env::temp_dir().join(format!("omnia-gpusetup-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("bus/pci/devices")).unwrap();
            std::fs::create_dir_all(dir.join("drivers")).unwrap();
            Sys(dir)
        }
        fn device(&self, slot: &str, class: &str, vendor: &str, driver: Option<&str>) -> PathBuf {
            let dir = self.0.join("bus/pci/devices").join(slot);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("class"), format!("{class}\n")).unwrap();
            std::fs::write(dir.join("vendor"), format!("{vendor}\n")).unwrap();
            if let Some(driver) = driver {
                let target = self.0.join("drivers").join(driver);
                std::fs::create_dir_all(&target).unwrap();
                std::os::unix::fs::symlink(&target, dir.join("driver")).unwrap();
            }
            dir
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn nvidia_and_amd_gpus_count_and_the_rest_do_not() {
        let sys = Sys::new("pci");
        sys.device("0000:00:02.0", "0x030000", "0x8086", Some("i915"));
        sys.device("0000:00:01.0", "0x030000", "0x1234", Some("bochs-drm"));
        sys.device("0000:00:1f.3", "0x040300", "0x10de", None);
        sys.device("0000:01:00.0", "0x030200", "0x10de", Some("nouveau"));
        let apu = sys.device("0000:05:00.0", "0x030000", "0x1002", Some("amdgpu"));
        std::fs::write(apu.join("mem_info_vram_total"), "536870912\n").unwrap();
        let card = sys.device("0000:03:00.0", "0x030000", "0x1002", Some("amdgpu"));
        std::fs::write(card.join("mem_info_vram_total"), "17163091968\n").unwrap();

        let found = gpus(&sys.0);
        assert_eq!(
            found,
            [
                PciGpu {
                    vendor: Vendor::Nvidia,
                    slot: "0000:01:00.0".into(),
                    driver: Some("nouveau".into()),
                    vram: None,
                },
                PciGpu {
                    vendor: Vendor::Amd,
                    slot: "0000:03:00.0".into(),
                    driver: Some("amdgpu".into()),
                    vram: Some(17_163_091_968),
                },
            ]
        );
        assert!(gpus(&sys.0.join("nothing")).is_empty());
        assert_eq!(choose(&found).unwrap().vendor, Vendor::Nvidia);
        assert_eq!(choose(&found[1..]).unwrap().slot, "0000:03:00.0");
        assert!(choose(&[]).is_none());
    }

    #[test]
    fn only_the_chosen_gpus_files_are_given() {
        let sys = Sys::new("files");
        let igpu = sys.device("0000:00:02.0", "0x030000", "0x8086", Some("i915"));
        std::fs::create_dir_all(igpu.join("drm/renderD128")).unwrap();
        std::fs::create_dir_all(igpu.join("drm/card0")).unwrap();
        let card = sys.device("0000:01:00.0", "0x030000", "0x10de", Some("nvidia"));
        std::fs::create_dir_all(card.join("drm/renderD129")).unwrap();
        std::fs::create_dir_all(card.join("drm/card1")).unwrap();
        let proc_ = sys.0.join("proc");
        let info = proc_.join("driver/nvidia/gpus/0000:01:00.0");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("information"),
            "Model: \t\t NVIDIA GeForce RTX 5090 Laptop GPU\nDevice Minor: \t 0\n",
        )
        .unwrap();
        let gpu = &gpus(&sys.0)[0];
        let files: Vec<String> = files_of(gpu, &sys.0, &proc_)
            .iter()
            .map(|f| f.display().to_string())
            .collect();
        assert_eq!(
            files,
            [
                "/dev/dri/renderD129",
                "/dev/nvidiactl",
                "/dev/nvidia-modeset",
                "/dev/nvidia0"
            ]
        );
        // Before NVIDIA's driver loads, only the render node (nouveau's).
        assert_eq!(files_of(gpu, &sys.0, &sys.0.join("none")).len(), 1);
    }

    #[test]
    fn a_virtual_machine_has_no_gpu_to_set_up() {
        let sys = Sys::new("vm");
        sys.device("0000:00:02.0", "0x030000", "0x1234", Some("bochs-drm"));
        sys.device("0000:00:03.0", "0x030000", "0x1af4", Some("virtio-pci"));
        assert!(gpus(&sys.0).is_empty());
    }

    #[test]
    fn the_tier_follows_the_gpus_memory_then_the_machines() {
        let gib = |n: u64| n * GIB;
        let mib = |n: u64| n * MIB;
        // An RTX 5090 laptop GPU, 24 GB, and 64 GB beside it.
        assert_eq!(tier_for(mib(24_463), Some(gib(62))), Some(Tier::XLarge));
        // A 16 GB card.
        assert_eq!(tier_for(mib(16_303), Some(gib(31))), Some(Tier::XLarge));
        // 8 and 12 GB cards.
        assert_eq!(tier_for(mib(8_188), Some(gib(15))), Some(Tier::Large));
        assert_eq!(tier_for(mib(12_282), Some(gib(62))), Some(Tier::Large));
        // An RTX PRO 1000, 6 GB, beside 64 GB: the 26B, experts in memory.
        assert_eq!(tier_for(mib(6_141), Some(gib(62))), Some(Tier::XLarge));
        // 4 GB beside 16 GB: what memory alone gives.
        assert_eq!(tier_for(mib(4_096), Some(mib(15_600))), Some(Tier::Desktop));
        assert_eq!(tier_for(mib(4_096), Some(gib(7))), Some(Tier::Orchestrator));
    }

    #[test]
    fn the_backend_is_the_images_copy_for_the_installed_version() {
        let sys = Sys::new("cache");
        let dir = sys.0.join("packages");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("omnia-llama-vulkan_0.6.0_amd64.deb"), b"").unwrap();
        std::fs::write(dir.join("omnia-llama_0.6.0_amd64.deb"), b"").unwrap();
        assert_eq!(
            cached_backend(&dir, "0.6.0"),
            Some(dir.join("omnia-llama-vulkan_0.6.0_amd64.deb"))
        );
        assert_eq!(cached_backend(&dir, "0.6.0+update1"), None);
        assert_eq!(cached_backend(&dir, ""), None);
    }

    #[test]
    fn vulkans_listing_gives_the_largest_gpus_memory() {
        let listing = [
            "Vulkan0: NVIDIA GeForce RTX 5090 Laptop GPU (24463 MiB, 23110 MiB free)".to_string(),
            "Vulkan1: AMD Radeon 890M (RADV STRIX1) (8192 MiB, 8000 MiB free)".to_string(),
        ];
        assert_eq!(vram(&listing, "NVIDIA"), Some(24_463 * MIB));
        assert_eq!(vram(&listing, "AMD"), Some(8_192 * MIB));
        assert_eq!(vram(&[], "NVIDIA"), None);
        assert_eq!(vram(&["Vulkan0: NVIDIA odd".to_string()], "NVIDIA"), None);
    }
}
