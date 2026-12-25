//! Account plan and guest-link entitlement reader for [`super::OpsClient`].

use std::time::SystemTime;

use rdx_account::{GuestUsage, Lock, Tier};
use rdx_control::app_bridge::{
    AccountPlan, FeatureAccess, GuestUsage as UsageState, PlanTier, PremiumFeature,
};
use rdx_words::app_bridge as words;

/// Queries the account service for plan tier and guest-link usage (blocks up to ~15 s).
pub fn read() -> AccountPlan {
    let account = crate::auth_cmd::account();
    let now = SystemTime::now();
    let plan = account
        .as_ref()
        .map_err(|lock| *lock)
        .and_then(|account| account.plan(now))
        .map(|plan| plan.tier());
    let usage = match (&account, plan) {
        (Ok(account), Ok(_) | Err(Lock::NoPlan)) => account.guest_usage(now).ok(),
        _ => None,
    };
    answer(plan, usage)
}

fn answer(plan: Result<Tier, Lock>, usage: Option<GuestUsage>) -> AccountPlan {
    let tier = match plan {
        Ok(Tier::Standard) => PlanTier::Standard,
        Ok(Tier::Unlimited) => PlanTier::Unlimited,
        Err(Lock::NoPlan) => PlanTier::Free,
        Err(_) => PlanTier::Unknown,
    };
    let lines = match plan {
        Ok(_) | Err(Lock::NoPlan) => Vec::new(),
        Err(lock) => vec![why(lock).to_owned()],
    };
    let app_features = plan.is_ok();
    let guest_links = usage.as_ref().is_some_and(|usage| {
        let subscription = usage.entitled
            && usage
                .cap_bytes
                .is_some_and(|cap| usage.fair_use || usage.used_bytes < cap);
        subscription || usage.passes >= 1
    });
    let feature = |feature, unlocked| FeatureAccess { feature, unlocked };
    AccountPlan {
        tier,
        lines,
        usage: usage.map(|usage| UsageState {
            used_bytes: usage.used_bytes,
            cap_bytes: usage.cap_bytes,
            fair_use: usage.fair_use,
            period_ends_at: usage.period_ends_at,
            passes: usage.passes,
        }),
        features: vec![
            feature(PremiumFeature::AppStreaming, app_features),
            feature(PremiumFeature::GuestLinks, guest_links),
        ],
    }
}

fn why(lock: Lock) -> &'static str {
    match lock {
        Lock::SignedOut => words::PLAN_SIGNED_OUT,
        Lock::SignInEnded => words::PLAN_SIGN_IN_ENDED,
        Lock::NoService => words::PLAN_NO_SERVICE,
        Lock::Unreachable => rdx_words::account::UNREACHABLE,
        Lock::Unchecked => words::PLAN_UNCHECKED,
        Lock::NoPlan => rdx_words::account::NO_PLAN,
    }
}
