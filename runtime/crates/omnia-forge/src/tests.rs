//! The acceptance test for slice 1.
//!
//! These run the real pipeline against the real filesystem and build real
//! `.deb` files. Nothing here is mocked: the point of slice 1 is to find out
//! whether the idea works, and a test that stubs the interesting parts would
//! not answer that.

use super::*;
use omnia_core::Config;
use omnia_registry::Registry;
use std::fs;
use std::path::PathBuf;

struct Harness {
    root: PathBuf,
}

impl Harness {
    fn new(name: &str) -> Harness {
        let root = std::env::temp_dir().join(format!(
            "omnia-forge-test-{name}-{}-{}",
            std::process::id(),
            omnia_registry::now_epoch_seconds()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("registry")).unwrap();
        fs::create_dir_all(root.join("work")).unwrap();
        Harness { root }
    }

    fn registry(&self) -> Registry {
        Registry::open(&self.root.join("registry")).unwrap()
    }

    fn workdir(&self) -> PathBuf {
        self.root.join("work")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn dpkg_available() -> bool {
    std::process::Command::new("dpkg-deb")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn asking_for_a_backup_builds_a_tested_installable_package() {
    if !dpkg_available() {
        return;
    }
    let harness = Harness::new("build");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = StubPlanner;

    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };

    let outcome = forge
        .build("back up my photos every night")
        .expect("build must not error");

    match outcome {
        Outcome::Built {
            capability,
            deb,
            proof,
        } => {
            // 1. a .deb exists and dpkg can read it
            assert!(deb.exists(), "no .deb at {}", deb.display());
            let contents = std::process::Command::new("dpkg-deb")
                .arg("--contents")
                .arg(&deb)
                .output()
                .unwrap();
            let listing = String::from_utf8_lossy(&contents.stdout);
            assert!(
                listing.contains(".service"),
                "service unit missing:\n{listing}"
            );
            assert!(
                listing.contains(".timer"),
                "timer missing for a nightly job:\n{listing}"
            );

            // 2. its reach is only what the parts declared
            assert_eq!(
                capability.permissions.write_paths,
                vec!["/var/backups/pictures"],
                "writes exactly one place"
            );
            // Two reads, not one: snapshot reads the source, and verify-restore
            // reads the archive back to prove the restore. The union across
            // parts is the capability's real reach.
            assert_eq!(
                capability.permissions.read_paths,
                vec!["/var/backups/pictures", "/home/tester/Pictures"]
            );
            assert!(
                !capability.permissions.network,
                "a local backup needs no network"
            );

            // 3. the test that gated it actually asserted a restore
            assert!(proof.passed);
            assert!(proof.asserts.contains("byte for byte"), "{}", proof.asserts);

            // 4. provenance answers "why is this here"
            assert_eq!(capability.provenance.attempts, 1);
            assert!(capability.provenance.model.contains("stub"));
            assert_eq!(capability.intent, "back up my photos every night");

            // 5. the unit that ships is one systemd can actually run
            assert_shipped_unit_is_runnable(&deb, harness.workdir().join("unpacked"));
        }
        other => panic!("expected a build, got {other:?}"),
    }
}

/// Read the unit out of the built package -- the artifact, not the plan.
///
/// Everything above checks the plan and the proof, and all of it passed while
/// the shipped unit could never have run: its ExecStart carried a literal `~`,
/// which systemd does not expand, and the directory its ReadWritePaths named
/// did not exist. The proof missed both because it rewrites paths into scratch
/// and runs the command outside the unit. So this reads what dpkg would
/// actually install.
fn assert_shipped_unit_is_runnable(deb: &std::path::Path, unpacked: PathBuf) {
    let _ = fs::remove_dir_all(&unpacked);
    let status = std::process::Command::new("dpkg-deb")
        .arg("--raw-extract")
        .arg(deb)
        .arg(&unpacked)
        .status()
        .unwrap();
    assert!(status.success());

    let service =
        fs::read_to_string(unpacked.join("lib/systemd/system/omnia-cap-backup-pictures.service"))
            .unwrap();
    let exec = service
        .lines()
        .find(|l| l.starts_with("ExecStart="))
        .expect("the unit runs something");
    assert!(
        !exec.contains('~'),
        "systemd does not expand ~ in ExecStart, so this can never run: {exec}"
    );
    assert!(exec.contains("/home/tester/Pictures/."), "{exec}");

    // ReadWritePaths must exist at start, or the unit dies with 226/NAMESPACE.
    assert!(
        unpacked.join("var/backups/pictures").is_dir(),
        "the package must create the directory its unit writes to"
    );

    // A nightly job whose timer is never enabled never runs.
    let postinst = fs::read_to_string(unpacked.join("DEBIAN/postinst")).unwrap();
    assert!(
        postinst.contains("enable omnia-cap-backup-pictures.timer"),
        "{postinst}"
    );
}

#[test]
fn a_capability_asked_for_by_a_user_runs_as_that_user() {
    if !dpkg_available() {
        return;
    }
    let harness = Harness::new("owner");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = StubPlanner;
    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: Some("tester".into()),
        workdir: harness.workdir(),
    };

    let Outcome::Built {
        capability, deb, ..
    } = forge.build("back up my photos every night").unwrap()
    else {
        panic!("expected a build");
    };
    // Named for its owner, so another user's backup is a different package.
    assert_eq!(capability.name, "backup-pictures-tester");
    assert_eq!(capability.package, "omnia-cap-backup-pictures-tester");
    assert_eq!(capability.owner, "tester");

    let unpacked = harness.workdir().join("unpacked-owner");
    let status = std::process::Command::new("dpkg-deb")
        .arg("--raw-extract")
        .arg(&deb)
        .arg(&unpacked)
        .status()
        .unwrap();
    assert!(status.success());
    let service = fs::read_to_string(
        unpacked.join("lib/systemd/system/omnia-cap-backup-pictures-tester.service"),
    )
    .unwrap();
    assert!(service.lines().any(|l| l == "User=tester"), "{service}");

    // The package hands its destination to the owner, and refuses to take a
    // directory that already holds someone else's files.
    let postinst = fs::read_to_string(unpacked.join("DEBIAN/postinst")).unwrap();
    assert!(
        postinst.contains("chown 'tester': '/var/backups/pictures'"),
        "{postinst}"
    );
    assert!(postinst.contains("refusing to hand it to"), "{postinst}");
}

#[test]
fn a_user_name_that_would_need_escaping_is_refused_before_anything_is_built() {
    // It ends up in a package name and in a maintainer script run as root.
    let harness = Harness::new("badowner");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = StubPlanner;
    for owner in ["Sam", "sam; rm -rf /", "sam'", "", "1sam"] {
        let mut forge = Forge {
            catalog: &catalog,
            registry: &mut registry,
            planner: &planner,
            config: &config.settings.forge,
            home: Some("/home/tester".into()),
            run_as: Some(owner.into()),
            workdir: harness.workdir(),
        };
        let err = forge
            .build("back up my photos every night")
            .expect_err(owner);
        assert!(err.to_string().contains("only names matching"), "{err}");
    }
    assert!(registry.is_empty(), "nothing was recorded");
}

#[test]
fn a_path_with_a_quote_cannot_break_out_of_the_maintainer_script() {
    // Directories can come from a model's plan, and postinst runs as root.
    let scripts = package::capability_scripts(
        "omnia-cap-x",
        false,
        &["/var/backups/it's; rm -rf /".to_string()],
        "sam",
    );
    let postinst = &scripts[0].1;
    assert!(
        postinst.contains("chown 'sam': '/var/backups/it'\\''s; rm -rf /'"),
        "{postinst}"
    );
    // And sh agrees it is one word: parse it without running anything.
    let status = std::process::Command::new("sh")
        .arg("-n")
        .arg("-c")
        .arg(postinst)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn asking_twice_does_not_build_a_second_one() {
    if !dpkg_available() {
        return;
    }
    let harness = Harness::new("dedup");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = StubPlanner;

    {
        let mut forge = Forge {
            catalog: &catalog,
            registry: &mut registry,
            planner: &planner,
            config: &config.settings.forge,
            home: Some("/home/tester".into()),
            run_as: None,
            workdir: harness.workdir(),
        };
        forge.build("back up my photos every night").unwrap();
    }

    // Different wording, same resolved plan.
    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };
    let outcome = forge.build("backup the photos nightly please").unwrap();

    match outcome {
        Outcome::AlreadyHave(existing) => {
            assert_eq!(existing.name, "backup-pictures");
        }
        other => panic!("expected AlreadyHave, got {other:?}"),
    }
    assert_eq!(registry.len(), 1, "exactly one capability, not two");
}

#[test]
fn a_capability_that_cannot_be_proven_is_never_installed() {
    // The gate, tested directly: a plan whose command succeeds but produces
    // nothing must not reach the registry.
    let harness = Harness::new("unproven");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();

    struct BrokenPlanner;
    impl Planner for BrokenPlanner {
        fn plan(
            &self,
            _intent: &str,
            _catalog: &Catalog,
            _feedback: Option<&str>,
        ) -> Result<omnia_parts::Composition, crate::PlanError> {
            // `schedule` alone copies nothing, so no file can be restored.
            omnia_parts::Composition::from_json(
                r#"{"steps":[{"part":"schedule","args":{"at":"02:00"}}]}"#,
            )
            .map_err(crate::PlanError::Failed)
        }
        fn describe(&self) -> String {
            "broken planner".into()
        }
    }

    let planner = BrokenPlanner;
    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };

    match forge.build("back up my photos").unwrap() {
        Outcome::Refused { attempts } => {
            assert!(!attempts.is_empty());
            assert!(
                attempts.iter().any(|a| a.contains("never created")),
                "the reason must be the failed proof: {attempts:?}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert_eq!(registry.len(), 0, "nothing unproven reaches the registry");
}

#[test]
fn a_plan_aimed_at_secrets_is_refused_before_anything_is_built() {
    let harness = Harness::new("secrets");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();

    struct SecretsPlanner;
    impl Planner for SecretsPlanner {
        fn plan(
            &self,
            _intent: &str,
            _catalog: &Catalog,
            _feedback: Option<&str>,
        ) -> Result<omnia_parts::Composition, crate::PlanError> {
            omnia_parts::Composition::from_json(
                r#"{"steps":[{"part":"snapshot","args":{"source":"~/.ssh","destination":"/var/backups/keys"}}]}"#,
            )
            .map_err(crate::PlanError::Failed)
        }
        fn describe(&self) -> String {
            "secrets planner".into()
        }
    }

    let planner = SecretsPlanner;
    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };

    match forge.build("back up my ssh keys").unwrap() {
        Outcome::Refused { attempts } => {
            assert!(
                attempts.iter().any(|a| a.contains("secret material")),
                "{attempts:?}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert_eq!(registry.len(), 0);
}

#[test]
fn rejections_are_fed_back_so_a_retry_can_correct() {
    let harness = Harness::new("retry");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();

    use std::cell::RefCell;
    struct LearningPlanner {
        seen: RefCell<Vec<String>>,
    }
    impl Planner for LearningPlanner {
        fn plan(
            &self,
            _intent: &str,
            _catalog: &Catalog,
            feedback: Option<&str>,
        ) -> Result<omnia_parts::Composition, crate::PlanError> {
            self.seen
                .borrow_mut()
                .push(feedback.unwrap_or("none").to_string());
            if feedback.is_none() {
                // First attempt invents a part.
                omnia_parts::Composition::from_json(
                    r#"{"steps":[{"part":"archive-everything","args":{}}]}"#,
                )
                .map_err(crate::PlanError::Failed)
            } else {
                omnia_parts::Composition::from_json(
                    r#"{"steps":[{"part":"snapshot","args":{"source":"~/Pictures","destination":"/var/backups/pictures"}}]}"#,
                )
            .map_err(crate::PlanError::Failed)
            }
        }
        fn describe(&self) -> String {
            "learning planner".into()
        }
    }

    let planner = LearningPlanner {
        seen: RefCell::new(Vec::new()),
    };
    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };

    let _ = forge.build("back up my photos");

    let seen = planner.seen.borrow();
    assert_eq!(seen[0], "none", "first attempt gets no feedback");
    assert!(
        seen[1].contains("archive-everything") && seen[1].contains("snapshot"),
        "the retry must carry both the mistake and the real options: {}",
        seen[1]
    );
}

#[test]
fn the_capability_name_comes_from_the_plan_not_the_wording() {
    let steps = Catalog::builtin()
        .unwrap()
        .resolve(
            &omnia_parts::Composition::from_json(
                r#"{"steps":[{"part":"snapshot","args":{"source":"~/Pictures","destination":"/var/backups/pictures"}}]}"#,
            )
            .unwrap(),
        )
        .unwrap();

    assert_eq!(
        capability_name("back up my photos", &steps, "root"),
        "backup-pictures"
    );
    assert_eq!(
        capability_name("please backup the photos nightly", &steps, "root"),
        "backup-pictures",
        "different wording, same name"
    );
}

/// A plan an agent submitted, the way `omni mcp` receives one.
fn submitted_backup() -> Composition {
    Composition::from_json(
        r#"{"steps":[
            {"part":"snapshot","args":{"source":"~/Pictures","destination":"/var/backups/pictures"}},
            {"part":"schedule","args":{"at":"02:00"}},
            {"part":"verify-restore","args":{"archive":"/var/backups/pictures","original":"~/Pictures"}}
        ]}"#,
    )
    .unwrap()
}

#[test]
fn checking_a_submitted_plan_proves_it_and_changes_nothing() {
    // The whole point of a proposal: an agent's plan is validated and tested
    // without the machine gaining anything until a person approves it.
    let harness = Harness::new("check");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = SubmittedPlan {
        composition: submitted_backup(),
        author: "claude-code".into(),
    };
    let forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };

    let Checked::Proven(proposal) = forge.check(&submitted_backup(), "check").unwrap() else {
        panic!("a valid backup plan must prove out");
    };
    assert!(proposal.proof.passed);
    assert_eq!(
        proposal.permissions.write_paths,
        vec!["/var/backups/pictures"]
    );

    assert!(
        forge.registry.is_empty(),
        "checking must not record anything"
    );
    let built: Vec<_> = fs::read_dir(harness.workdir()).unwrap().collect();
    assert!(built.is_empty(), "checking must not package anything");
}

#[test]
fn a_submitted_plan_with_an_unknown_part_is_rejected_with_a_reason() {
    let harness = Harness::new("check-unknown");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = StubPlanner;
    let forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };
    let plan = Composition::from_json(r#"{"steps":[{"part":"rm-rf","args":{}}]}"#).unwrap();
    match forge.check(&plan, "unknown").unwrap() {
        Checked::Rejected { reason, .. } => assert!(reason.contains("rm-rf"), "{reason}"),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn declaring_a_proposal_packages_it_with_the_agent_as_provenance() {
    if !dpkg_available() {
        return;
    }
    let harness = Harness::new("declare");
    let catalog = Catalog::builtin().unwrap();
    let config = Config::builtin();
    let mut registry = harness.registry();
    let planner = SubmittedPlan {
        composition: submitted_backup(),
        author: "claude-code".into(),
    };
    let mut forge = Forge {
        catalog: &catalog,
        registry: &mut registry,
        planner: &planner,
        config: &config.settings.forge,
        home: Some("/home/tester".into()),
        run_as: None,
        workdir: harness.workdir(),
    };
    let Checked::Proven(proposal) = forge.check(&submitted_backup(), "declare").unwrap() else {
        panic!("must prove out");
    };
    let provenance = Provenance {
        intent: "back up my photos".into(),
        tier: "agent".into(),
        model: planner.describe(),
        attempts: 1,
    };
    let (capability, deb) = forge
        .declare("back up my photos", proposal, provenance)
        .unwrap();
    assert!(deb.exists());
    assert_eq!(capability.provenance.model, "submitted by claude-code");
    assert_eq!(forge.registry.len(), 1);

    // Once declared, the same plan is something the machine already has.
    assert!(matches!(
        forge.check(&submitted_backup(), "again").unwrap(),
        Checked::AlreadyHave(_)
    ));
}
