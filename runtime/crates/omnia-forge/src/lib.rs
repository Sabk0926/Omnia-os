//! The five-step pipeline: look up, plan, materialise, prove, declare.
//!
//! Every other crate in slice 1 is a stage of this. The ordering is the design:
//! nothing is packaged before it is proven, nothing is proven before its reach
//! is fixed, and nothing is built at all if the machine already has it.

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod eval;
pub mod ladder;
pub mod package;
mod planner;
mod prove;
pub mod userspace;

pub use eval::{Case, Expect, Outcome as EvalOutcome, Report, Verdict};
pub use ladder::{Climb, Declaration, Fix, Ladder, RealSystem, Rung, Step, System};
pub use package::{PackageError, PackageSpec};
pub use planner::{ModelPlanner, PlanError, Planner, StubPlanner, SubmittedPlan};
pub use prove::{prove, Proof, Scratch};

use omnia_core::config::ForgeConfig;
use omnia_parts::{total_permissions, Catalog, Composition, Permissions, ResolvedStep};
pub use omnia_registry::Provenance;
use omnia_registry::{Capability, Match, Registry, TestOutcome};
use omnia_sandbox::{Unit, UnitKind};

/// What a build attempt produced.
#[derive(Debug)]
pub enum Outcome {
    /// The machine already has this. Step 1 doing its job.
    AlreadyHave(Box<Capability>),
    Built {
        capability: Box<Capability>,
        deb: std::path::PathBuf,
        proof: Proof,
    },
    /// Every attempt was rejected. Carries the reasons, in order, because the
    /// interesting question after a failure is what it kept getting wrong.
    Refused { attempts: Vec<String> },
}

#[derive(Debug)]
pub enum ForgeError {
    Registry(String),
    Sandbox(String),
    Package(String),
    Io(String),
}

impl std::fmt::Display for ForgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ForgeError::Registry(e) => write!(f, "registry: {e}"),
            ForgeError::Sandbox(e) => write!(f, "sandbox: {e}"),
            ForgeError::Package(e) => write!(f, "packaging: {e}"),
            ForgeError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ForgeError {}

pub struct Forge<'a> {
    pub catalog: &'a Catalog,
    pub registry: &'a mut Registry,
    pub planner: &'a dyn Planner,
    pub config: &'a ForgeConfig,
    pub home: Option<String>,
    /// The user the capability will run as: whoever asked for it. `None` is
    /// root. `home` must be this user's home, since that is what `~` in the
    /// plan means.
    pub run_as: Option<String>,
    pub workdir: std::path::PathBuf,
}

/// One composition after steps 1-4: validated, deduplicated, its reach fixed
/// and its test run. Nothing has been packaged, installed or recorded.
#[derive(Debug)]
pub enum Checked {
    /// The machine already has exactly this.
    AlreadyHave(Box<Capability>),
    Proven(Proposal),
    /// Not buildable as written. `reason` is for the record; `feedback` is
    /// what a planner should be told so its next attempt can correct it.
    Rejected {
        reason: String,
        feedback: String,
    },
}

/// A capability that has proven out and is waiting to be declared.
///
/// Holding one is not permission to install it. Who decides that is the
/// caller's business: `omni ask` declares at once, while a change an agent
/// proposed waits for a person to approve it.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub steps: Vec<ResolvedStep>,
    /// Derived from the parts, expanded for the requester's home.
    pub permissions: Permissions,
    pub proof: Proof,
}

