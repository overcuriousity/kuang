use std::marker::PhantomData;
use std::time::Duration;

use landlock::{
    ABI, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus, Scope,
};
use rustix::io::Errno;
use rustix::process::{Pid, Signal};

use super::policy::kernel_abi;

const NOT_APPLIED: &str = "The sandbox could not be applied in full, so nothing was run.";

/// Proof that this thread, and everything it starts from now on, can signal nothing outside itself.
/// Only `enter` makes one, and the pointer keeps it on the thread it is true for.
pub struct Domain(PhantomData<*const ()>);

impl Domain {
    /// None means that the kernel is too old for signal domains.
    pub fn enter() -> Result<Option<Self>, String> {
        if kernel_abi() < ABI::V6 {
            return Ok(None);
        }
        // Without the domain, `kill` would end every program of the user, so its effect is tried on the
        // server. A server that has ended proves nothing: its successor as parent may refuse signals anyway.
        let server = rustix::process::getppid().ok_or(NOT_APPLIED)?;
        let before = rustix::process::test_kill_process(server);
        let enforced = restrict().map_err(|e| format!("The sandbox could not be applied: {e}."))?;
        let after = rustix::process::test_kill_process(server);
        let same = rustix::process::getppid() == Some(server);
        if enforced && same && proven(before, after) { Ok(Some(Self(PhantomData))) } else { Err(NOT_APPLIED.into()) }
    }

    /// Kills everything else in the domain and returns once all of it is gone. The kernel lets no process
    /// fork during the call, so it does not matter how fast a command forks or how busy the machine is.
    pub fn kill(&self, all_reaped: impl Fn() -> bool) {
        loop {
            // This is kill(-1): every process that this one may signal, except itself.
            let _ = rustix::process::kill_process_group(Pid::INIT, Signal::KILL);
            if all_reaped() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn proven(before: Result<(), Errno>, after: Result<(), Errno>) -> bool {
    before.is_ok() && after == Err(Errno::PERM)
}

fn restrict() -> Result<bool, Box<dyn std::error::Error>> {
    // Every domain forbids moving files to another folder unless it handles and allows that right.
    // Here it is allowed everywhere, and the command's own domain decides.
    let status = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::Refer)?
        .scope(Scope::Signal)?
        .create()?
        .add_rule(PathBeneath::new(PathFd::new("/")?, AccessFs::Refer))?
        .restrict_self()?;
    Ok(status.ruleset == RulesetStatus::FullyEnforced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_signal_that_worked_before_proves_the_domain() {
        assert!(proven(Ok(()), Err(Errno::PERM)));
        assert!(!proven(Err(Errno::PERM), Err(Errno::PERM)));
        assert!(!proven(Err(Errno::SRCH), Err(Errno::SRCH)));
        assert!(!proven(Ok(()), Err(Errno::SRCH)));
        assert!(!proven(Ok(()), Ok(())));
    }
}
