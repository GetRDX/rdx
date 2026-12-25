//! Web Connect's connection password (`docs/web-connect.md`, "The connection password"): an
//! OPAQUE exchange between the page and the host, run after the grant and before the handshake,
//! whose session key becomes the handshake's pre-shared key.
//!
//! Only the host holds anything made from the password (its [`WebPasswordFile`]), and nothing on
//! the path can test a guess against what it sees: the account service and the relay carry the
//! exchange's messages and learn nothing from them. Each exchange tests one guess, so the host
//! counts every exchange it answers, before it answers. The page learns that the password was
//! wrong when it cannot finish; the host learns it from the third message, or from its absence.
//!
//! The exchange is bound to the grant it follows: a message of one exchange is of no use in
//! another session's.

use hkdf::Hkdf;
use opaque_ke::{
    argon2::{Algorithm, Argon2, Params, Version},
    ciphersuite::CipherSuite,
    ClientLogin, ClientLoginFinishParameters, ClientRegistration,
    ClientRegistrationFinishParameters, CredentialFinalization, CredentialRequest,
    CredentialResponse, ServerLogin, ServerLoginParameters, ServerRegistration, ServerSetup,
};
use rand08::rngs::OsRng;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The fewest and most characters a connection password may have, counted in bytes of UTF-8.
pub const MIN_WEB_PASSWORD: usize = 8;
pub const MAX_WEB_PASSWORD: usize = 256;

/// The one name the host's single password is registered under.
const CREDENTIAL: &[u8] = b"rdx-web-connect";
const CONTEXT: &[u8] = b"RDX-WEB-PASSWORD/1\0";
const PSK_INFO: &[u8] = b"RDX-WEB-PSK/1";

struct Suite;
impl CipherSuite for Suite {
    type OprfCs = opaque_ke::Ristretto255;
    type KeyExchange = opaque_ke::TripleDh<opaque_ke::Ristretto255, sha2::Sha512>;
    type Ksf = Argon2<'static>;
}

/// The LAN pairing's profile: 64 MiB, 3 passes. The page runs it once a connection.
fn ksf() -> Argon2<'static> {
    Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(65_536, 3, 1, None).expect("fixed Argon2id profile"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPasswordError {
    /// Fewer than [`MIN_WEB_PASSWORD`] or more than [`MAX_WEB_PASSWORD`] bytes.
    Length,
    /// A message that is not one of the exchange's.
    Message,
    /// The password was not the host's: the page could not finish, or the host's check of the
    /// page's last message failed.
    Wrong,
    /// No random numbers, or a step of the exchange failed.
    Crypto,
}

/// What the host keeps of its password: the OPAQUE server's keys and the password's record.
/// Neither is the password, and the record cannot be tested against a guess without the keys;
/// together they can, so the file is the owner's alone.
pub struct WebPasswordFile {
    setup: ServerSetup<Suite>,
    record: ServerRegistration<Suite>,
}

impl WebPasswordFile {
    /// The keys and the record, to be saved.
    pub fn to_bytes(&self) -> (Zeroizing<Vec<u8>>, Vec<u8>) {
        (
            Zeroizing::new(self.setup.serialize().to_vec()),
            self.record.serialize().to_vec(),
        )
    }

    pub fn from_bytes(setup: &[u8], record: &[u8]) -> Result<Self, WebPasswordError> {
        Ok(Self {
            setup: ServerSetup::deserialize(setup).map_err(|_| WebPasswordError::Message)?,
            record: ServerRegistration::deserialize(record)
                .map_err(|_| WebPasswordError::Message)?,
        })
    }
}

fn check_length(password: &[u8]) -> Result<(), WebPasswordError> {
    if (MIN_WEB_PASSWORD..=MAX_WEB_PASSWORD).contains(&password.len()) {
        Ok(())
    } else {
        Err(WebPasswordError::Length)
    }
}

/// Makes the host's file for `password`, on the host: both halves of the registration run here,
/// and the password goes nowhere else.
pub fn register_web_password(password: &[u8]) -> Result<WebPasswordFile, WebPasswordError> {
    check_length(password)?;
    let setup = ServerSetup::<Suite>::new(&mut OsRng);
    let start = ClientRegistration::<Suite>::start(&mut OsRng, password)
        .map_err(|_| WebPasswordError::Crypto)?;
    let response = ServerRegistration::start(&setup, start.message, CREDENTIAL)
        .map_err(|_| WebPasswordError::Crypto)?;
    let finish = start
        .state
        .finish(
            &mut OsRng,
            password,
            response.message,
            ClientRegistrationFinishParameters::new(Default::default(), Some(&ksf())),
        )
        .map_err(|_| WebPasswordError::Crypto)?;
    Ok(WebPasswordFile {
        setup,
        record: ServerRegistration::finish(finish.message),
    })
}

/// The exchange's context: the grant it follows.
fn context(grant: &[u8]) -> Vec<u8> {
    let mut out = CONTEXT.to_vec();
    out.extend_from_slice(&Sha256::digest(grant));
    out
}

fn psk(session_key: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, session_key)
        .expand(PSK_INFO, out.as_mut())
        .expect("32 bytes is a valid HKDF-SHA256 length");
    out
}

/// The page's side, between its first message and the host's answer.
pub struct PagePasswordLogin {
    state: ClientLogin<Suite>,
    password: Zeroizing<Vec<u8>>,
}

impl PagePasswordLogin {
    /// Starts with the password typed: the first message, for the host.
    pub fn start(password: &[u8]) -> Result<(Self, Vec<u8>), WebPasswordError> {
        check_length(password)?;
        let start = ClientLogin::<Suite>::start(&mut OsRng, password)
            .map_err(|_| WebPasswordError::Crypto)?;
        Ok((
            Self {
                state: start.state,
                password: Zeroizing::new(password.to_vec()),
            },
            start.message.serialize().to_vec(),
        ))
    }

