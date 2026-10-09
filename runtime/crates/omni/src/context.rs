//! What every command needs before it can do anything: config, the parts
//! catalogue, and the record of what this machine already knows.
//!
//! Loaded once per invocation and passed down, so a command cannot
//! accidentally read a different configuration from the one `omni doctor`
//! reported.

use std::path::PathBuf;

use omnia_core::{paths, Config, Error, Result};
use omnia_parts::Catalog;
use omnia_registry::Registry;

pub struct Context {
    pub config: Config,
    pub catalog: Catalog,
    pub registry: Registry,
    /// Parts loaded from disk on top of the compiled-in ones.
    pub installed_parts: usize,
    /// The home of whoever is asking; see [`requester`].
    pub home: Option<String>,
    /// Who a capability built now will run as. `None` is root.
    pub run_as: Option<String>,
}

impl Context {
    pub fn load() -> Result<Context> {
        let config = Config::load(true)?;
        omnia_core::log::init(&config.settings.general.log_level);

        let mut catalog = Catalog::builtin()
            .map_err(|e| Error::config(format!("the built-in parts library is broken: {e}")))?;
        let installed_parts = catalog.load_dir(&paths::parts_dir()).map_err(|e| {
            Error::config(format!(
                "cannot read the parts library at {}: {e}",
                paths::parts_dir().display()
            ))
        })?;

        let registry_dir = paths::registry_dir();
        let mut registry = Registry::open(&registry_dir).map_err(|e| {
            Error::config(format!(
                "cannot read what this machine knows, at {}: {e}",
                registry_dir.display()
            ))
        })?;
        // dpkg, not the registry, knows what is installed. Without this a
        // capability removed with apt is still listed, and asking for it again
        // is answered "already have" and builds nothing.
        for name in registry.forget_uninstalled(package_installed) {
            omnia_core::debug!(
                "registry",
                "'{name}' was built here but its package is not installed; ignoring it"
            );
        }

        let requester = requester();
        Ok(Context {
            config,
            catalog,
            registry,
            installed_parts,
            home: requester.home,
            run_as: (requester.name != "root").then_some(requester.name),
        })
    }

    pub fn build_dir(&self) -> PathBuf {
        paths::build_dir()
    }

    /// The machine facts that go in the cacheable half of the model prompt.
    ///
    /// Everything here must be stable for the life of the machine. A clock, a
    /// pid or an uptime would invalidate the KV cache on every single request,
    /// which on a CPU-only board is the difference between two seconds and a
    /// minute. `Prompt::check_stability` catches the obvious cases; keeping
    /// this function boring is what stops the subtle ones.
    pub fn system_facts(&self) -> String {
        let mut facts = vec![
            format!("Architecture: {}", std::env::consts::ARCH),
            format!("Profile: {}", self.config.settings.general.profile),
        ];
        if let Some(release) = os_release() {
            facts.insert(0, format!("Distribution: {release}"));
        }
        if let Some(home) = &self.home {
            facts.push(format!("The user's home directory is {home}"));
        }
        facts.join("\n")
    }
}

/// Who is asking, and where their home is.
pub struct Requester {
    pub name: String,
    pub home: Option<String>,
}

/// Work out who is asking.
///
/// Under sudo it is the person who ran sudo, not root. Building a capability
/// installs a system package, so it needs root; but `sudo omni ask "back up my
/// photos"` means *their* photos, and the capability should run as them.
///
/// Two details matter. `SUDO_USER` is believed only when we really are root:
/// root can act as anyone anyway, and anyone else could set the variable. And
/// the home comes from the user database, never from `$HOME`, because sudo on
/// Ubuntu sets `$HOME` to root's -- which would quietly turn "my photos" into
/// /root/Pictures.
pub fn requester() -> Requester {
    let euid = effective_uid();
    let sudo_user = std::env::var("SUDO_USER").ok();
    let key = lookup_key(euid, sudo_user.as_deref());
    if let Some(found) = passwd(&key) {
        return found;
    }
    // No user database answer. A development machine without getent, or a
    // SUDO_USER that no longer exists. Fall back to the process's own view,
    // and say so rather than guessing quietly.
    omnia_core::warn!(
        "context",
        "no user database entry for '{key}'; using $USER and $HOME"
    );
    Requester {
        name: std::env::var("USER").unwrap_or_else(|_| euid.to_string()),
        home: std::env::var("HOME").ok(),
    }
}

