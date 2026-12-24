//! Hash-chained audit records and the kernel cross-check.
//!
//! Every record commits to the previous one, so deletion and editing are
//! detectable. The kernel independently counts what the executor actually did,
//! in maps the daemon cannot write, so a doctored log shows up as a divergence
//! rather than as silence.
//!
//! Detection, not prevention. A single fully-compromised host with no external
//! anchor cannot audit itself -- see docs/DESIGN.md, "the circularity problem".
//!
//! Records carry the *reasoning*, not only the action: inputs, the plan chosen,
//! alternatives rejected, and the test result.
//!
//! # The change ledger
//!
//! The first record kind is the one an auditor asks for: what an agent asked
//! this machine to change, who approved it, what it was allowed to touch, what
//! its test showed, and how it was undone. [`Ledger`] is that log. Each change
//! moves through a fixed set of states, and the ledger refuses any other
//! order, so "applied without approval" cannot be written down at all, let
//! alone happen quietly.
//!
//! ```text
//!   proposed ──approve──▶ approved ──apply──▶ applied ──remove──▶ removed
//!      │                     │
//!      └──reject──▶ rejected └──fail──▶ failed
//! ```
//!
//! Actions, a person's or the daemon's, are recorded as they start and again
//! with how they went. What the daemon will not do alone it records as a
//! suggestion, which only a person running it turns into an action:
//!
//! ```text
//!   suggested ──omni approve──▶ acting ──▶ acted ──undo──▶ reverted
//!      │                          └──▶ failed
//!      └──reject, or withdrawn──▶ rejected
//! ```

#![forbid(unsafe_op_in_unsafe_fn)]

mod chain;
mod ledger;

pub use chain::{hash_hex, GENESIS};
pub use ledger::{
    inbox, new_change_id, ActionRecord, Agent, Change, Entry, Event, Ledger, LedgerError,
    ProofRecord, State, Verified,
};
