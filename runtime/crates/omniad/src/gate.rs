//! Whether this daemon may act on its own.
//!
//! The rule is the guard's (kernel/bpf/omnia_guard.bpf.c): `omniad` takes the
//! executor role only when the guard reports `Active`, so the machine is
//! never autonomous and unguarded at the same time. Anything short of that is
//! observe-only, and the reason is kept, because "why is it not doing
//! anything" deserves a better answer than silence.

use omnia_abi::GuardState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// The guard is enforcing: the executor role may be claimed.
    Autonomous,
    /// Watch and record, act on nothing. Why, in words.
    Observe(String),
}

impl Mode {
    pub fn name(&self) -> &'static str {
        match self {
            Mode::Autonomous => "autonomous",
            Mode::Observe(_) => "observe",
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Mode::Autonomous => "the guard is enforcing",
            Mode::Observe(reason) => reason,
        }
    }
}

/// What the daemon found when it looked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kernel {
    /// No `/dev/omnia`: the module is not loaded, or this is a container.
    NoDevice(String),
    Guard(GuardState),
}

pub fn decide(kernel: &Kernel, allowed: bool) -> Mode {
    if !allowed {
        return Mode::Observe(
            "autonomy is off in the configuration ([daemon] autonomy = false)".into(),
        );
    }
    match kernel {
        Kernel::NoDevice(why) => Mode::Observe(format!(
            "the kernel module is not reachable ({why}), so nothing below this daemon can \
             enforce the never-list"
        )),
        // The one definition of "enough", shared with omni doctor.
        Kernel::Guard(state) if state.permits_autonomy() => Mode::Autonomous,
        Kernel::Guard(GuardState::Absent) => Mode::Observe(
            "the guard is not loaded, so the never-list is not enforced and nothing is done \
             without a person"
                .into(),
        ),
        Kernel::Guard(GuardState::Degraded) => {
            Mode::Observe("the guard is degraded: one of its hooks failed to attach".into())
        }
        Kernel::Guard(other) => Mode::Observe(format!("the guard reports {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_enforcing_guard_permits_autonomy() {
        assert_eq!(
            decide(&Kernel::Guard(GuardState::Active), true),
            Mode::Autonomous
        );
        for state in [GuardState::Absent, GuardState::Degraded] {
            assert!(matches!(
                decide(&Kernel::Guard(state), true),
                Mode::Observe(_)
            ));
        }
        assert!(matches!(
            decide(&Kernel::NoDevice("no /dev/omnia".into()), true),
            Mode::Observe(_)
        ));
    }

    #[test]
    fn the_configuration_can_only_take_autonomy_away() {
        let mode = decide(&Kernel::Guard(GuardState::Active), false);
        assert!(mode.reason().contains("autonomy = false"), "{mode:?}");
    }

    #[test]
    fn every_refusal_says_why() {
        let mode = decide(&Kernel::Guard(GuardState::Absent), true);
        assert_eq!(mode.name(), "observe");
        assert!(mode.reason().contains("guard is not loaded"));
    }
}