    /// Takes the host's answer: the last message, for the host, and the handshake's pre-shared
    /// key. [`WebPasswordError::Wrong`] when the password is not the host's (or the answer is
    /// not this host's).
    pub fn finish(
        self,
        answer: &[u8],
        grant: &[u8],
    ) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), WebPasswordError> {
        let response = CredentialResponse::<Suite>::deserialize(answer)
            .map_err(|_| WebPasswordError::Message)?;
        let context = context(grant);
        let finish = self
            .state
            .finish(
                &mut OsRng,
                &self.password,
                response,
                ClientLoginFinishParameters::new(Some(&context), Default::default(), Some(&ksf())),
            )
            .map_err(|_| WebPasswordError::Wrong)?;
        Ok((
            finish.message.serialize().to_vec(),
            psk(&finish.session_key),
        ))
    }
}

/// The host's side, between its answer and the page's last message.
pub struct HostPasswordLogin {
    state: ServerLogin<Suite>,
    context: Vec<u8>,
}

impl HostPasswordLogin {
    /// Answers the page's first message. The caller has counted this exchange as a try already:
    /// the answer lets the page test its guess.
    pub fn start(
        file: &WebPasswordFile,
        request: &[u8],
        grant: &[u8],
    ) -> Result<(Self, Vec<u8>), WebPasswordError> {
        let request = CredentialRequest::<Suite>::deserialize(request)
            .map_err(|_| WebPasswordError::Message)?;
        let context = context(grant);
        let parameters = ServerLoginParameters {
            context: Some(&context),
            identifiers: Default::default(),
        };
        let start = ServerLogin::start(
            &mut OsRng,
            &file.setup,
            Some(file.record.clone()),
            request,
            CREDENTIAL,
            parameters,
        )
        .map_err(|_| WebPasswordError::Crypto)?;
        Ok((
            Self {
                state: start.state,
                context,
            },
            start.message.serialize().to_vec(),
        ))
    }

    /// Checks the page's last message: the handshake's pre-shared key where the page knew the
    /// password.
    pub fn finish(self, finalization: &[u8]) -> Result<Zeroizing<[u8; 32]>, WebPasswordError> {
        let finalization = CredentialFinalization::<Suite>::deserialize(finalization)
            .map_err(|_| WebPasswordError::Message)?;
        let parameters = ServerLoginParameters {
            context: Some(&self.context),
            identifiers: Default::default(),
        };
        let finish = self
            .state
            .finish(finalization, parameters)
            .map_err(|_| WebPasswordError::Wrong)?;
        Ok(psk(&finish.session_key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &[u8] = b"correct horse";
    const GRANT: &[u8] = b"a grant's bytes";

    type PageEnd = Result<(Vec<u8>, Zeroizing<[u8; 32]>), WebPasswordError>;

    fn exchange(
        file: &WebPasswordFile,
        typed: &[u8],
        page_grant: &[u8],
    ) -> (PageEnd, HostPasswordLogin) {
        let (page, request) = PagePasswordLogin::start(typed).unwrap();
        let (host, answer) = HostPasswordLogin::start(file, &request, GRANT).unwrap();
        (page.finish(&answer, page_grant), host)
    }

    /// Both sides come out of an exchange with the right password holding the same key, and a
    /// saved file works as the one it was made from.
    #[test]
    fn the_right_password_gives_both_sides_one_key() {
        let made = register_web_password(PASSWORD).unwrap();
        let (setup, record) = made.to_bytes();
        let file = WebPasswordFile::from_bytes(&setup, &record).unwrap();
        let (page, host) = exchange(&file, PASSWORD, GRANT);
        let (last, page_key) = page.unwrap();
        let host_key = host.finish(&last).unwrap();
        assert_eq!(*page_key, *host_key);
        assert_ne!(*page_key, crate::NO_PASSWORD);
    }

    /// A wrong password is found out on the page, and a last message made anyway is refused by
    /// the host.
    #[test]
    fn a_wrong_password_finishes_on_neither_side() {
        let file = register_web_password(PASSWORD).unwrap();
        let (page, host) = exchange(&file, b"correct horsf", GRANT);
        assert_eq!(page.err(), Some(WebPasswordError::Wrong));
        // A page that sends something in its place does not get in.
        let (other_page, other_host) = exchange(&file, PASSWORD, GRANT);
        let (last, _) = other_page.unwrap();
        drop(other_host);
        let (_, fresh_host) = exchange(&file, PASSWORD, GRANT);
        assert_eq!(
            fresh_host.finish(&last).err(),
            Some(WebPasswordError::Wrong)
        );
        assert!(host.finish(&[0; 64]).is_err());
    }

    /// An exchange made for one grant does not finish under another.
    #[test]
    fn an_exchange_is_bound_to_its_grant() {
        let file = register_web_password(PASSWORD).unwrap();
        let (page, _) = exchange(&file, PASSWORD, b"another grant");
        assert_eq!(page.err(), Some(WebPasswordError::Wrong));
    }

    #[test]
    fn a_password_too_short_or_too_long_is_refused() {
        assert!(matches!(
            register_web_password(b"seven!!"),
            Err(WebPasswordError::Length)
        ));
        assert!(matches!(
            PagePasswordLogin::start(&[b'a'; MAX_WEB_PASSWORD + 1]),
            Err(WebPasswordError::Length)
        ));
        assert!(register_web_password(&[b'a'; MIN_WEB_PASSWORD]).is_ok());
    }
}
