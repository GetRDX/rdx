//! `rdx-update-sign`: makes a channel's update signing key and signs its manifests.
//!
//!   rdx-update-sign generate --out KEY            a new key at KEY (made 0600, never over a file);
//!                                                 prints its public key, and nothing else
//!   rdx-update-sign public --key KEY              prints KEY's public key
//!   rdx-update-sign sign --key KEY MANIFEST [--out SIG]
//!                                                 writes MANIFEST's signature to SIG (a new file),
//!                                                 or prints it
//!   rdx-update-sign verify --public PUB MANIFEST SIG
//!                                                 exit 0 when SIG is PUB's key's signature of
//!                                                 MANIFEST, 1 when it is not, 2 when
//!                                                 PUB or SIG is not a key or a signature
//!
//! Any other failure exits 2. No private key is ever printed.
use rdx_update_sign::{read_limited, verify, PrivateKey, Unverified, MAX_MANIFEST_BYTES};
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "usage: rdx-update-sign generate --out KEY | public --key KEY | sign --key KEY MANIFEST [--out SIG] | verify --public PUB MANIFEST SIG";
/// A public key file or a signature file is one short line.
const MAX_LINE_FILE_BYTES: u64 = 1024;

enum Failure {
    /// The signature does not verify.
    NotVerified(String),
    Other(String),
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Self::Other(text)
    }
}

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match run(&words) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::NotVerified(text)) => {
            eprintln!("rdx-update-sign: {text}");
            ExitCode::from(1)
        }
        Err(Failure::Other(text)) => {
            eprintln!("rdx-update-sign: {text}");
            ExitCode::from(2)
        }
    }
}

fn run(words: &[&str]) -> Result<(), Failure> {
    match words {
        ["generate", "--out", key] => {
            let new = PrivateKey::generate()?;
            new.save_new(Path::new(key))?;
            print_line(&new.public_text()?)
        }
        ["public", "--key", key] => print_line(&PrivateKey::load(Path::new(key))?.public_text()?),
        ["sign", "--key", key, manifest] => {
            let signature = sign(key, manifest)?;
            print!("{signature}");
            Ok(())
        }
        ["sign", "--key", key, manifest, "--out", out] => {
            let signature = sign(key, manifest)?;
            write_new(&PathBuf::from(out), signature.as_bytes())
        }
        ["verify", "--public", public, manifest, signature] => {
            let public = read_limited(Path::new(public), MAX_LINE_FILE_BYTES)?;
            let public = String::from_utf8(public)
                .map_err(|_| "The public key file is not text.".to_owned())?;
            let manifest = read_limited(Path::new(manifest), MAX_MANIFEST_BYTES)?;
            let signature = read_limited(Path::new(signature), MAX_LINE_FILE_BYTES)?;
            verify(&public, &manifest, &signature).map_err(|unverified| match unverified {
                Unverified::NotSigned(text) => Failure::NotVerified(text),
                Unverified::Malformed(text) => Failure::Other(text),
            })?;
            print_line("verified")
        }
        _ => Err(Failure::Other(USAGE.into())),
    }
}

fn sign(key: &str, manifest: &str) -> Result<String, Failure> {
    let key = PrivateKey::load(Path::new(key))?;
    let manifest = read_limited(Path::new(manifest), MAX_MANIFEST_BYTES)?;
    Ok(key.sign(&manifest)?)
}

fn print_line(text: &str) -> Result<(), Failure> {
    writeln!(std::io::stdout(), "{text}")
        .map_err(|error| Failure::Other(format!("The output could not be written ({error}).")))
}

/// Writes `bytes` to `path`, which must not exist yet.
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(bytes));
    written.map_err(|error| {
        Failure::Other(format!(
            "The signature was not written to {} ({error}).",
            path.display()
        ))
    })
}
