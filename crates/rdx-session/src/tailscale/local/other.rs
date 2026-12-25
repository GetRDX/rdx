//! The local-API endpoint of Tailscale on every other platform (the Tailscale integration
//! design, §4.2 and §4.3).
//!
//! Linux selects no endpoint yet, so its command-line program is asked, found by the lookup's
//! rule (`tailscale/lookup.rs`). A platform with no system Tailscale to ask has no backend at
//! all, and a host role cannot be built there.
//!
//! No endpoint is selected yet, so the lookup goes on to the command-line program.

use super::ApiEndpoint;

pub(super) fn api_endpoint() -> ApiEndpoint {
    ApiEndpoint::NotSelected
}
