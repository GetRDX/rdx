//! A plan for one guest link, asked of billing's `issue-plan` with the signed-in RDX account:
//! `rdx host guest` and `/host guest` without `--plan`. A new usage key is made for each plan
//! and only its public half is sent. The plan bundle is held in memory only, wiped when it is
//! dropped, and never written or logged; nor is the access token.

use std::time::{Duration, SystemTime};

use rdx_account::{Account, Feature, Lock};
use rdx_guest_link::{bundle, issue_plan, IssueError, UsageKey, SIGNED_OUT};
use rdx_words::guest as words;
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

/// How much longer than its link a plan is asked to last, for the time between the plan's
/// issue and the host's mint. The issuer holds every plan to a day all the same.
const PLAN_MARGIN: Duration = Duration::from_secs(60);

/// A plan bundle for a link of `seconds` from `issuer`, asked with `account`'s access token.
/// A token the issuer turns down is renewed once and the plan asked again. `sign_in` is the
/// command that signs in where the sentence is read. Blocks.
pub(crate) fn fetch(
    account: &Account,
    issuer: &str,
    seconds: u64,
    sign_in: &str,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let locked = |lock: Lock| lock.owner_sentence(Feature::GuestLinks, sign_in);
    let mut seed = Zeroizing::new([0u8; 32]);
    SystemRandom::new()
        .fill(&mut seed[..])
        .map_err(|_| words::RANDOM_FAILED.to_owned())?;
    let usage = UsageKey::from_seed(&seed);
    let ends = SystemTime::now() + Duration::from_secs(seconds) + PLAN_MARGIN;
    let token = account.access_token(SystemTime::now()).map_err(locked)?;
    let issued = match issue_plan(issuer, &token, &usage, Some(ends)) {
        Err(IssueError::Refused(code)) if code == SIGNED_OUT => {
            let token = account
                .renewed_access_token(SystemTime::now())
                .map_err(locked)?;
            issue_plan(issuer, &token, &usage, Some(ends))
        }
        first => first,
    };
    issued
        .map(|issued| bundle(&issued.plan, &seed))
        .map_err(|error| refused(&error, sign_in))
}

/// The owner's sentence for a plan the issuer did not give.
fn refused(error: &IssueError, sign_in: &str) -> String {
    match error {
        IssueError::Refused(code) => match code.as_str() {
            SIGNED_OUT => words::account_sign_in_ended(sign_in),
            "unentitled" => words::PLAN_UNENTITLED.to_owned(),
            "capped" => words::PLAN_CAPPED.to_owned(),
            code => words::plan_refused(code),
        },
        IssueError::Address => words::PLAN_TOOL_ISSUER_ADDRESS.to_owned(),
        IssueError::Failed => words::PLAN_UNREACHABLE.to_owned(),
    }
}

