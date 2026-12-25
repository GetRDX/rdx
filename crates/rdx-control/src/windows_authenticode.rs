//! Windows control-pipe caller Authenticode verification for `Message::GuestLinkOpen`.
//!
//! When the running Windows host executable carries a valid Authenticode signature, only a local
//! caller whose own running executable passes `WinVerifyTrust` and matches the host's publisher
//! (exact leaf certificate SHA-256, or a CA-issued trusted-root chain with identical root CA
//! SHA-256 and non-empty DER Subject DN SHA-256 to accommodate Azure Artifact Signing's 3-day
//! rotating leaf certificates) may request a guest link. An unsigned development host (`WinVerifyTrust`
//! returning `TRUST_E_NOSIGNATURE` with `GetLastError() == TRUST_E_NOSIGNATURE`) leaves admission
//! to the pipe's account/session/integrity checks; any verification error on the host itself fails
//! closed with [`GuestOpenRefusal::NoHostTeam`].
//!
//! The pure policy, WinTrust status classification, DER Subject fingerprinting, and NT image-path
//! matching live unconditionally here so every platform's tests exercise them directly.

#![cfg_attr(not(windows), allow(dead_code))]

use crate::guest::GuestOpenRefusal;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// `TRUST_E_NOSIGNATURE` (`0x800B0100`) as an `HRESULT` (`i32`) returned by `WinVerifyTrust`.
pub(crate) const TRUST_E_NOSIGNATURE_HR: i32 = 0x800B_0100_u32 as i32;
/// `TRUST_E_NOSIGNATURE` (`0x800B0100`) as a Win32 error (`u32`) returned by `GetLastError()`.
pub(crate) const TRUST_E_NOSIGNATURE_ERR: u32 = 0x800B_0100_u32;

#[cfg(windows)]
const _: () =
    assert!(TRUST_E_NOSIGNATURE_HR == windows_sys::Win32::Foundation::TRUST_E_NOSIGNATURE);

/// Classification of a `WinVerifyTrust` return value paired with the thread's immediate
/// `GetLastError()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifyStatus {
    Trusted,
    Unsigned,
    UntrustedOrError,
}

/// Classifies `WinVerifyTrust`'s `(status, last_error)` pair.
///
/// Per Microsoft's `WinVerifyTrust` specification, `TRUST_E_NOSIGNATURE` indicates a genuinely
/// unsigned file **only** when `GetLastError()` is also `TRUST_E_NOSIGNATURE` (and `SetLastError(0)`
/// ran immediately before `WinVerifyTrust`). Any other `last_error` (e.g. `TRUST_E_BAD_DIGEST`,
/// `TRUST_E_SUBJECT_FORM_UNKNOWN`, `TRUST_E_PROVIDER_UNKNOWN`, `CRYPT_E_FILE_ERROR`, or `0`)
/// indicates a malformed signature, unreadable file, or provider error and fails closed.
pub(crate) fn classify_verify_status(status: i32, last_error: u32) -> VerifyStatus {
    if status == 0 {
        VerifyStatus::Trusted
    } else if status == TRUST_E_NOSIGNATURE_HR && last_error == TRUST_E_NOSIGNATURE_ERR {
        VerifyStatus::Unsigned
    } else {
        VerifyStatus::UntrustedOrError
    }
}

/// Computes the SHA-256 fingerprint of a non-empty DER-encoded X.509 `Name` (`SEQUENCE`) blob.
/// Rejects empty, malformed, empty-SEQUENCE (`[0x30, 0x00]`), truncated, or oversized (`> 64 KiB`)
/// inputs so two degenerate certificates with empty subjects can never match.
pub(crate) fn subject_fingerprint(subject_der: &[u8]) -> Option<[u8; 32]> {
    if subject_der.len() <= 2 || subject_der.len() > 64 * 1024 || subject_der[0] != 0x30 {
        return None;
    }
    let (header_len, content_len) = match subject_der[1] {
        0x00 => return None,
        len if len < 0x80 => (2usize, usize::from(len)),
        0x81 if subject_der.len() >= 3 => {
            let len = usize::from(subject_der[2]);
            if len < 0x80 {
                return None;
            }
            (3usize, len)
        }
        0x82 if subject_der.len() >= 4 => {
            let len = u16::from_be_bytes([subject_der[2], subject_der[3]]) as usize;
            if len <= 0xFF {
                return None;
            }
            (4usize, len)
        }
        _ => return None,
    };
    if content_len == 0 || header_len.checked_add(content_len) != Some(subject_der.len()) {
        return None;
    }
    Some(Sha256::digest(subject_der).into())
}