/// Look up one account by name, home included.
pub fn user(name: &str) -> Option<Requester> {
    passwd(name)
}

/// Is a person plausibly at the other end of stdin and stdout?
///
/// A terminal on both. A pipe, a file or `/dev/null` on either is a script or
/// an agent, and confirmation read from it means nothing.
pub fn interactive() -> bool {
    extern "C" {
        fn isatty(fd: i32) -> i32;
    }
    // SAFETY: isatty takes a descriptor number and touches no memory.
    unsafe { isatty(0) == 1 && isatty(1) == 1 }
}

/// Which user database entry describes the requester.
fn lookup_key(euid: u32, sudo_user: Option<&str>) -> String {
    match sudo_user {
        Some(user) if euid == 0 && !user.is_empty() && user != "root" => user.to_string(),
        _ => euid.to_string(),
    }
}

/// One passwd entry by name or uid, through NSS, so LDAP and friends work.
fn passwd(key: &str) -> Option<Requester> {
    let output = std::process::Command::new("getent")
        .args(["passwd", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_passwd(String::from_utf8_lossy(&output.stdout).lines().next()?)
}

fn parse_passwd(line: &str) -> Option<Requester> {
    let fields: Vec<&str> = line.split(':').collect();
    if fields.len() < 7 || fields[0].is_empty() {
        return None;
    }
    Some(Requester {
        name: fields[0].to_string(),
        home: Some(fields[5].to_string()).filter(|home| !home.is_empty()),
    })
}

/// One call, no arguments, infallible -- the same reason `omnia-core::paths`
/// declares `getuid` itself rather than pulling in libc.
pub fn effective_uid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

/// Is this package installed, according to dpkg?
///
/// `None` when dpkg cannot be asked at all, which is a development machine,
/// not evidence of removal. A package dpkg has never heard of is `Some(false)`;
/// so is one that is removed but not purged (`rc`), or half-configured.
pub fn package_installed(package: &str) -> Option<bool> {
    let output = std::process::Command::new("dpkg-query")
        .args(["--show", "--showformat=${db:Status-Abbrev}", package])
        .output()
        .ok()?;
    Some(output.status.success() && output.stdout.starts_with(b"ii"))
}

/// `PRETTY_NAME` from /etc/os-release, unquoted.
fn os_release() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    parse_pretty_name(&text)
}

fn parse_pretty_name(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|value| value.trim().trim_matches('"').to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_sudo_the_requester_is_the_person_who_ran_sudo() {
        assert_eq!(lookup_key(0, Some("sam")), "sam");
    }

    #[test]
    fn sudo_user_is_ignored_unless_we_really_are_root() {
        // Anyone can set SUDO_USER. Only root is allowed to act for others.
        assert_eq!(lookup_key(1000, Some("alice")), "1000");
    }

    #[test]
    fn root_running_directly_is_root() {
        assert_eq!(lookup_key(0, None), "0");
        assert_eq!(lookup_key(0, Some("")), "0");
        assert_eq!(lookup_key(0, Some("root")), "0");
    }

    #[test]
    fn a_passwd_line_gives_the_name_and_home() {
        let found = parse_passwd("sam:x:1000:1000:Sam,,,:/home/sam:/bin/bash").unwrap();
        assert_eq!(found.name, "sam");
        assert_eq!(found.home.as_deref(), Some("/home/sam"));
        assert!(parse_passwd("garbage").is_none());
    }

    #[test]
    fn pretty_name_is_unquoted() {
        let text = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
        assert_eq!(parse_pretty_name(text).unwrap(), "Ubuntu 24.04.1 LTS");
    }

    #[test]
    fn an_unquoted_pretty_name_also_works() {
        assert_eq!(parse_pretty_name("PRETTY_NAME=Debian\n").unwrap(), "Debian");
    }

    #[test]
    fn a_file_without_pretty_name_yields_nothing_rather_than_empty_text() {
        assert_eq!(parse_pretty_name("ID=ubuntu\n"), None);
        assert_eq!(parse_pretty_name("PRETTY_NAME=\"\"\n"), None);
    }
}
