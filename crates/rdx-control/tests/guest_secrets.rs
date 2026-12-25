//! A guest link's plan and address leave no copy behind in memory the control frame freed:
//! every heap block freed while a frame carrying them is written or read is looked at, in
//! this test binary's own allocator, for a mark that only the secret holds.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    io::Cursor,
    sync::atomic::{AtomicBool, Ordering},
};

use rdx_control::{read, write, Message};
use zeroize::Zeroizing;

/// Lowercase hex, as a plan travels, and text an address could hold.
const MARK: &[u8] = b"5ec2e75ec2e75ec2e75ec2e7";

static WATCHING: AtomicBool = AtomicBool::new(false);
static LEFT_BEHIND: AtomicBool = AtomicBool::new(false);

/// The system's allocator, which looks at every block freed while `WATCHING` is set and moves
/// every block it grows, so a buffer grown in place cannot hide its old bytes.
struct Watch;

unsafe impl GlobalAlloc for Watch {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if WATCHING.load(Ordering::SeqCst) {
            // SAFETY: the block is live until it is freed below, `layout.size()` bytes.
            let bytes = unsafe { std::slice::from_raw_parts(block, layout.size()) };
            if bytes.windows(MARK.len()).any(|window| window == MARK) {
                LEFT_BEHIND.store(true, Ordering::SeqCst);
            }
        }
        unsafe { System.dealloc(block, layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the same alignment, and a size the caller asked for.
        let grown = unsafe { self.alloc(Layout::from_size_align_unchecked(size, layout.align())) };
        if !grown.is_null() {
            // SAFETY: both blocks are live and hold at least this many bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(block, grown, layout.size().min(size));
                self.dealloc(block, layout);
            }
        }
        grown
    }
}

#[global_allocator]
static ALLOCATOR: Watch = Watch;

fn marked(times: usize) -> String {
    String::from_utf8(MARK.repeat(times)).expect("ASCII")
}

/// Writes and reads `message` back, and says whether any block freed meanwhile held the mark.
fn left_behind(message: Message) -> bool {
    let mut bytes = Zeroizing::new(Vec::with_capacity(rdx_control::MAX_FRAME + 4));
    LEFT_BEHIND.store(false, Ordering::SeqCst);
    WATCHING.store(true, Ordering::SeqCst);
    write(&mut *bytes, message).expect("write");
    let read_back = read(&mut Cursor::new(&bytes[..])).expect("read");
    drop(read_back);
    WATCHING.store(false, Ordering::SeqCst);
    drop(bytes);
    LEFT_BEHIND.load(Ordering::SeqCst)
}

#[test]
fn a_frame_carrying_a_plan_or_a_link_address_frees_no_copy_of_it() {
    let open = Message::GuestLinkOpen {
        splice: format!("wss://splice.example.test/{}", "s".repeat(600)),
        page: format!("https://guest.example.test/{}", "p".repeat(600)),
        plan: Zeroizing::new(marked(9)),
        seconds: 60,
        input: false,
        audio: false,
        mic: false,
        billing: Some("https://billing.example.test/fn".into()),
    };
    assert!(!left_behind(open), "the plan");
    let ready = Message::GuestLinkReady {
        link: "ABCD".into(),
        url: Zeroizing::new(format!(
            "https://guest.example.test/g/{}#{}",
            "i".repeat(600),
            marked(9)
        )),
    };
    assert!(!left_behind(ready), "the address");
}
