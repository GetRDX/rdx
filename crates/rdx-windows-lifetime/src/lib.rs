#[cfg(target_os = "windows")]
mod windowless;
#[cfg(target_os = "windows")]
mod windows_job;

#[cfg(target_os = "windows")]
pub use windowless::{detached_windowless_command, windowless_command};

#[cfg(target_os = "windows")]
pub use windows_job::{
    job_around, spawn_breaking_away, spawn_outside, BreakawayError, JobAround, JobChild,
    JobPlacement, Launch, LaunchMode, Started,
};
