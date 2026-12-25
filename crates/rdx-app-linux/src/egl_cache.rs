//! Bounded LRU cache for EGL DMA-BUF image handles, keyed by VA-API decode session and surface
//! layout. Kept portable so session invalidation and LRU eviction rules are tested everywhere.

use std::collections::VecDeque;

/// Maximum cached surface image pairs (larger than H.264/HEVC/AV1 DPB + output surface rings).
pub const MAX_CACHED_SURFACES: usize = 24;

/// Immutable plane geometry & DRM format metadata for one DMA-BUF plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DmabufPlaneKey {
    pub drm_format: u32,
    pub offset: u32,
    pub pitch: u32,
    pub modifier: u64,
}

/// Unique key for a VA-API decode surface's exported DMA-BUF planes within a decode session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceImageKey {
    pub session_id: u64,
    pub surface_slot: usize,
    pub coded_width: u32,
    pub coded_height: u32,
    pub luma: DmabufPlaneKey,
    pub chroma: DmabufPlaneKey,
}

/// Bounded LRU table storing one value (e.g. `[EGLImageKHR; 2]`) per active decode surface slot.
/// Switching `session_id` evicts every entry from the previous session immediately.
pub struct EglImageTable<V> {
    active_session: Option<u64>,
    capacity: usize,
    entries: VecDeque<(SurfaceImageKey, V)>,
}

impl<V> EglImageTable<V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            active_session: None,
            capacity: capacity.max(1),
            entries: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    /// Switches to `session_id`, draining and passing all entries from any earlier session to
    /// `destroy`. Returns `true` when the session changed (including the first session).
    pub fn begin_session(&mut self, session_id: u64, mut destroy: impl FnMut(V)) -> bool {
        if self.active_session == Some(session_id) {
            return false;
        }
        self.clear(&mut destroy);
        self.active_session = Some(session_id);
        true
    }

    /// Looks up `key`, promoting it to most-recently-used on hit.
    pub fn get(&mut self, key: &SurfaceImageKey) -> Option<&V> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        if index + 1 != self.entries.len() {
            let entry = self.entries.remove(index)?;
            self.entries.push_back(entry);
        }
        self.entries.back().map(|(_, value)| value)
    }

    /// Inserts `key -> value`, replacing any previous entry with the same key or evicting the
    /// least-recently-used entry if at capacity; evicted values are passed to `destroy`.
    pub fn insert(&mut self, key: SurfaceImageKey, value: V, mut destroy: impl FnMut(V)) {
        if let Some(index) = self.entries.iter().position(|(k, _)| *k == key) {
            if let Some((_, old)) = self.entries.remove(index) {
                destroy(old);
            }
        } else if self.entries.len() >= self.capacity {
            if let Some((_, evicted)) = self.entries.pop_front() {
                destroy(evicted);
            }
        }
        self.entries.push_back((key, value));
    }

    /// Destroys every cached entry and forgets the active session.
    pub fn clear(&mut self, mut destroy: impl FnMut(V)) {
        while let Some((_, value)) = self.entries.pop_front() {
            destroy(value);
        }
        self.active_session = None;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(session_id: u64, surface_slot: usize) -> SurfaceImageKey {
        let plane = DmabufPlaneKey {
            drm_format: 0x2020_3852,
            offset: 0,
            pitch: 1920,
            modifier: 0,
        };
        SurfaceImageKey {
            session_id,
            surface_slot,
            coded_width: 1920,
            coded_height: 1088,
            luma: plane,
            chroma: DmabufPlaneKey {
                drm_format: 0x3838_5247,
                offset: 1920 * 1088,
                ..plane
            },
        }
    }

    /// Switching VA-API decode sessions destroys every cached image from the old session, and
    /// inserting past capacity evicts the least-recently-used slot rather than the active ones.
    #[test]
    fn session_change_and_lru_overflow_destroy_stale_images() {
        let mut table = EglImageTable::new(2);
        let mut destroyed = Vec::new();

        assert!(table.begin_session(1, |v| destroyed.push(v)));
        assert!(!table.begin_session(1, |v| destroyed.push(v)));
        table.insert(key(1, 0), 10, |v| destroyed.push(v));
        table.insert(key(1, 1), 11, |v| destroyed.push(v));
        // Touch slot 0 so slot 1 becomes least-recently-used.
        assert_eq!(table.get(&key(1, 0)), Some(&10));
        table.insert(key(1, 2), 12, |v| destroyed.push(v));
        assert_eq!(destroyed, [11], "LRU slot 1 evicted and destroyed");
        assert_eq!(table.len(), 2);

        // New session (e.g. resolution or codec switch) clears and destroys all prior images.
        assert!(table.begin_session(2, |v| destroyed.push(v)));
        assert_eq!(destroyed, [11, 10, 12]);
        assert_eq!(table.len(), 0);
        assert_eq!(table.get(&key(1, 0)), None);
    }
}
