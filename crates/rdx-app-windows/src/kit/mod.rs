//! The drawn kit: a small set of controls (button, toggle, slider, static text) and surfaces
//! (the pill and the rounded panel), and a UI Automation provider per drawn control.
//!
//! The kit knows nothing of sessions or devices, and holds no sentences: every name and
//! label comes from the caller (from `rdx-words`). Everything that decides something is
//! plain Rust that runs without a window: the state machines of the controls, layout in
//! device-independent units and its pixels at any scale, hit-testing, the Tab order, the
//! automation tree and the events it raises. The Win32, Direct2D and UI Automation edges
//! (`win`, Windows only) translate messages in, execute drawing operations and answer
//! clients from a snapshot of the tree.
//!
//! The threading rule: the kit and its controls belong to the UI thread. UI Automation
//! calls providers from its own threads, so providers never touch them. They read an
//! immutable [`Snapshot`] that the UI thread publishes after every change, and a client's
//! request to act is queued for the UI thread. `win::uia` has the details.

mod automation;
mod button;
mod control;
mod draw;
mod geometry;
mod input;
mod meter;
mod slider;
mod text;
mod theme;
mod tree;

#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod tests;

pub use automation::{
    diff, Action, ActionError, AutomationEvent, ControlId, ControlType, ElementData, ElementRef,
    Patterns, Property, PropertyValue, RangeState, Snapshot, StructureChange, ToggleState,
};
pub use button::ToggleRole;
pub use control::{Content, Interaction, Shape, Signal, Tone, VisualState};
pub use draw::{Align, DrawOp, Face, TextStyle, Weight};
pub use geometry::{PxPoint, PxRect, Rect, Scale};
pub use input::{Key, KeyEvent, KeyPhase, Modifiers, PointerEvent};
pub use meter::BadgeTone;
pub use slider::SliderRange;
pub use text::{PanelShape, TextRole, AMBER, SHADOW_REACH};
pub use theme::{
    Density, GridColors, GridLook, GridRole, GridSizes, GridType, HighContrastColors, Metrics,
    Palette, Rgba, Scheme, SystemAppearance, Theme, Variant,
};
pub use tree::{
    ButtonSpec, DotSpec, Flush, HostAction, Keyed, Kit, KitError, KitEvent, MeterSpec, PanelSpec,
    SliderSpec, TabPolicy, TextSpec, ToggleSpec,
};
