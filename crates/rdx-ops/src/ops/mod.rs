//! What RDX does, as functions that return typed results and print nothing: the start of the
//! shared operations layer (`rdx-ops` in the GUI and CLI design). The app bridge calls them in
//! its own process instead of running a second `rdx`, and each surface words their results
//! itself (the apps from `rdx-words`). The CLI's commands move onto them one by one.

pub mod host;
pub mod setting;
