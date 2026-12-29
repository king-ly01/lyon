//! Platform-neutral approval, worker identity and cancellation gate for the Windows trial
//! and apply worker. Pinning and hashing stay in `trial`; this state machine decides only
//! when that evidence permits a spawn, export or apply, and never hands a cancelled or
//! revoked request an execution token.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) key: String,
    pub(crate) digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Spawn,
    Export,
    Apply,
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Spawn => "spawn",
            Self::Export => "export",
            Self::Apply => "apply",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Unverified,
    Verified,
    PendingApproval,
    TokenIssued,
    Cancelled,
    Finished,
}

#[derive(Debug)]
pub(crate) struct Gate {
    expected: Identity,
    requested: Operation,
    state: State,
    spawned: bool,
    exported: bool,
    applied: bool,
    operations: Vec<Operation>,
}

impl Gate {
    pub(crate) fn new(expected: Identity, requested: Operation) -> Self {
        Self {
            expected,
            requested,
            state: State::Unverified,
            spawned: false,
            exported: false,
            applied: false,
            operations: Vec::new(),
        }
    }

    /// Verifies the locked handle's identity and digest against the expected worker before
    /// any prompt or approval is shown.
    pub(crate) fn verify(&mut self, observed: &Identity) -> Result<(), &'static str> {
        if self.state != State::Unverified {
            return Err("trial worker identity already verified");
        }
        if observed.key != self.expected.key {
            self.state = State::Cancelled;
            return Err("trial worker identity mismatch");
        }
        if !observed.digest.eq_ignore_ascii_case(&self.expected.digest) {
            self.state = State::Cancelled;
            return Err("trial worker digest mismatch");
        }
        self.state = State::Verified;
        Ok(())
    }

    /// Records the user's confirmation. A refusal cancels the gate and never releases a token.
    pub(crate) fn confirm(&mut self, accepted: bool) -> Result<(), &'static str> {
        if self.state == State::Cancelled || self.state == State::Finished {
            return Err("trial request already cancelled");
        }
        if self.state != State::Verified {
            return Err("trial worker not awaiting confirmation");
        }
        if accepted {
            self.state = State::PendingApproval;
        } else {
            self.state = State::Cancelled;
        }
        Ok(())
    }

    /// Revalidates policy and the worker handle right before the ready handshake; only then
    /// is the execution token issued.
    pub(crate) fn approve_handshake(
        &mut self,
        policy_ok: bool,
        current: &Identity,
    ) -> Result<(), &'static str> {
        if self.state != State::PendingApproval {
            return Err("trial request was not confirmed");
        }
        if !policy_ok {
            self.state = State::Cancelled;
            return Err("trial policy revoked before handshake");
        }
        if current.key != self.expected.key {
            self.state = State::Cancelled;
            return Err("trial worker identity changed after confirmation");
        }
        if !current.digest.eq_ignore_ascii_case(&self.expected.digest) {
            self.state = State::Cancelled;
            return Err("trial worker digest changed after confirmation");
        }
        self.state = State::TokenIssued;
        Ok(())
    }

    /// Cancels any pending request. It never releases an execution token.
    pub(crate) fn cancel(&mut self) -> Result<(), &'static str> {
        if self.state == State::Finished {
            return Err("trial request already finished");
        }
        self.state = State::Cancelled;
        Ok(())
    }

    pub(crate) fn token_issued(&self) -> bool {
        self.state == State::TokenIssued
    }

    /// Revalidates the pinned worker handle after the ready handshake and before the
    /// payload is released. A change cancels the request and never issues another token.
    pub(crate) fn recheck(&mut self, current: &Identity) -> Result<(), &'static str> {
        if self.state != State::TokenIssued {
            return Err("trial execution token is not held");
        }
        if current.key != self.expected.key {
            self.state = State::Cancelled;
            return Err("trial worker identity changed before execution");
        }
        if !current.digest.eq_ignore_ascii_case(&self.expected.digest) {
            self.state = State::Cancelled;
            return Err("trial worker digest changed before execution");
        }
        Ok(())
    }

    /// Performs one authorized operation in a fixed order: one spawn, then export/apply.
    pub(crate) fn execute(&mut self, operation: Operation) -> Result<(), &'static str> {
        if self.state != State::TokenIssued {
            return Err("trial execution token is not held");
        }
        if operation != Operation::Spawn && operation != self.requested {
            return Err("trial operation was not approved");
        }
        match operation {
            Operation::Spawn => {
                if self.spawned {
                    return Err("trial worker already spawned");
                }
                self.spawned = true;
            }
            Operation::Export => {
                if !self.spawned || self.exported {
                    return Err("trial export is not authorized");
                }
                self.exported = true;
            }
            Operation::Apply => {
                if !self.spawned || self.applied {
                    return Err("trial apply is not authorized");
                }
                self.applied = true;
            }
        }
        self.operations.push(operation);
        Ok(())
    }

    pub(crate) fn finish(&mut self) {
        self.state = State::Finished;
    }

    #[cfg(test)]
    fn operations(&self) -> &[Operation] {
        &self.operations
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(key: &str, digest: &str) -> Identity {
        Identity {
            key: key.to_owned(),
            digest: digest.to_owned(),
        }
    }

    fn expected() -> Identity {
        identity(r"C:\ProgramData\lyon\worker.exe:vol:42:100", "ABCDEF0123456789")
    }

    fn prepared(gate: &mut Gate) {
        gate.verify(&expected()).unwrap();
        gate.confirm(true).unwrap();
        gate.approve_handshake(true, &expected()).unwrap();
    }

    #[test]
    fn valid_identity_approval_allows_bounded_operations_only() {
        let mut gate = Gate::new(expected(), Operation::Spawn);
        gate.confirm(true).unwrap_err();
        assert!(!gate.token_issued());
        gate.verify(&expected()).unwrap();
        assert!(!gate.token_issued());
        gate.confirm(true).unwrap();
        assert!(!gate.token_issued());
        gate.approve_handshake(true, &expected()).unwrap();
        assert!(gate.token_issued());
        gate.execute(Operation::Export).unwrap_err();
        gate.execute(Operation::Apply).unwrap_err();
        gate.execute(Operation::Spawn).unwrap();
        gate.execute(Operation::Spawn).unwrap_err();
        assert_eq!(gate.operations(), &[Operation::Spawn]);
        gate.finish();
        assert!(!gate.token_issued());
    }

    #[test]
    fn approval_binds_the_requested_export_or_apply_operation() {
        for (requested, rejected) in [
            (Operation::Export, Operation::Apply),
            (Operation::Apply, Operation::Export),
        ] {
            let mut gate = Gate::new(expected(), requested);
            prepared(&mut gate);
            gate.execute(Operation::Spawn).unwrap();
            assert_eq!(
                gate.execute(rejected).unwrap_err(),
                "trial operation was not approved"
            );
            gate.execute(requested).unwrap();
            gate.execute(requested).unwrap_err();
            assert_eq!(gate.operations(), &[Operation::Spawn, requested]);
        }
    }

    #[test]
    fn recheck_refuses_identity_change_and_revokes_the_token() {
        let mut gate = Gate::new(expected(), Operation::Export);
        prepared(&mut gate);
        gate.execute(Operation::Spawn).unwrap();
        gate.recheck(&expected()).unwrap();
        gate.execute(Operation::Export).unwrap();
        gate.execute(Operation::Export).unwrap_err();

        let mut gate = Gate::new(expected(), Operation::Apply);
        prepared(&mut gate);
        let changed = identity("C:\\ProgramData\\lyon\\other.exe:vol:42:101", "ABCDEF0123456789");
        assert_eq!(
            gate.recheck(&changed).unwrap_err(),
            "trial worker identity changed before execution"
        );
        assert!(!gate.token_issued());
        gate.execute(Operation::Spawn).unwrap_err();
        assert!(gate.operations().is_empty());

        let mut gate = Gate::new(expected(), Operation::Apply);
        prepared(&mut gate);
        let wrong = identity(&expected().key, "0000000000000000");
        assert_eq!(
            gate.recheck(&wrong).unwrap_err(),
            "trial worker digest changed before execution"
        );
        assert!(!gate.token_issued());
        assert!(gate.operations().is_empty());
    }

    #[test]
    fn changed_worker_identity_is_refused_before_or_after_confirmation() {
        let mut gate = Gate::new(expected(), Operation::Spawn);
        let changed = identity("C:\\ProgramData\\lyon\\other.exe:vol:42:101", "ABCDEF0123456789");
        assert_eq!(gate.verify(&changed).unwrap_err(), "trial worker identity mismatch");
        assert!(!gate.token_issued());
        gate.confirm(true).unwrap_err();
        gate.execute(Operation::Spawn).unwrap_err();
        assert!(gate.operations().is_empty());

        let mut gate = Gate::new(expected(), Operation::Spawn);
        gate.verify(&expected()).unwrap();
        gate.confirm(true).unwrap();
        assert_eq!(
            gate.approve_handshake(true, &changed).unwrap_err(),
            "trial worker identity changed after confirmation"
        );
        assert!(!gate.token_issued());
        gate.execute(Operation::Spawn).unwrap_err();
        gate.execute(Operation::Export).unwrap_err();
        gate.execute(Operation::Apply).unwrap_err();
        assert!(gate.operations().is_empty());
    }

    #[test]
    fn digest_mismatch_is_refused_even_with_matching_key() {
        let mut gate = Gate::new(expected(), Operation::Spawn);
        let wrong = identity(&expected().key, "0000000000000000");
        assert_eq!(gate.verify(&wrong).unwrap_err(), "trial worker digest mismatch");
        assert!(!gate.token_issued());
        gate.confirm(true).unwrap_err();
        gate.execute(Operation::Spawn).unwrap_err();
        assert!(gate.operations().is_empty());
    }

    #[test]
    fn revoked_policy_refuses_handshake_and_grants_no_token() {
        let mut gate = Gate::new(expected(), Operation::Spawn);
        gate.verify(&expected()).unwrap();
        gate.confirm(true).unwrap();
        assert_eq!(
            gate.approve_handshake(false, &expected()).unwrap_err(),
            "trial policy revoked before handshake"
        );
        assert!(!gate.token_issued());
        gate.approve_handshake(true, &expected()).unwrap_err();
        for operation in [Operation::Spawn, Operation::Export, Operation::Apply] {
            gate.execute(operation).unwrap_err();
        }
        assert!(gate.operations().is_empty());
    }

    #[test]
    fn cancelled_confirmation_never_releases_an_execution_token() {
        let mut gate = Gate::new(expected(), Operation::Spawn);
        gate.verify(&expected()).unwrap();
        gate.confirm(false).unwrap();
        assert!(!gate.token_issued());
        gate.verify(&expected()).unwrap_err();
        gate.confirm(true).unwrap_err();
        gate.approve_handshake(true, &expected()).unwrap_err();
        for operation in [Operation::Spawn, Operation::Export, Operation::Apply] {
            gate.execute(operation).unwrap_err();
        }
        assert!(gate.operations().is_empty());

        let mut gate = Gate::new(expected(), Operation::Spawn);
        prepared(&mut gate);
        gate.cancel().unwrap();
        assert!(!gate.token_issued());
        gate.approve_handshake(true, &expected()).unwrap_err();
        for operation in [Operation::Spawn, Operation::Export, Operation::Apply] {
            gate.execute(operation).unwrap_err();
        }
        assert!(gate.operations().is_empty());
    }
}
