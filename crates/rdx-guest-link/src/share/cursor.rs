//! Host-to-page 0 ms local OS cursor feed and LRU shape encoder.
//!
//! A desktop hands raw cursor observations ([`CursorSample`]) into [`CursorSender`], which
//! coalesces into a single latest-value slot without blocking. The session task pulls from
//! [`CursorFeed`] only when its priority cursor outbox slot is free, and allocates LRU shape IDs
//! only when encoding the message that actually goes on the wire — so stale cursor shapes never
//! pile up and host/viewer LRU caches stay strictly in sync.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
};

use rdx_guest::{
    encode_cursor, CursorKeyword, CursorShape, CursorUpdate, CURSOR_HOST_CACHE_SHAPES,
};
use tokio::sync::Notify;

/// One host cursor observation handed from a desktop to its session's [`CursorFeed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorSample {
    Keyword(CursorKeyword),
    Hidden,
    Image {
        hash: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        scale: u8,
        png: Vec<u8>,
    },
}

struct CursorSlot {
    local_active: AtomicBool,
    closed: AtomicBool,
    latest: Mutex<Option<CursorSample>>,
    notify: Notify,
}

impl CursorSlot {
    fn new() -> Self {
        Self {
            local_active: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            latest: Mutex::new(None),
            notify: Notify::new(),
        }
    }
}

struct SenderGuard(Arc<CursorSlot>);

impl Drop for SenderGuard {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }
}

/// The desktop's end of a [`CursorFeed`]. Cloning shares ownership; the feed ends once every
/// sender is dropped. Never blocks.
#[derive(Clone)]
pub struct CursorSender(Arc<SenderGuard>);

impl CursorSender {
    /// Whether the viewer has enabled local OS cursor (`CursorMode::Local`). While false, a
    /// desktop need not sample the OS cursor and [`Self::send`] drops observations.
    pub fn is_local(&self) -> bool {
        self.0 .0.local_active.load(Ordering::Acquire)
    }

    /// Publishes the latest cursor observation, replacing any unread earlier observation. Never
    /// blocks.
    pub fn send(&self, sample: CursorSample) {
        let slot = &self.0 .0;
        if !slot.local_active.load(Ordering::Acquire) {
            return;
        }
        *slot.latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(sample);
        slot.notify.notify_one();
    }
}

/// The session's end of a desktop's cursor updates.
pub struct CursorFeed(Arc<CursorSlot>);

