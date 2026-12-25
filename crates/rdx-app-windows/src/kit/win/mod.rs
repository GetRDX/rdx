//! The Windows edges of the kit: system looks, Direct2D drawing, UI Automation providers,
//! and the glue that feeds a window's messages to the kit.

mod appearance;
pub mod backdrop;
pub mod clipboard;
mod host;
mod icon;
mod paint;
mod uia;

pub use appearance::{enable_per_monitor_dpi, system_appearance};
pub use host::{Handled, Host};
pub use icon::app_icon;
pub use paint::Painter;
