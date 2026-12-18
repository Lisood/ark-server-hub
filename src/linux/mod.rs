//! Linux host adapters (LINUX_RELEASE_PLAN.md, PR 4): file identity and publication on descriptors,
//! file leases, root markers, the Linux secret sealer, systemd notifications, process identity and
//! the game unit's cgroup.
//! Raw OS error numbers stay inside these modules.

pub mod cgroup;
pub mod fs;
pub mod game;
pub(crate) mod game_probe;
pub mod lease;
pub mod notify;
pub mod process;
pub mod roots;
pub mod runner;
pub mod sealer;
pub mod weight;