impl CursorFeed {
    pub(super) fn set_local(&self, local: bool) {
        self.0.local_active.store(local, Ordering::Release);
        if !local {
            *self.0.latest.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    pub(super) async fn recv(&mut self) -> Option<CursorSample> {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(sample) = self
                .0
                .latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                return Some(sample);
            }
            if self.0.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

/// Creates a coalescing cursor feed for one session and the sender its desktop keeps.
pub fn cursor_feed() -> (CursorSender, CursorFeed) {
    let slot = Arc::new(CursorSlot::new());
    (
        CursorSender(Arc::new(SenderGuard(Arc::clone(&slot)))),
        CursorFeed(slot),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastSent {
    Keyword(CursorKeyword),
    Hidden,
    Hash(u64),
}

/// Stateful host-side cursor wire encoder: deduplicates unchanged samples and maintains a bounded
/// [`CURSOR_HOST_CACHE_SHAPES`]-entry LRU cache mapping image hashes to viewer shape IDs.
pub(super) struct CursorEncoder {
    last: Option<LastSent>,
    /// `(hash, id)` ordered least-recently-used at front, most-recently-used at back.
    cache: VecDeque<(u64, u32)>,
    next_id: u32,
}

impl Default for CursorEncoder {
    fn default() -> Self {
        Self {
            last: None,
            cache: VecDeque::new(),
            next_id: 1,
        }
    }
}

impl CursorEncoder {
    /// Clears the last-sent marker so toggling `Remote -> Local` immediately re-sends the active
    /// cursor while preserving the viewer's cached shape IDs.
    pub(super) fn reset_last(&mut self) {
        self.last = None;
    }

    /// Encodes `sample` into a single wire cursor message, or `None` when unchanged since the last
    /// emitted update. Invalid custom images fall back to [`CursorKeyword::Default`].
    pub(super) fn encode(&mut self, sample: CursorSample) -> Option<Vec<u8>> {
        match sample {
            CursorSample::Keyword(keyword) => self.emit_keyword(keyword),
            CursorSample::Hidden => {
                if self.last == Some(LastSent::Hidden) {
                    return None;
                }
                let encoded = encode_cursor(&CursorUpdate::Hidden).ok()?;
                self.last = Some(LastSent::Hidden);
                Some(encoded)
            }
            CursorSample::Image {
                hash,
                width,
                height,
                hotspot_x,
                hotspot_y,
                scale,
                png,
            } => {
                if self.last == Some(LastSent::Hash(hash)) {
                    return None;
                }
                if let Some(&(_, id)) = self.cache.iter().find(|(cached, _)| *cached == hash) {
                    self.touch(hash, id);
                    let encoded = encode_cursor(&CursorUpdate::Use(id)).ok()?;
                    self.last = Some(LastSent::Hash(hash));
                    return Some(encoded);
                }
                let id = self.allocate_id();
                let shape = CursorShape {
                    id,
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    scale,
                    png,
                };
                let Ok(encoded) = encode_cursor(&CursorUpdate::Shape(shape)) else {
                    return self.emit_keyword(CursorKeyword::Default);
                };
                self.touch(hash, id);
                self.last = Some(LastSent::Hash(hash));
                Some(encoded)
            }
        }
    }

    fn emit_keyword(&mut self, keyword: CursorKeyword) -> Option<Vec<u8>> {
        if self.last == Some(LastSent::Keyword(keyword)) {
            return None;
        }
        let encoded = encode_cursor(&CursorUpdate::Keyword(keyword)).ok()?;
        self.last = Some(LastSent::Keyword(keyword));
        Some(encoded)
    }

    fn allocate_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        id
    }

    fn touch(&mut self, hash: u64, id: u32) {
        self.cache.retain(|(cached, _)| *cached != hash);
        self.cache.push_back((hash, id));
        if self.cache.len() > CURSOR_HOST_CACHE_SHAPES {
            self.cache.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0, 0, 0, 0]);
        png
    }

    fn image_sample(hash: u64) -> CursorSample {
        CursorSample::Image {
            hash,
            width: 32,
            height: 32,
            hotspot_x: 1,
            hotspot_y: 2,
            scale: 2,
            png: valid_png(32, 32),
        }
    }

    /// `CursorEncoder` deduplicates consecutive samples, hits LRU cache via `Use(id)`, evicts
    /// beyond `CURSOR_HOST_CACHE_SHAPES`, and falls back to `Default` on invalid images.
    #[test]
    fn cursor_encoder_deduplicates_caches_lru_and_falls_back_on_invalid() {
        let mut enc = CursorEncoder::default();
        assert_eq!(
            enc.encode(CursorSample::Keyword(CursorKeyword::Text)),
            Some(vec![30, CursorKeyword::Text.byte()])
        );
        assert_eq!(enc.encode(CursorSample::Keyword(CursorKeyword::Text)), None);
        assert_eq!(enc.encode(CursorSample::Hidden), Some(vec![33]));
        assert_eq!(enc.encode(CursorSample::Hidden), None);

        // First custom shape -> Shape(id=1).
        let first = enc.encode(image_sample(100)).expect("first shape");
        assert_eq!(first[0], 31);
        assert_eq!(&first[1..5], &1u32.to_be_bytes());
        assert_eq!(enc.encode(image_sample(100)), None, "duplicate suppressed");

        // Switch away and back -> cache hit Use(1).
        assert_eq!(
            enc.encode(CursorSample::Keyword(CursorKeyword::Pointer)),
            Some(vec![30, CursorKeyword::Pointer.byte()])
        );
        assert_eq!(
            enc.encode(image_sample(100)),
            Some(vec![32, 0, 0, 0, 1]),
            "LRU cache hit"
        );

        // Fill cache beyond CURSOR_HOST_CACHE_SHAPES -> hash 100 evicted and resent as Shape.
        for i in 1..=(CURSOR_HOST_CACHE_SHAPES as u64) {
            let msg = enc.encode(image_sample(200 + i)).expect("new shape");
            assert_eq!(msg[0], 31);
        }
        let resent = enc.encode(image_sample(100)).expect("evicted shape resent");
        assert_eq!(resent[0], 31);

        // Invalid custom image falls back to Default keyword instead of failing.
        let invalid = CursorSample::Image {
            hash: 999,
            width: 32,
            height: 32,
            hotspot_x: 99,
            hotspot_y: 0,
            scale: 2,
            png: valid_png(32, 32),
        };
        assert_eq!(
            enc.encode(invalid),
            Some(vec![30, CursorKeyword::Default.byte()])
        );
    }

    /// `CursorFeed` drops observations until local mode is enabled, coalesces rapid updates to the
    /// newest sample, and ends cleanly when all senders drop.
    #[tokio::test]
    async fn cursor_feed_coalesces_latest_sample_and_respects_local_mode() {
        let (sender, mut feed) = cursor_feed();
        assert!(!sender.is_local());
        sender.send(CursorSample::Keyword(CursorKeyword::Text));
        feed.set_local(true);
        assert!(sender.is_local());
        sender.send(CursorSample::Keyword(CursorKeyword::Text));
        sender.send(CursorSample::Keyword(CursorKeyword::Pointer));
        assert_eq!(
            feed.recv().await,
            Some(CursorSample::Keyword(CursorKeyword::Pointer))
        );
        drop(sender);
        assert_eq!(feed.recv().await, None);
    }
}
