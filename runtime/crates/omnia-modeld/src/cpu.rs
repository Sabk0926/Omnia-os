//! How many CPU threads the model's matrix work should use.
//!
//! llama.cpp counts these itself when given no `--threads`, and gets hybrid
//! Intel CPUs without hyperthreading wrong: it counts the performance cores
//! by stepping over every other CPU, taking the one beside each as its
//! hyperthread. Arrow Lake and Lunar Lake have no hyperthreads, so a Core
//! Ultra 9 275HX (8 P-cores, CPUs 0-7, then 16 E-cores) got 4 threads of its
//! 8. Omnia counts instead, from what Linux says about the cores:
//!
//! * on a hybrid Intel CPU, only its performance cores (`/sys/devices/cpu_core/cpus`):
//!   efficiency cores slow down threads that work in lockstep, as llama.cpp's do;
//! * one thread per physical core: a hyperthread's twin shares the core's
//!   arithmetic units, so it adds nothing to matrix work;
//! * at most as many as this process may run on (its affinity and cgroup).

use std::collections::BTreeSet;
use std::path::Path;

/// The threads for matrix work on the machine whose sysfs is at `sys`, or
/// `None` when the cores cannot be read, which leaves it to llama.cpp.
pub fn math_cores(sys: &Path) -> Option<u32> {
    let online = read_list(&sys.join("devices/system/cpu/online"))?;
    let candidates: BTreeSet<u32> = match read_list(&sys.join("devices/cpu_core/cpus")) {
        Some(performance) => online.intersection(&performance).copied().collect(),
        None => online,
    };
    let mut cores = BTreeSet::new();
    for cpu in &candidates {
        let siblings = sys.join(format!(
            "devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
        ));
        // A core is named by the lowest CPU it holds; without the file, each
        // CPU counts as its own core.
        let first = read_list(&siblings)
            .and_then(|s| s.iter().next().copied())
            .unwrap_or(*cpu);
        cores.insert(first);
    }
    let n = u32::try_from(cores.len()).ok().filter(|&n| n > 0)?;
    let allowed = std::thread::available_parallelism()
        .ok()
        .and_then(|n| u32::try_from(n.get()).ok())
        .unwrap_or(n);
    Some(n.min(allowed))
}

/// A sysfs CPU list such as `0-7,16,18-19`.
fn read_list(path: &Path) -> Option<BTreeSet<u32>> {
    parse_list(std::fs::read_to_string(path).ok()?.trim())
}

fn parse_list(text: &str) -> Option<BTreeSet<u32>> {
    let mut out = BTreeSet::new();
    for part in text.split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
                if b < a || b - a > 4096 {
                    return None;
                }
                out.extend(a..=b);
            }
            None => {
                out.insert(part.parse().ok()?);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A sysfs with `cpus` CPUs online, `siblings` giving each CPU's core
    /// (the CPUs that share it), and the performance cores if hybrid.
    fn sys(
        name: &str,
        cpus: u32,
        siblings: &dyn Fn(u32) -> String,
        p_cores: Option<&str>,
    ) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omnia-cpu-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cpu = dir.join("devices/system/cpu");
        std::fs::create_dir_all(&cpu).unwrap();
        std::fs::write(cpu.join("online"), format!("0-{}\n", cpus - 1)).unwrap();
        for n in 0..cpus {
            let topo = cpu.join(format!("cpu{n}/topology"));
            std::fs::create_dir_all(&topo).unwrap();
            std::fs::write(topo.join("thread_siblings_list"), siblings(n) + "\n").unwrap();
        }
        if let Some(p) = p_cores {
            std::fs::create_dir_all(dir.join("devices/cpu_core")).unwrap();
            std::fs::write(dir.join("devices/cpu_core/cpus"), format!("{p}\n")).unwrap();
        }
        dir
    }

    fn expect(dir: &Path, n: u32) {
        let allowed = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(n);
        assert_eq!(math_cores(dir), Some(n.min(allowed)));
    }

    #[test]
    fn arrow_lake_counts_its_eight_performance_cores() {
        // Core Ultra 9 275HX: 8 P-cores (0-7) and 16 E-cores, no hyperthreads.
        // llama.cpp's own count stepped over every other CPU and found 4.
        let dir = sys("arrow", 24, &|n| n.to_string(), Some("0-7"));
        expect(&dir, 8);
    }

    #[test]
    fn raptor_lake_counts_performance_cores_not_their_hyperthreads() {
        // 8 P-cores with hyperthreads (0-15, in pairs), then 16 E-cores.
        let dir = sys(
            "raptor",
            32,
            &|n| {
                if n < 16 {
                    format!("{}-{}", n & !1, (n & !1) + 1)
                } else {
                    n.to_string()
                }
            },
            Some("0-15"),
        );
        expect(&dir, 8);
    }

    #[test]
    fn a_plain_cpu_with_smt_counts_physical_cores() {
        // 8 cores, 16 threads, siblings numbered n and n+8 as AMD does.
        let dir = sys("smt", 16, &|n| format!("{},{}", n % 8, n % 8 + 8), None);
        expect(&dir, 8);
    }

    #[test]
    fn a_plain_cpu_without_smt_counts_every_cpu() {
        let dir = sys("plain", 4, &|n| n.to_string(), None);
        expect(&dir, 4);
    }

    #[test]
    fn unreadable_cores_leave_it_to_llama_cpp() {
        let dir = std::env::temp_dir().join(format!("omnia-cpu-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(math_cores(&dir), None);
    }

    #[test]
    fn cpu_lists_parse() {
        assert_eq!(parse_list("0-3,8,10-11").unwrap().len(), 7);
        assert!(parse_list("").is_none());
        assert!(parse_list("3-1").is_none());
        assert!(parse_list("x").is_none());
    }
}
