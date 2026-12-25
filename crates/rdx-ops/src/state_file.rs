//! The shared small private state files.

pub use rdx_devices::state_file::{read, replace};

#[cfg(any(test, feature = "test-support"))]
pub use rdx_devices::state_file::test_support;