/// Cryptographic publisher identity extracted from a `WinVerifyTrust`-validated certificate chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SignerIdentity {
    pub(crate) leaf_sha256: [u8; 32],
    pub(crate) root_sha256: [u8; 32],
    pub(crate) subject_sha256: Option<[u8; 32]>,
    pub(crate) trusted_root_chain: bool,
}

impl SignerIdentity {
    /// Whether `self` and `other` represent the same Authenticode publisher:
    /// - Exact leaf certificate SHA-256 match (handles single-cert and same-cert builds), OR
    /// - Both chains terminate in an OS-trusted non-test, non-cyclic root CA (`chain_len >= 2`,
    ///   `fTrustedRoot != 0`, `fSelfSigned == 0` on leaf, `fTestCert == 0` and `fIsCyclic == 0`
    ///   across the entire chain, and `leaf_sha256 != root_sha256`) with identical root CA
    ///   SHA-256 and identical non-empty DER Subject DN SHA-256 (supports Azure Artifact Signing's
    ///   3-day rotating leaf certificates while blocking other publishers, OS binaries, and rogue
    ///   roots).
    pub(crate) fn matches(&self, other: &Self) -> bool {
        if bool::from(self.leaf_sha256.ct_eq(&other.leaf_sha256)) {
            return true;
        }
        if !(self.trusted_root_chain && other.trusted_root_chain) {
            return false;
        }
        match (self.subject_sha256, other.subject_sha256) {
            (Some(a), Some(b)) => {
                bool::from(self.root_sha256.ct_eq(&other.root_sha256) & a.ct_eq(&b))
            }
            _ => false,
        }
    }
}

/// Result of inspecting an executable's Authenticode signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignerProbe {
    Signed(SignerIdentity),
    Unsigned,
    Error,
}

/// Decides whether a `GuestLinkOpen` caller may ask this host for a guest link.
///
/// `caller` is evaluated lazily only when `host` is [`SignerProbe::Signed`]:
/// - Unsigned host (development builds): allowed without inspecting the caller.
/// - Host inspection error: fails closed with [`GuestOpenRefusal::NoHostTeam`] without inspecting
///   the caller.
/// - Signed host: caller must be validly signed by a matching publisher, else refused with
///   [`GuestOpenRefusal::NotRdxCli`] (wrong publisher or unsigned) or
///   [`GuestOpenRefusal::AskerUnchecked`] (caller verification failed or race detected).
pub(crate) fn admit(
    host: SignerProbe,
    caller: impl FnOnce() -> SignerProbe,
) -> Result<(), GuestOpenRefusal> {
    match host {
        SignerProbe::Unsigned => Ok(()),
        SignerProbe::Error => Err(GuestOpenRefusal::NoHostTeam),
        SignerProbe::Signed(host_id) => match caller() {
            SignerProbe::Signed(caller_id) if host_id.matches(&caller_id) => Ok(()),
            SignerProbe::Signed(_) | SignerProbe::Unsigned => Err(GuestOpenRefusal::NotRdxCli),
            SignerProbe::Error => Err(GuestOpenRefusal::AskerUnchecked),
        },
    }
}

/// Compares two UTF-16 NT device paths (`\Device\HarddiskVolume...`) with length-preserving
/// ASCII-only case folding while rejecting empty slices, embedded NUL code units, unpaired UTF-16
/// surrogates, and Unicode case-folding collisions (such as `İ` vs `i\u{0307}` or compatibility
/// Letterlike Symbols `K`/`Ω`/`Å` vs `k`/`ω`/`å`).
pub(crate) fn nt_paths_match(a: &[u16], b: &[u16]) -> bool {
    if a.is_empty() || a.len() != b.len() || a.contains(&0) || b.contains(&0) {
        return false;
    }
    match (String::from_utf16(a), String::from_utf16(b)) {
        (Ok(left), Ok(right)) => left.eq_ignore_ascii_case(&right),
        _ => false,
    }
}

