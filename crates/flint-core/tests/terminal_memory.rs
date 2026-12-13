//! What the terminal's history holds on the heap, measured with a counting allocator. A test
//! binary of its own, with one test, so nothing else allocates while it counts.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use flint_core::terminal::{SCROLLBACK_BYTES, SCROLLBACK_LINES, TerminalModel, TerminalSize};

static LIVE: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call goes to `System` with the caller's arguments; only a counter is added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller upholds `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_resized_history_stays_near_the_scrollback_budget() {
    let before = LIVE.load(Ordering::Relaxed);
    let held = || LIVE.load(Ordering::Relaxed).saturating_sub(before);
    // The screens, the alternate one and the row headers come on top of the history's cells.
    let limit = SCROLLBACK_BYTES + SCROLLBACK_BYTES / 4;

    let mut term = TerminalModel::new(TerminalSize::new(500, 24));
    for i in 0..SCROLLBACK_LINES / 2 {
        term.advance(format!("line {i}\r\n").as_bytes());
    }
    assert!(
        held() > SCROLLBACK_BYTES / 2,
        "the history is full: {}",
        held()
    );

    // One column wider doubles every row's buffer unless it is rebuilt.
    term.resize(TerminalSize::new(501, 24));
    assert!(held() < limit, "widened: {}", held());

    // Behind a pager, which may stay open for hours.
    term.advance(b"\x1b[?1049h");
    term.resize(TerminalSize::new(502, 24));
    assert!(
        held() < limit,
        "widened behind the alternate screen: {}",
        held()
    );

    // Narrowing keeps a row's buffer whole unless it is rebuilt.
    term.resize(TerminalSize::new(250, 24));
    assert!(
        held() < SCROLLBACK_BYTES * 3 / 4,
        "narrowed behind the alternate screen: {}",
        held()
    );
    term.advance(b"\x1b[?1049l");
    assert!(term.snapshot().history_lines > 2_000);
}