impl Forge<'_> {
    pub fn build(&mut self, intent: &str) -> Result<Outcome, ForgeError> {
        self.check_owner()?;

        let mut rejections: Vec<String> = Vec::new();
        let mut feedback: Option<String> = None;

        for attempt in 1..=self.config.max_attempts {
            let composition = match self.planner.plan(intent, self.catalog, feedback.as_deref()) {
                Ok(composition) => composition,
                // Final. Retrying with the refusal as feedback would only
                // press the planner to plan something anyway.
                Err(declined @ PlanError::Declined(_)) => {
                    rejections.push(declined.to_string());
                    break;
                }
                Err(PlanError::Failed(e)) => {
                    rejections.push(e.clone());
                    feedback = Some(e);
                    continue;
                }
            };

            match self.check(&composition, &format!("attempt{attempt}"))? {
                Checked::AlreadyHave(existing) => return Ok(Outcome::AlreadyHave(existing)),
                Checked::Rejected {
                    reason,
                    feedback: hint,
                } => {
                    rejections.push(reason);
                    feedback = Some(hint);
                }
                Checked::Proven(proposal) => {
                    let proof = proposal.proof.clone();
                    let provenance = Provenance {
                        intent: intent.to_string(),
                        tier: "orchestrator".into(),
                        model: self.planner.describe(),
                        attempts: attempt,
                    };
                    let (capability, deb) = self.declare(intent, proposal, provenance)?;
                    return Ok(Outcome::Built {
                        capability: Box::new(capability),
                        deb,
                        proof,
                    });
                }
            }
        }

        Ok(Outcome::Refused {
            attempts: rejections,
        })
    }

    /// Steps 1-4 for one composition: validate it against the catalogue, ask
    /// whether the machine already has it, fix its reach, and prove it in
    /// scratch. `label` names the scratch directory.
    ///
    /// Reads the registry but changes nothing, so it is safe to run for a
    /// plan nobody has approved.
    pub fn check(&self, composition: &Composition, label: &str) -> Result<Checked, ForgeError> {
        self.check_owner()?;
        let owner = self.owner();
        let rejected = |reason: String| Checked::Rejected {
            feedback: reason.clone(),
            reason,
        };

        // --- step 2b: validate against the catalogue ---
        let steps = match self.catalog.resolve(composition) {
            Ok(steps) => steps,
            Err(e) => return Ok(rejected(e.to_string())),
        };

        // A capability built around a binary this machine lacks would
        // install cleanly and fail on its first scheduled run.
        if let Some(message) = self.missing_binaries(&steps) {
            return Ok(rejected(message));
        }

        // --- step 1: do we already have it? ---
        // After planning, because the fingerprint is what makes this
        // reliable across differently-worded requests.
        if let Some(Match::Identical(existing)) = self.registry.find(&steps, &owner) {
            return Ok(Checked::AlreadyHave(Box::new(existing)));
        }

        let conflicts = self.registry.conflicts(&steps);
        if !conflicts.is_empty() {
            let message = conflicts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            return Ok(Checked::Rejected {
                feedback: format!("{message}. Choose a different destination."),
                reason: message,
            });
        }

        // --- step 3: fix the reach ---
        let derived = total_permissions(&steps);
        if let Err(e) = omnia_sandbox::check(&derived) {
            return Ok(rejected(e.to_string()));
        }
        let permissions = omnia_sandbox::expand(&derived, self.home.as_deref())
            .map_err(|e| ForgeError::Sandbox(e.to_string()))?;

        // --- step 4: prove it ---
        let scratch = Scratch::new(label).map_err(|e| ForgeError::Io(e.to_string()))?;
        let proof = prove(&steps, scratch.path()).map_err(|e| ForgeError::Io(e.to_string()))?;

        if !proof.passed {
            return Ok(rejected(format!(
                "the capability did not prove out: {}",
                proof.detail
            )));
        }

        Ok(Checked::Proven(Proposal {
            steps,
            permissions,
            proof,
        }))
    }

    /// Step 5: package a proven capability and record that this machine has
    /// it. Installing the package is the caller's job.
    pub fn declare(
        &mut self,
        intent: &str,
        proposal: Proposal,
        provenance: Provenance,
    ) -> Result<(Capability, std::path::PathBuf), ForgeError> {
        let Proposal {
            steps,
            permissions,
            proof,
        } = proposal;

        // The gate. Configuration cannot turn this off -- omnia-core rejects
        // require_passing_test = false as a config error -- and `check` never
        // hands out an unproven proposal, but the check is here too, because
        // the one invariant worth duplicating is the one that makes the rest
        // trustworthy.
        if !proof.passed {
            return Err(ForgeError::Package(
                "refusing to package a capability whose test did not pass".into(),
            ));
        }

        let owner = self.owner();
        let name = capability_name(intent, &steps, &owner);

        // The command gets the same `~` expansion the permissions did. A
        // system unit has no home directory to expand against -- systemd does
        // not interpret `~` in ExecStart at all -- so an argv carrying
        // `~/Pictures/.` into the unit makes `cp` look for a directory
        // literally named `~` under `/`, and every run fails. The proof never
        // saw this, because it rewrites paths into scratch before running
        // anything.
        let argv = steps
            .iter()
            .find(|s| !s.argv.is_empty())
            .map(|s| {
                s.argv
                    .iter()
                    .map(|arg| omnia_sandbox::expand_home(arg, self.home.as_deref()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(|e| ForgeError::Sandbox(e.to_string()))?
            .unwrap_or_default();

        let unit = Unit {
            name: format!("omnia-cap-{name}"),
            description: summarise(intent),
            kind: if steps.iter().any(|s| s.part == "schedule") {
                UnitKind::Scheduled
            } else {
                UnitKind::OneShot
            },
            argv,
            user: self.run_as.clone(),
            permissions: permissions.clone(),
        };

        let deb = self
            .package(&name, &unit, &steps, &proof)
            .map_err(|e| ForgeError::Package(e.to_string()))?;

        let capability = Capability {
            name: name.clone(),
            version: "1.0.0".into(),
            intent: intent.to_string(),
            fingerprint: omnia_registry::fingerprint_of(&steps),
            permissions,
            steps,
            package: format!("omnia-cap-{name}"),
            owner,
            installed_at: omnia_registry::now_epoch_seconds(),
            provenance,
            test: TestOutcome {
                asserts: proof.asserts.clone(),
                passed: proof.passed,
                epoch_seconds: omnia_registry::now_epoch_seconds(),
            },
        };

        self.registry
            .insert(capability.clone())
            .map_err(|e| ForgeError::Registry(e.to_string()))?;

        Ok((capability, deb))
    }

    /// Checked before anything is planned: the name ends up in a package name
    /// and in a maintainer script that runs as root.
    fn check_owner(&self) -> Result<(), ForgeError> {
        let owner = self.owner();
        if package::valid_owner(&owner) {
            Ok(())
        } else {
            Err(ForgeError::Sandbox(format!(
                "cannot build a capability for user '{owner}': only names matching \
                 [a-z_][a-z0-9_-]* are supported"
            )))
        }
    }

    fn owner(&self) -> String {
        self.run_as.clone().unwrap_or_else(|| "root".into())
    }

    fn missing_binaries(&self, steps: &[ResolvedStep]) -> Option<String> {
        for step in steps {
            let Ok(part) = self.catalog.get(&step.part) else {
                continue;
            };
            let missing = self.catalog.missing_binaries(part);
            if !missing.is_empty() {
                return Some(format!(
                    "'{}' needs {} which is not installed on this machine",
                    step.part,
                    missing.join(", ")
                ));
            }
        }
        None
    }

    fn package(
        &self,
        name: &str,
        unit: &Unit,
        steps: &[ResolvedStep],
        proof: &Proof,
    ) -> Result<std::path::PathBuf, PackageError> {
        let mut files = vec![
            (
                format!("/lib/systemd/system/{}.service", unit.name),
                unit.render_service(),
            ),
            (
                format!("/usr/share/omnia/capabilities/{name}/proof.txt"),
                format!("{}\n\n{}\n", proof.asserts, proof.detail),
            ),
            (
                format!("/usr/share/omnia/capabilities/{name}/plan.json"),
                serde_json::to_string_pretty(steps).unwrap_or_default(),
            ),
        ];

        let mut timer = false;
        if let Some(at) = steps
            .iter()
            .find(|s| s.part == "schedule")
            .and_then(|s| s.args.get("at"))
        {
            if let Some(rendered) = unit.render_timer(&format!("*-*-* {at}:00")) {
                files.push((format!("/lib/systemd/system/{}.timer", unit.name), rendered));
                timer = true;
            }
        }

        let directories = owned_directories(&unit.permissions);
        let scripts = package::capability_scripts(&unit.name, timer, &directories, &self.owner());

        PackageSpec {
            name: unit.name.clone(),
            version: "1.0.0".into(),
            description: unit.description.clone(),
            files,
            executable: Vec::new(),
            copies: Vec::new(),
            extended: None,
            directories,
            scripts,
        }
        .build(&self.workdir)
    }
}

/// The write targets the package should create and own.
///
/// Only those outside home directories. A user's own directories already exist
/// and belong to them; a package owning a path under /home would mean `apt
/// remove` deleting it whenever it happened to be empty.
fn owned_directories(permissions: &omnia_parts::Permissions) -> Vec<String> {
    permissions
        .write_paths
        .iter()
        .filter(|path| !(path.starts_with("/home/") || path.starts_with("/root/")))
        .cloned()
        .collect()
}

/// A stable, readable package name derived from what the capability does.
///
/// Derived from the plan rather than the wording, so the same capability gets
/// the same name however it was asked for.
///
/// Named for its owner too, unless that is root. Two users' backups of their
/// own ~/Pictures are different capabilities; with one name, dpkg would treat
/// the second as an upgrade of the first and replace it. `_` becomes `.`,
/// which package names allow and valid owner names can't contain, so the
/// mapping never merges two users.
fn capability_name(intent: &str, steps: &[ResolvedStep], owner: &str) -> String {
    let target = steps
        .iter()
        .find(|s| s.part == "snapshot")
        .and_then(|s| s.args.get("source"))
        .map(|source| {
            source
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("data")
                .to_lowercase()
        })
        .unwrap_or_else(|| "capability".into());

    let verb = if intent.to_lowercase().contains("back") {
        "backup"
    } else {
        "manage"
    };
    let base = format!("{verb}-{}", slug(&target));
    if owner == "root" {
        base
    } else {
        format!("{base}-{}", owner.replace('_', "."))
    }
}

fn slug(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn summarise(intent: &str) -> String {
    let mut chars: Vec<char> = intent.trim().chars().collect();
    if let Some(first) = chars.first_mut() {
        *first = first.to_ascii_uppercase();
    }
    chars.into_iter().take(120).collect()
}

#[cfg(test)]
mod tests;