#[cfg(windows)]
mod imp {
    use super::{
        classify_verify_status, nt_paths_match, subject_fingerprint, SignerIdentity, SignerProbe,
        VerifyStatus,
    };
    use sha2::{Digest, Sha256};
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;
    use subtle::ConstantTimeEq;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{
        GetLastError, SetLastError, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Cryptography::CERT_CONTEXT;
    use windows_sys::Win32::Security::WinTrust::{
        WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain,
        WTHelperProvDataFromStateData, WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2,
        WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL,
        WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
        WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFinalPathNameByHandleW, FILE_ATTRIBUTE_NORMAL, FILE_NAME_OPENED,
        FILE_SHARE_READ, OPEN_EXISTING, VOLUME_NAME_NT,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, QueryFullProcessImageNameW, PROCESS_NAME_NATIVE, PROCESS_NAME_WIN32,
    };

    const MAX_PATH_UNITS: usize = 32_768;
    const MAX_CERT_DER_BYTES: usize = 256 * 1024;
    const MAX_CERT_CHAIN_LEN: u32 = 32;

    /// Latches and returns the running host executable's Authenticode signer identity.
    pub(crate) fn own_signer() -> SignerProbe {
        static OWN_SIGNER: OnceLock<SignerProbe> = OnceLock::new();
        *OWN_SIGNER.get_or_init(|| probe_process_image(unsafe { GetCurrentProcess() }))
    }

    fn query_process_image_name(process: HANDLE, flags: u32) -> Option<Vec<u16>> {
        // Note: `GetCurrentProcess()` returns the pseudo-handle `-1` (equal to
        // `INVALID_HANDLE_VALUE`), so only null is rejected here.
        if process.is_null() {
            return None;
        }
        let mut buf = vec![0u16; MAX_PATH_UNITS];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(process, flags, buf.as_mut_ptr(), &mut len) };
        if ok == 0 || len == 0 || (len as usize) >= buf.len() {
            return None;
        }
        buf.truncate(len as usize);
        if buf.contains(&0) {
            return None;
        }
        Some(buf)
    }