/// The billing functions the tests stand up on 127.0.0.1, which the guest-link crate's own
/// tests use too.
#[cfg(test)]
#[path = "../../../rdx-guest-link/tests/fake_http/mod.rs"]
mod fake_http;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use ed25519_dalek::SigningKey;
    use rdx_account::Service;
    use rdx_devices::state_file::test_support::TempDir;
    use rdx_guest_link::{sign, PlanFile};
    use rdx_words::guest as words;
    use serde_json::{json as body, Value};

    use super::fake_http::{json, text, FakeHttp, Reply};
    use super::*;

    const LOGIN: &str = "rdx auth login";
    const EMAIL: &str = "owner@example.com";
    const WAIT: Duration = Duration::from_secs(5);
    const NONE_MORE: Duration = Duration::from_millis(100);

    /// The account service: any sign-in code gives `access-1`, a refresh gives `access-2`.
    fn account_service() -> FakeHttp {
        FakeHttp::start(Arc::new(|sent: &Value| {
            let access = if sent.get("refresh_token").is_some() {
                "access-2"
            } else {
                "access-1"
            };
            json(
                200,
                body!({
                    "access_token": access,
                    "token_type": "bearer",
                    "expires_in": 3600,
                    "refresh_token": format!("refresh-of-{access}"),
                    "user": { "id": "00112233-4455-6677-8899-aabbccddeeff", "email": EMAIL },
                }),
            )
        }))
    }

    /// An account of `service` in `dir`, signed in unless `is_signed_in` says otherwise.
    fn account(service: &FakeHttp, dir: &TempDir, is_signed_in: bool) -> Account {
        let url = format!("http://{}", service.address);
        let service = Service::new(&url, "sb_publishable_test-key").expect("a loopback service");
        let key = SigningKey::from_bytes(&[0x07; 32]).verifying_key();
        let account = Account::new(dir.0.clone(), service, key);
        if is_signed_in {
            let now = SystemTime::now();
            account.sign_in(EMAIL, "123456", now).expect("signed in");
        }
        account
    }

    fn plan() -> Vec<u8> {
        let end = SystemTime::now() + Duration::from_secs(3600);
        sign(end, &[7; 16], &SigningKey::from_bytes(&[0x11; 32])).expect("sign")
    }

    fn issued(plan: Vec<u8>) -> Reply {
        let kind = ("x-rdx-plan-kind".to_owned(), "pass".to_owned());
        Reply::Status(200, vec![kind], plan)
    }

    /// How the issuer answers one call, given the plan it would issue.
    type Answer = fn(Vec<u8>) -> Reply;

    /// An issuer that answers its calls in turn with `answers`, the last one from then on.
    fn issuer(answers: Vec<Answer>, plan: Vec<u8>) -> FakeHttp {
        let calls = AtomicUsize::new(0);
        FakeHttp::start(Arc::new(move |_: &Value| {
            let call = calls.fetch_add(1, Ordering::SeqCst).min(answers.len() - 1);
            answers[call](plan.clone())
        }))
    }

    /// The plan comes back as a bundle with the private half of the key whose public half
    /// was sent, asked with the account's token for a plan that ends with the link.
    #[test]
    fn a_plan_is_asked_with_the_accounts_token_and_bundled_with_its_usage_key() {
        let service = account_service();
        let dir = TempDir::new();
        let account = account(&service, &dir, true);
        let plan = plan();
        let issuer = issuer(vec![issued], plan.clone());
        let bundle = fetch(&account, &issuer.url(), 600, LOGIN).expect("a plan");
        let asked = issuer.next(WAIT).expect("the issuer was asked");
        assert_eq!(asked.authorization.as_deref(), Some("Bearer access-1"));
        let sent = asked.body.as_object().expect("an object");
        assert_eq!(sent.keys().collect::<Vec<_>>(), ["ends_at", "usage_key"]);
        let file = PlanFile::read(&bundle).expect("a bundle");
        assert_eq!(file.plan(), plan.as_slice());
        let usage = file.usage().expect("its usage key");
        assert_eq!(asked.body["usage_key"], usage.public_text());
    }

    /// A token the issuer turns down, as its gateway does an expired one, is renewed once and
    /// the plan asked again with the new one; a second refusal ends the sign-in.
    #[test]
    fn a_token_the_issuer_turns_down_is_renewed_once_and_asked_again() {
        fn turned_down(_: Vec<u8>) -> Reply {
            json(401, body!({ "code": 401, "message": "Invalid JWT" }))
        }
        let service = account_service();
        let dir = TempDir::new();
        let account = account(&service, &dir, true);
        let issuer = issuer(vec![turned_down, issued], plan());
        assert!(fetch(&account, &issuer.url(), 600, LOGIN).is_ok());
        let tokens: Vec<_> = [issuer.next(WAIT), issuer.next(WAIT)]
            .into_iter()
            .map(|asked| asked.and_then(|asked| asked.authorization))
            .collect();
        let expected = ["Bearer access-1", "Bearer access-2"].map(|token| Some(token.to_owned()));
        assert_eq!(tokens, expected);

        let never = self::issuer(vec![turned_down], plan());
        assert_eq!(
            fetch(&account, &never.url(), 600, LOGIN),
            Err(words::account_sign_in_ended(LOGIN))
        );
        assert!(never.next(WAIT).is_some() && never.next(WAIT).is_some());
        assert!(never.next(NONE_MORE).is_none(), "one renewal, one retry");
    }

    /// No sign-in asks no issuer, and the issuer's refusals are said in the owner's words.
    #[test]
    fn a_signed_out_account_and_the_issuers_refusals_are_said_in_the_owners_words() {
        let service = account_service();
        let dir = TempDir::new();
        let signed_out = account(&service, &dir, false);
        let unasked = issuer(vec![issued], plan());
        assert_eq!(
            fetch(&signed_out, &unasked.url(), 600, LOGIN),
            Err(words::account_signed_out(LOGIN))
        );
        assert!(unasked.next(NONE_MORE).is_none());

        let signed_in = account(&service, &dir, true);
        let refusals: [(Answer, String); 4] = [
            (
                |_| json(403, body!({ "error": "unentitled" })),
                words::PLAN_UNENTITLED.to_owned(),
            ),
            (
                |_| json(409, body!({ "error": "capped" })),
                words::PLAN_CAPPED.to_owned(),
            ),
            (
                |_| json(500, body!({ "error": "unavailable" })),
                words::plan_refused("unavailable"),
            ),
            (
                |_| text(502, "<html>Bad gateway</html>"),
                words::PLAN_UNREACHABLE.to_owned(),
            ),
        ];
        for (answer, sentence) in refusals {
            let refusing = issuer(vec![answer], plan());
            assert_eq!(
                fetch(&signed_in, &refusing.url(), 600, LOGIN),
                Err(sentence)
            );
        }
    }
}
