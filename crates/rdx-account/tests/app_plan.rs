//! The app plan's form (`docs/app-plans.md`): what a build accepts and what it turns away.

mod common;

use std::time::{Duration, SystemTime};

use common::{app_plan, channel, HOLDER, SEED};
use ed25519_dalek::SigningKey;
use rdx_account::{AppPlan, Tier};

/// Seed 0x07, channel 1, tier 2, end 1800000000, holder 00112233-4455-6677-8899-aabbccddeeff.
/// Signed with Node's Ed25519, not with dalek; the `app-plan` function's test holds the same.
const VECTOR: &str = "5244582d4150502d504c414e2f31000102000000006b49d20000112233445566778899aabbccddeeffcdb0596e706cf4618eea0e90b68e16dc3b5091baeeaa8aa74cb50f7c38b4525a179276eac902048b02cf8e5d9df1b7b736f25f7d484b09acd1faaf65c67aaa07";

fn key() -> ed25519_dalek::VerifyingKey {
    SigningKey::from_bytes(&SEED).verifying_key()
}

fn decode_hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
        .collect()
}

/// The shared vector verifies on the development channel only, and reads back as signed. The
/// tests' own signer writes the same bytes, so the layout here is the layout signed outside.
#[test]
fn the_shared_vector_verifies_on_its_channel_only() {
    let bytes = decode_hex(VECTOR);
    assert_eq!(bytes, app_plan(&SEED, 1, 2, 1_800_000_000, &HOLDER));
    let verified = AppPlan::verify(&bytes, &key());
    if rdx_protocol::CHANNEL == "development" {
        let plan = verified.expect("the vector");
        assert_eq!(plan.tier(), Tier::Unlimited);
        assert_eq!(
            plan.end(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
        );
        assert_eq!(plan.holder(), &HOLDER);
    } else {
        assert!(verified.is_err());
    }
}

/// Each is signed properly with the right key, so only the field named turns it away.
#[test]
fn a_plan_of_another_channel_or_an_unknown_tier_is_refused() {
    let end = 1_800_000_000;
    for tier in [1, 2] {
        assert!(AppPlan::verify(&app_plan(&SEED, channel(), tier, end, &HOLDER), &key()).is_ok());
    }
    for tier in [0, 3, 255] {
        let plan = app_plan(&SEED, channel(), tier, end, &HOLDER);
        assert!(AppPlan::verify(&plan, &key()).is_err(), "tier {tier}");
    }
    for other in (0..=u8::MAX).filter(|byte| *byte != channel()) {
        let plan = app_plan(&SEED, other, 1, end, &HOLDER);
        assert!(AppPlan::verify(&plan, &key()).is_err(), "channel {other}");
    }
}

/// Another key's signature, a changed byte and a length one off either way are each refused,
/// and a guest plan of the same key is no app plan, nor an app plan a guest plan.
#[test]
fn a_plan_not_signed_by_the_key_or_not_whole_is_refused() {
    let good = app_plan(&SEED, channel(), 1, 1_800_000_000, &HOLDER);
    let other = app_plan(&[0x08; 32], channel(), 1, 1_800_000_000, &HOLDER);
    assert!(AppPlan::verify(&other, &key()).is_err());
    let mut flipped = good.clone();
    flipped[20] ^= 1;
    assert!(AppPlan::verify(&flipped, &key()).is_err());
    let mut longer = good.clone();
    longer.push(0);
    for refused in [&good[..good.len() - 1], &longer[..], &[][..]] {
        assert!(
            AppPlan::verify(refused, &key()).is_err(),
            "{}",
            refused.len()
        );
    }
    let end = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let guest = rdx_guest_link::sign(end, &HOLDER, &SigningKey::from_bytes(&SEED)).unwrap();
    assert!(AppPlan::verify(&guest, &key()).is_err());
    assert!(rdx_guest_link::Plan::verify(&good, &key()).is_err());
}