    fn final_path_by_handle_nt(file: HANDLE) -> Option<Vec<u16>> {
        let mut buf = vec![0u16; MAX_PATH_UNITS];
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file,
                buf.as_mut_ptr(),
                buf.len() as u32,
                VOLUME_NAME_NT | FILE_NAME_OPENED,
            )
        };
        if len == 0 || (len as usize) >= buf.len() {
            return None;
        }
        buf.truncate(len as usize);
        if buf.contains(&0) {
            return None;
        }
        Some(buf)
    }

    /// Opens the running executable of `process`, pins the opened file against concurrent writes
    /// or renames (`FILE_SHARE_READ` only), binds the opened file handle to both the process's
    /// live Win32 image path (`PROCESS_NAME_WIN32`, closing rename-and-replace TOCTOU against
    /// creation-time cached `PROCESS_NAME_NATIVE`) and its NT image path before and after
    /// opening, and verifies its Authenticode signature via `WinVerifyTrust` on that handle.
    pub(crate) fn probe_process_image(process: HANDLE) -> SignerProbe {
        let Some(win32_before) = query_process_image_name(process, PROCESS_NAME_WIN32) else {
            return SignerProbe::Error;
        };
        let Some(nt_before) = query_process_image_name(process, PROCESS_NAME_NATIVE) else {
            return SignerProbe::Error;
        };
        let mut win32_path_nul = Vec::with_capacity(win32_before.len() + 1);
        win32_path_nul.extend_from_slice(&win32_before);
        win32_path_nul.push(0);
        // Pass `FILE_SHARE_READ` only (omitting both `FILE_SHARE_WRITE` and `FILE_SHARE_DELETE`):
        // the Windows loader opens mapped executables for read/execute (not delete), so normal
        // running binaries open cleanly while the file is pinned against rename/replace for the
        // entire verification window.
        let raw_file = unsafe {
            CreateFileW(
                win32_path_nul.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if raw_file.is_null() || raw_file == INVALID_HANDLE_VALUE {
            return SignerProbe::Error;
        }
        // SAFETY: `CreateFileW` returned a fresh valid handle we now own.
        let file = unsafe { OwnedHandle::from_raw_handle(raw_file) };
        let Some(nt_file) = final_path_by_handle_nt(file.as_raw_handle()) else {
            return SignerProbe::Error;
        };
        let Some(nt_after) = query_process_image_name(process, PROCESS_NAME_NATIVE) else {
            return SignerProbe::Error;
        };
        let Some(win32_after) = query_process_image_name(process, PROCESS_NAME_WIN32) else {
            return SignerProbe::Error;
        };
        if nt_before != nt_after
            || win32_before != win32_after
            || !nt_paths_match(&nt_file, &nt_after)
        {
            return SignerProbe::Error;
        }
        probe_file_handle(&win32_path_nul, file.as_raw_handle())
    }

    struct CloseWinTrust<'a> {
        action: &'a mut GUID,
        data: &'a mut WINTRUST_DATA,
    }

    impl Drop for CloseWinTrust<'_> {
        fn drop(&mut self) {
            self.data.dwStateAction = WTD_STATEACTION_CLOSE;
            unsafe {
                WinVerifyTrust(
                    INVALID_HANDLE_VALUE,
                    self.action,
                    (self.data as *mut WINTRUST_DATA).cast(),
                );
            }
        }
    }

    fn probe_file_handle(win32_path_nul: &[u16], file_handle: HANDLE) -> SignerProbe {
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: win32_path_nul.as_ptr(),
            hFile: file_handle,
            pgKnownSubject: null_mut(),
        };
        // Never set `WTD_LIFETIME_SIGNING_FLAG`: Azure Artifact Signing issues 3-day leaf certs
        // with RFC 3161 timestamps that must remain valid after leaf expiry. Disable UI and
        // online CRL/AIA network fetches so local control pipe verification never prompts or stalls.
        let mut data = WINTRUST_DATA {
            cbStruct: size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: null_mut(),
            pSIPClientData: null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &mut file_info,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: null_mut(),
            pwszURLReference: null_mut(),
            dwProvFlags: WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL,
            dwUIContext: 0,
            pSignatureSettings: null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // Clear any stale Win32 thread error immediately before `WinVerifyTrust` so
        // `GetLastError()` reflects only this call.
        unsafe { SetLastError(0) };
        let status = unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE,
                &mut action,
                (&mut data as *mut WINTRUST_DATA).cast(),
            )
        };
        let last_error = unsafe { GetLastError() };
        // `close` drops before `data`, `action`, `file_info`, and the caller's `OwnedHandle`,
        // unconditionally releasing WinTrust state data via `WTD_STATEACTION_CLOSE`.
        let close = CloseWinTrust {
            action: &mut action,
            data: &mut data,
        };
        match classify_verify_status(status, last_error) {
            VerifyStatus::Unsigned => SignerProbe::Unsigned,
            VerifyStatus::UntrustedOrError => SignerProbe::Error,
            VerifyStatus::Trusted => extract_signer_identity(close.data.hWVTStateData)
                .map_or(SignerProbe::Error, SignerProbe::Signed),
        }
    }

    fn cert_encoded_sha256(cert: *const CERT_CONTEXT) -> Option<[u8; 32]> {
        if cert.is_null() {
            return None;
        }
        let cert = unsafe { &*cert };
        let len = cert.cbCertEncoded as usize;
        if cert.pbCertEncoded.is_null() || len == 0 || len > MAX_CERT_DER_BYTES {
            return None;
        }
        let der = unsafe { std::slice::from_raw_parts(cert.pbCertEncoded.cast_const(), len) };
        Some(Sha256::digest(der).into())
    }

    fn cert_subject_sha256(cert: *const CERT_CONTEXT) -> Option<[u8; 32]> {
        if cert.is_null() {
            return None;
        }
        let info = unsafe { (*cert).pCertInfo };
        if info.is_null() {
            return None;
        }
        let subject = unsafe { &(*info).Subject };
        let len = subject.cbData as usize;
        if subject.pbData.is_null() || len == 0 || len > 64 * 1024 {
            return None;
        }
        let der = unsafe { std::slice::from_raw_parts(subject.pbData.cast_const(), len) };
        subject_fingerprint(der)
    }

    fn extract_signer_identity(state_data: HANDLE) -> Option<SignerIdentity> {
        if state_data.is_null() || state_data == INVALID_HANDLE_VALUE {
            return None;
        }
        let prov_data = unsafe { WTHelperProvDataFromStateData(state_data) };
        if prov_data.is_null() {
            return None;
        }
        let signer = unsafe { WTHelperGetProvSignerFromChain(prov_data, 0, 0, 0) };
        if signer.is_null() {
            return None;
        }
        let chain_len = unsafe { (*signer).csCertChain };
        if chain_len == 0 || chain_len > MAX_CERT_CHAIN_LEN {
            return None;
        }
        let mut leaf = None;
        let mut root = None;
        let mut any_test_cert = false;
        for idx in 0..chain_len {
            let cert = unsafe { WTHelperGetProvCertFromChain(signer, idx) };
            if cert.is_null() || unsafe { (*cert).fIsCyclic != 0 } {
                return None;
            }
            if unsafe { (*cert).fTestCert != 0 } {
                any_test_cert = true;
            }
            if idx == 0 {
                leaf = Some(cert);
            }
            if idx == chain_len - 1 {
                root = Some(cert);
            }
        }
        let leaf = leaf?;
        let root = root?;
        let leaf_cert = unsafe { (*leaf).pCert };
        let root_cert = unsafe { (*root).pCert };
        let leaf_sha256 = cert_encoded_sha256(leaf_cert)?;
        let root_sha256 = cert_encoded_sha256(root_cert)?;
        let subject_sha256 = cert_subject_sha256(leaf_cert);
        let trusted_root_chain = chain_len >= 2
            && !any_test_cert
            && unsafe { (*root).fTrustedRoot != 0 && (*leaf).fSelfSigned == 0 }
            && !bool::from(leaf_sha256.ct_eq(&root_sha256));
        Some(SignerIdentity {
            leaf_sha256,
            root_sha256,
            subject_sha256,
            trusted_root_chain,
        })
    }
}

