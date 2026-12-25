//! The bridge's answers and events as the macOS app reads them: the fixtures under
//! `tests/fixtures/app_bridge` are read by this test and by the app's own
//! (`apps/macos/Tests/RDXAppTests/BridgeModelsTests.swift`), so a change of shape on either
//! side fails one of them.

use rdx_control::app_bridge::{Answer, Envelope, GuestEvent, JoinEvent, Request, VERSION};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::PathBuf;

fn fixture(name: &str) -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/app_bridge")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The fixture is a line the bridge writes: it reads, and writes back the same.
fn same_both_ways<T: Serialize + DeserializeOwned>(name: &str) {
    let value = fixture(name);
    let read: Envelope<T> = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("{name} does not read: {error}"));
    assert_eq!(read.v, VERSION, "{name}");
    assert_eq!(serde_json::to_value(&read).unwrap(), value, "{name}");
}

#[test]
fn every_answer_the_app_reads_has_the_bridges_shape() {
    for name in [
        "status_not_running.json",
        "status_running.json",
        "quick_status_running.json",
        "done.json",
        "refused.json",
        "pairing_code.json",
        "pairing_list.json",
        "guest_links.json",
        "account_plan.json",
        "account_plan_unknown.json",
        "update_check_newer.json",
        "update_check_current.json",
        "account_devices.json",
        "setting_not_confirmed.json",
        "not_changed.json",
        "hosting_done.json",
        "hosting_failed.json",
        "access_list.json",
        "access_list_none_allowed.json",
        "access_list_no_devices.json",
        "access_list_unread.json",
        "access_list_older.json",
    ] {
        same_both_ways::<Answer>(name);
    }
}

/// The lines the interface writes for a join. Requests are read by the bridge, so a
/// change of shape on the interface's side makes its join unreadable; this fails first.
#[test]
fn every_join_request_the_interface_writes_has_the_bridges_shape() {
    for name in [
        "join_tailscale.json",
        "join_tailscale_display.json",
        "join_tailscale_app.json",
        "join_pairing.json",
    ] {
        same_both_ways::<Request>(name);
    }
}

#[test]
fn every_join_event_the_interface_reads_has_the_bridges_shape() {
    for name in [
        "join_preparing.json",
        "join_launching.json",
        "join_handed_over.json",
        "join_failed_app_missing.json",
        "join_failed_pin_mismatch.json",
        "join_failed_not_allowed.json",
        "join_failed_unreachable.json",
        "join_failed_needs_pairing.json",
        "join_failed_timed_out.json",
        "join_failed_canceled.json",
        "join_failed_busy.json",
        "join_failed_unconfirmed.json",
        "join_failed_app_stream_locked.json",
        "join_failed_app_stream_unchecked.json",
        "join_failed_app_stream_unavailable.json",
        "join_failed_other.json",
    ] {
        same_both_ways::<JoinEvent>(name);
    }
}

#[test]
fn every_guest_event_the_app_reads_has_the_bridges_shape() {
    for name in [
        "event_note.json",
        "event_report.json",
        "event_ready.json",
        "event_ended.json",
    ] {
        same_both_ways::<GuestEvent>(name);
    }
}
