//! A session's quality controls (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`):
//! what the core decides of them beside the facade's calls.
//!
//! [`notice`] says when the poor-connection notice is shown, [`sender`] when a
//! QUALITY_REQUEST goes out, [`status`] where quality stands, and [`store`] what is
//! remembered for a host. The session's thread (`run.rs`) and the facade's calls
//! (`shared.rs`) drive them.

pub(crate) mod notice;
pub(crate) mod sender;
pub(crate) mod status;
pub(crate) mod store;