#[cfg(windows)]
pub(crate) use imp::{own_signer, probe_process_image};

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn hash(tag: u8) -> [u8; 32] {
        [tag; 32]
    }

    fn ca_signer(
        leaf: u8,
        root: u8,
        subject: Option<u8>,
        trusted_root_chain: bool,
    ) -> SignerIdentity {
        SignerIdentity {
            leaf_sha256: hash(leaf),
            root_sha256: hash(root),
            subject_sha256: subject.map(hash),
            trusted_root_chain,
        }
    }

    /// Protects the Windows `GuestLinkOpen` Authenticode admission policy: exact leaf match,
    /// Azure Artifact Signing rotated-leaf match (requiring both trusted root CA and identical
    /// non-empty Subject DN), rejection of different publishers / rogue roots / self-signed
    /// subject-only matches / empty subjects / unsigned callers / unchecked callers, unsigned
    /// dev-host pass without probing the caller, and fail-closed host errors (`NoHostTeam`)
    /// without probing the caller.
    #[test]
    fn admit_policy_matrix_enforces_signed_host_and_fails_closed_on_host_error() {
        let host_id = ca_signer(1, 10, Some(20), true);
        let host_signed = SignerProbe::Signed(host_id);

        // Exact leaf match and Azure 3-day rotated leaf under same trusted root + Subject DN.
        assert_eq!(admit(host_signed, || SignerProbe::Signed(host_id)), Ok(()));
        let rotated_leaf = ca_signer(2, 10, Some(20), true);
        assert_eq!(
            admit(host_signed, || SignerProbe::Signed(rotated_leaf)),
            Ok(())
        );

        // Wrong publisher, rogue root with colliding subject, untrusted/self-signed chain,
        // empty subject, and unsigned caller are all refused with `NotRdxCli`.
        for (label, caller) in [
            (
                "different publisher under same trusted root",
                SignerProbe::Signed(ca_signer(2, 10, Some(21), true)),
            ),
            (
                "rogue root CA spoofing identical subject",
                SignerProbe::Signed(ca_signer(2, 11, Some(20), true)),
            ),
            (
                "untrusted or test/self-signed caller chain with different leaf",
                SignerProbe::Signed(ca_signer(2, 10, Some(20), false)),
            ),
            (
                "empty subject prevents subject fallback",
                SignerProbe::Signed(ca_signer(2, 10, None, true)),
            ),
            ("unsigned caller against signed host", SignerProbe::Unsigned),
        ] {
            assert_eq!(
                admit(host_signed, || caller),
                Err(GuestOpenRefusal::NotRdxCli),
                "{label}"
            );
        }

        // Self-signed / non-trusted-root host admits exact leaf only, never rotated subject match.
        let self_signed_host = SignerProbe::Signed(ca_signer(5, 5, Some(20), false));
        assert_eq!(admit(self_signed_host, || self_signed_host), Ok(()));
        assert_eq!(
            admit(self_signed_host, || SignerProbe::Signed(ca_signer(
                6,
                5,
                Some(20),
                true
            ))),
            Err(GuestOpenRefusal::NotRdxCli)
        );

        // Empty-subject signed host admits exact leaf only, never another leaf with empty subject.
        let empty_subject_host = SignerProbe::Signed(ca_signer(7, 10, None, true));
        assert_eq!(
            admit(empty_subject_host, || SignerProbe::Signed(ca_signer(
                8, 10, None, true
            ))),
            Err(GuestOpenRefusal::NotRdxCli)
        );

        // Caller verification error / race fails closed with `AskerUnchecked`.
        assert_eq!(
            admit(host_signed, || SignerProbe::Error),
            Err(GuestOpenRefusal::AskerUnchecked)
        );

        // Unsigned host (dev build) admits without probing caller; host error fails closed with
        // `NoHostTeam` without probing caller.
        let probed = Cell::new(false);
        assert_eq!(
            admit(SignerProbe::Unsigned, || {
                probed.set(true);
                SignerProbe::Error
            }),
            Ok(())
        );
        assert!(!probed.get(), "unsigned host must not probe caller");

        assert_eq!(
            admit(SignerProbe::Error, || {
                probed.set(true);
                host_signed
            }),
            Err(GuestOpenRefusal::NoHostTeam)
        );
        assert!(
            !probed.get(),
            "host error must fail closed without probing caller"
        );
    }

    /// Protects fail-closed WinTrust classification: only `status == 0` is `Trusted`, and only
    /// `(TRUST_E_NOSIGNATURE, TRUST_E_NOSIGNATURE)` is `Unsigned`; corrupt signatures, file I/O
    /// errors, provider errors, or cleared `GetLastError()` must never masquerade as unsigned dev
    /// mode.
    #[test]
    fn wintrust_status_classification_treats_only_genuine_nosignature_as_unsigned() {
        assert_eq!(classify_verify_status(0, 0), VerifyStatus::Trusted);
        assert_eq!(
            classify_verify_status(0, TRUST_E_NOSIGNATURE_ERR),
            VerifyStatus::Trusted
        );
        assert_eq!(
            classify_verify_status(TRUST_E_NOSIGNATURE_HR, TRUST_E_NOSIGNATURE_ERR),
            VerifyStatus::Unsigned
        );

        const TRUST_E_PROVIDER_UNKNOWN: u32 = 0x800B_0001;
        const TRUST_E_SUBJECT_FORM_UNKNOWN: u32 = 0x800B_0003;
        const TRUST_E_BAD_DIGEST: u32 = 0x8009_6010;
        const CRYPT_E_FILE_ERROR: u32 = 0x8009_2003;
        const CERT_E_UNTRUSTEDROOT: i32 = 0x800B_0109_u32 as i32;

        for (label, status, last_error) in [
            (
                "nosignature with zero last_error",
                TRUST_E_NOSIGNATURE_HR,
                0,
            ),
            (
                "nosignature with bad digest",
                TRUST_E_NOSIGNATURE_HR,
                TRUST_E_BAD_DIGEST,
            ),
            (
                "nosignature with subject form unknown",
                TRUST_E_NOSIGNATURE_HR,
                TRUST_E_SUBJECT_FORM_UNKNOWN,
            ),
            (
                "nosignature with provider unknown",
                TRUST_E_NOSIGNATURE_HR,
                TRUST_E_PROVIDER_UNKNOWN,
            ),
            (
                "nosignature with file error",
                TRUST_E_NOSIGNATURE_HR,
                CRYPT_E_FILE_ERROR,
            ),
            (
                "untrusted root with nosignature stale error",
                CERT_E_UNTRUSTEDROOT,
                TRUST_E_NOSIGNATURE_ERR,
            ),
            ("explicit distrust", 0x800B_0111_u32 as i32, 0),
        ] {
            assert_eq!(
                classify_verify_status(status, last_error),
                VerifyStatus::UntrustedOrError,
                "{label}"
            );
        }
    }

    /// Protects DER Subject fingerprinting and NT device-path equality against degenerate inputs
    /// (empty / empty-SEQUENCE / non-DER / oversized blobs; empty / NUL-containing / invalid
    /// UTF-16 paths; Unicode 1-to-2 expansion and compatibility Letterlike Symbol collisions)
    /// while preserving ASCII case-insensitive NT path equivalence including identical non-ASCII
    /// path segments.
    #[test]
    fn subject_fingerprint_and_nt_path_matching_reject_degenerate_inputs() {
        let valid_short = [0x30, 0x05, 0x31, 0x03, 0x06, 0x01, 0x00];
        let fp = subject_fingerprint(&valid_short).expect("valid short DER SEQUENCE");
        assert_eq!(fp, <[u8; 32]>::from(Sha256::digest(valid_short)));

        // Valid 2-byte length form (128 bytes of content).
        let mut valid_128 = vec![0x30, 0x81, 0x80];
        valid_128.resize(3 + 128, 0xAA);
        assert!(subject_fingerprint(&valid_128).is_some());

        // Valid 3-byte length form (256 bytes of content).
        let mut valid_256 = vec![0x30, 0x82, 0x01, 0x00];
        valid_256.resize(4 + 256, 0xBB);
        assert!(subject_fingerprint(&valid_256).is_some());

        let mut oversized = vec![0x30, 0x82, 0xFF, 0xFF];
        oversized.resize(64 * 1024 + 1, 0x01);

        for (label, blob) in [
            ("empty", &[][..]),
            ("empty DER SEQUENCE", &[0x30, 0x00][..]),
            ("non-SEQUENCE tag", &[0x31, 0x03, 0x01, 0x02, 0x03][..]),
            ("non-minimal zero length", &[0x30, 0x81, 0x00][..]),
            (
                "non-minimal short length",
                &[0x30, 0x81, 0x02, 0x01, 0x02][..],
            ),
            ("truncated length", &[0x30, 0x10, 0x01, 0x02][..]),
            ("trailing bytes", &[0x30, 0x02, 0x01, 0x02, 0x03][..]),
            ("oversized", oversized.as_slice()),
        ] {
            assert_eq!(subject_fingerprint(blob), None, "{label}");
        }

        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(nt_paths_match(
            &wide(r"\Device\HarddiskVolume3\Program Files\RDX\rdx.exe"),
            &wide(r"\device\harddiskvolume3\program files\rdx\RDX.EXE"),
        ));
        assert!(nt_paths_match(
            &wide(r"\Device\HarddiskVolume3\Users\Üser\rdx.exe"),
            &wide(r"\device\harddiskvolume3\Users\Üser\RDX.EXE"),
        ));
        assert!(!nt_paths_match(
            &wide(r"\Device\HarddiskVolume3\rdx.exe"),
            &wide(r"\Device\HarddiskVolume3\other.exe"),
        ));
        for (label, left, right) in [
            (
                "Unicode 1-to-2 expansion U+0130 vs i+U+0307",
                "C:\\Temp\\\u{0130}.exe",
                "C:\\Temp\\i\u{0307}.exe",
            ),
            (
                "Kelvin sign U+212A vs ASCII k",
                "C:\\Temp\\\u{212A}.exe",
                r"C:\Temp\k.exe",
            ),
            (
                "Ohm sign U+2126 vs Greek omega",
                "C:\\Temp\\\u{2126}.exe",
                "C:\\Temp\\\u{03C9}.exe",
            ),
            (
                "Angstrom sign U+212B vs Latin a-ring",
                "C:\\Temp\\\u{212B}.exe",
                "C:\\Temp\\\u{00E5}.exe",
            ),
        ] {
            assert!(!nt_paths_match(&wide(left), &wide(right)), "{label}");
        }
        assert!(!nt_paths_match(&[], &[]));
        assert!(!nt_paths_match(&wide("a\0b"), &wide("a\0b")));
        // Unpaired UTF-16 high surrogate.
        assert!(!nt_paths_match(&[0xD800], &[0xD800]));
    }

    #[cfg(windows)]
    #[test]
    fn current_process_probe_allows_self_and_null_handle_fails_closed() {
        let host = own_signer();
        let direct = probe_process_image(unsafe {
            windows_sys::Win32::System::Threading::GetCurrentProcess()
        });
        assert_eq!(host, direct);
        assert_ne!(host, SignerProbe::Error);
        assert_eq!(admit(host, || direct), Ok(()));
        assert_eq!(
            probe_process_image(std::ptr::null_mut()),
            SignerProbe::Error
        );
    }
}
