//! Waiting for another vCPU, as the other monitor's `lock` asks for it. Nothing here tells which vCPUs the host runs, so
//! waiters spin.

/// What a vCPU leaves in a lock it holds. All go by one name here, for which nobody concludes who it is: with any other, whoever waits
/// would take the holder for himself.
pub(crate) fn name() -> u32 {
    regret::locks::ANYBODY
}

/// One turn of a loop that waits for a lock.
#[expect(clippy::disallowed_methods, reason = "it is the turn")]
pub(crate) fn pause_for_holder(_: u32) {
    core::hint::spin_loop();
}

/// Such a wait is over. Nobody tells of them here.
pub(crate) fn waited(_: &regret::locks::Waited) {}
