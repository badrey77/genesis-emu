//! Ctrl+C: stops a running command; pressed at the prompt, or twice, it exits.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static RUNNING: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicBool = AtomicBool::new(false);

/// True once Ctrl+C was pressed during the current run.
#[inline]
pub fn requested() -> bool { REQUESTED.load(Relaxed) }

/// Mark the start and end of a run that Ctrl+C may stop.
pub fn set_running(running: bool) {
    REQUESTED.store(false, Relaxed);
    RUNNING.store(running, Relaxed);
}

#[cfg(windows)]
fn pressed() {
    if !RUNNING.load(Relaxed) || REQUESTED.swap(true, Relaxed) { std::process::exit(130); }
}

#[cfg(windows)]
pub fn install() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: unsafe extern "system" fn(u32) -> i32, add: i32) -> i32;
    }
    unsafe extern "system" fn handler(event: u32) -> i32 {
        // 0 is Ctrl+C, 1 is Ctrl+Break; leave window close and logoff alone.
        if event > 1 { return 0; }
        pressed();
        1
    }
    // SAFETY: the signatures match the Win32 API, and the handler lives forever.
    if unsafe { SetConsoleCtrlHandler(handler, 1) } == 0 {
        eprintln!("warning: Ctrl+C will end geodbg instead of stopping a run");
    }
}

#[cfg(not(windows))]
pub fn install() {
    extern "C" {
        fn signal(number: i32, handler: extern "C" fn(i32)) -> usize;
        fn _exit(code: i32) -> !;
    }
    extern "C" fn handler(_: i32) {
        // Only async-signal-safe calls are allowed here.
        if !RUNNING.load(Relaxed) || REQUESTED.swap(true, Relaxed) { unsafe { _exit(130) } }
    }
    // SAFETY: SIGINT is 2 everywhere; the handler only touches atomics or exits.
    unsafe { signal(2, handler); }
}
