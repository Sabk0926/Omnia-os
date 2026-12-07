//! Agents: what they are called, where their manifests live, and what each
//! may ask of the shared model.
//!
//! An agent runs as its own user, `omnia-agent-<name>`, which systemd creates
//! for it while it runs. That name is how everything else knows it: the model
//! scheduler is told by the kernel which uid is on the other end of its
//! socket, and the user's name says which agent it is. Its manifest says what
//! it may have, and an admin's file beside it can change that.
//!
//! ```text
//! /usr/share/omnia/agents/<name>/agent.toml   shipped with the agent
//! /etc/omnia/agents/<name>.toml               the admin's overrides
//! ```

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod manifest;
pub mod unit;

pub use manifest::Manifest;

use std::path::PathBuf;

use serde::Deserialize;

/// Every agent's user name starts with this.
pub const USER_PREFIX: &str = "omnia-agent-";

/// Lower case, digits and dashes, starting with a letter, at most 32 long:
/// it becomes part of a user name, a unit name and a package name.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && !name.ends_with('-')
        && !name.contains("--")
}

/// The agent a user name belongs to, if it is one.
pub fn agent_of_user(user: &str) -> Option<&str> {
    user.strip_prefix(USER_PREFIX)
        .filter(|name| valid_name(name))
}

pub fn user_of_agent(name: &str) -> String {
    format!("{USER_PREFIX}{name}")
}

/// Where installed agents' manifests are.
pub fn manifests_dir() -> PathBuf {
    omnia_core::paths::share().join("agents")
}

pub fn manifest_path(name: &str) -> PathBuf {
    manifests_dir().join(name).join("agent.toml")
}

/// The admin's file for an agent. Anything set here wins over the manifest.
pub fn override_path(name: &str) -> PathBuf {
    omnia_core::paths::etc()
        .join("agents")
        .join(format!("{name}.toml"))
}

/// What an agent may take from the shared model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelBudget {
    /// Prompt tokens processed plus tokens generated, per day (UTC). The
    /// prompt counts because reading it is most of the work on a CPU.
    pub tokens_per_day: u64,
    /// The most one request may generate. It bounds how long a person can
    /// wait behind a request that cannot be interrupted.
    pub max_tokens_per_request: u32,
}

impl ModelBudget {
    pub const DEFAULT: ModelBudget = ModelBudget {
        tokens_per_day: 50_000,
        max_tokens_per_request: 512,
    };
    const MAX_PER_DAY: u64 = 100_000_000;
    const MAX_PER_REQUEST: u32 = 8192;
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSection {
    tokens_per_day: Option<u64>,
    max_tokens_per_request: Option<u32>,
}

/// Only the `[model]` section is read here; the rest of the manifest is the
/// lifecycle's business.
#[derive(Debug, Default, Deserialize)]
struct ModelOnly {
    model: Option<ModelSection>,
}

/// The agent's budget, or `Ok(None)` when its manifest asks for no model at
/// all, which means it gets none. An agent with no manifest is refused.
pub fn model_budget(name: &str) -> Result<Option<ModelBudget>, String> {
    if !valid_name(name) {
        return Err(format!("{name:?} is not an agent name"));
    }
    let path = manifest_path(name);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("agent {name} has no manifest at {}: {e}", path.display()))?;
    let overrides = match std::fs::read_to_string(override_path(name)) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", override_path(name).display())),
    };
    budget_from(&text, overrides.as_deref()).map_err(|e| format!("agent {name}: {e}"))
}

pub fn budget_from(manifest: &str, overrides: Option<&str>) -> Result<Option<ModelBudget>, String> {
    let manifest: ModelOnly =
        toml::from_str(manifest).map_err(|e| format!("its manifest does not parse: {e}"))?;
    let Some(asked) = manifest.model else {
        return Ok(None);
    };
    let admin: ModelOnly = match overrides {
        Some(text) => {
            toml::from_str(text).map_err(|e| format!("its override file does not parse: {e}"))?
        }
        None => ModelOnly::default(),
    };
    let admin = admin.model.unwrap_or_default();
    let budget = ModelBudget {
        tokens_per_day: admin
            .tokens_per_day
            .or(asked.tokens_per_day)
            .unwrap_or(ModelBudget::DEFAULT.tokens_per_day),
        max_tokens_per_request: admin
            .max_tokens_per_request
            .or(asked.max_tokens_per_request)
            .unwrap_or(ModelBudget::DEFAULT.max_tokens_per_request),
    };
    if budget.tokens_per_day > ModelBudget::MAX_PER_DAY {
        return Err(format!(
            "tokens_per_day is {}, more than {}",
            budget.tokens_per_day,
            ModelBudget::MAX_PER_DAY
        ));
    }
    if budget.max_tokens_per_request == 0
        || budget.max_tokens_per_request > ModelBudget::MAX_PER_REQUEST
    {
        return Err(format!(
            "max_tokens_per_request is {}; it must be 1 to {}",
            budget.max_tokens_per_request,
            ModelBudget::MAX_PER_REQUEST
        ));
    }
    Ok(Some(budget))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_as_users_units_and_packages() {
        for good in ["a", "summarizer", "log-watch2"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in [
            "",
            "A",
            "2fast",
            "x-",
            "a--b",
            "a_b",
            "a.b",
            "a/b",
            &"a".repeat(33),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(agent_of_user("omnia-agent-summarizer"), Some("summarizer"));
        assert_eq!(agent_of_user("omnia-agent-"), None);
        assert_eq!(agent_of_user("root"), None);
        assert_eq!(user_of_agent("x"), "omnia-agent-x");
    }

    #[test]
    fn no_model_section_means_no_model() {
        assert_eq!(budget_from("name = \"x\"\n", None).unwrap(), None);
    }

    #[test]
    fn the_manifest_asks_and_the_admin_decides() {
        let manifest = "[model]\ntokens_per_day = 1000\nmax_tokens_per_request = 64\n";
        assert_eq!(
            budget_from(manifest, None).unwrap(),
            Some(ModelBudget {
                tokens_per_day: 1000,
                max_tokens_per_request: 64
            })
        );
        let admin = "[model]\ntokens_per_day = 10\n";
        assert_eq!(
            budget_from(manifest, Some(admin)).unwrap(),
            Some(ModelBudget {
                tokens_per_day: 10,
                max_tokens_per_request: 64
            })
        );
        assert_eq!(
            budget_from("[model]\n", None).unwrap(),
            Some(ModelBudget::DEFAULT)
        );
    }

    #[test]
    fn absurd_budgets_are_refused() {
        assert!(budget_from("[model]\nmax_tokens_per_request = 0\n", None).is_err());
        assert!(budget_from("[model]\nmax_tokens_per_request = 100000\n", None).is_err());
        assert!(budget_from("[model]\ntokens_per_day = 1000000000000\n", None).is_err());
        assert!(budget_from("[model\n", None).is_err());
    }
}
