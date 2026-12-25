/// One owned BGRA desktop frame ready for the media sender.
pub struct VideoFrame {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub timestamp_us: i64,
}
