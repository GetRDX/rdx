//! The pairing invitation's QR code, as modules a window draws.

use zeroize::Zeroizing;

/// The modules of `text`'s QR code at Medium correction, side by side and row by row. None
/// where it does not fit. The buffers are wiped afterwards, since a pairing invitation holds
/// its code.
pub fn modules(text: &str) -> Option<(u16, Vec<bool>)> {
    use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
    const MAX: Version = Version::new(10);
    let mut scratch = Zeroizing::new([0u8; MAX.buffer_len()]);
    let mut output = Zeroizing::new([0u8; MAX.buffer_len()]);
    let qr = QrCode::encode_text(
        text,
        &mut scratch[..],
        &mut output[..],
        QrCodeEcc::Medium,
        Version::MIN,
        MAX,
        None,
        true,
    )
    .ok()?;
    let side = qr.size();
    let modules = (0..side)
        .flat_map(|y| (0..side).map(move |x| (x, y)))
        .map(|(x, y)| qr.get_module(x, y))
        .collect();
    Some((u16::try_from(side).ok()?, modules))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invitation_is_a_square_of_modules_and_text_too_long_for_version_10_is_none() {
        let (side, modules) = modules("RDX://PAIR/1/EXAMPLE").expect("fits");
        assert_eq!(modules.len(), usize::from(side) * usize::from(side));
        assert!(modules.iter().any(|on| *on) && modules.iter().any(|on| !*on));
        assert!(super::modules(&"X".repeat(1000)).is_none());
    }
}
