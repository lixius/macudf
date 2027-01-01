//! Keep the Mac awake while the laser is writing.
//!
//! A system sleep in the middle of a packet write / session close can leave an unreadable track
//! (and, on write-once media, a ruined disc). Every MMC write-path command calls
//! [`note_write_activity`], which takes IOKit power assertions on first use and keeps them until
//! no write has happened for [`IDLE_RELEASE`]. Centralising it here covers sync, auto-sync,
//! session close, format and VAT repair without touching each call site.

use std::time::Duration;

/// Release the assertions after this long without any write-path command.
pub const IDLE_RELEASE: Duration = Duration::from_secs(90);

#[cfg(target_os = "macos")]
mod imp {
    use super::IDLE_RELEASE;
    use std::ffi::{CString, c_char, c_void};
    use std::sync::{Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    type CFStringRef = *const c_void;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;

    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
        fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, enc: u32) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    struct Held {
        ids: Vec<u32>,
        last_write: Instant,
    }

    fn state() -> &'static Mutex<Option<Held>> {
        static STATE: OnceLock<Mutex<Option<Held>>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(None))
    }

    fn cfstr(s: &str) -> CFStringRef {
        let c = CString::new(s).unwrap_or_default();
        unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
    }

    fn create(kind: &str) -> Option<u32> {
        let t = cfstr(kind);
        let name = cfstr("MacUDF 正在刻录光盘（刻录中睡眠可能损坏光盘）");
        let mut id = 0u32;
        let rc = unsafe { IOPMAssertionCreateWithName(t, K_IOPM_ASSERTION_LEVEL_ON, name, &mut id) };
        unsafe {
            if !t.is_null() {
                CFRelease(t);
            }
            if !name.is_null() {
                CFRelease(name);
            }
        }
        (rc == 0).then_some(id)
    }

    fn start_reaper() {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            let _ = thread::Builder::new()
                .name("macudf-power-reaper".into())
                .spawn(|| loop {
                    thread::sleep(Duration::from_secs(5));
                    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
                    if g.as_ref().is_some_and(|h| h.last_write.elapsed() >= IDLE_RELEASE) {
                        if let Some(h) = g.take() {
                            for id in h.ids {
                                unsafe {
                                    IOPMAssertionRelease(id);
                                }
                            }
                        }
                    }
                });
        });
    }

    pub fn note_write_activity() {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(h) => h.last_write = Instant::now(),
            None => {
                // Idle sleep on battery + AC, and (on AC power) also lid-close / system sleep.
                let ids: Vec<u32> = ["PreventUserIdleSystemSleep", "PreventSystemSleep"]
                    .iter()
                    .filter_map(|k| create(k))
                    .collect();
                *g = Some(Held {
                    ids,
                    last_write: Instant::now(),
                });
                drop(g);
                start_reaper();
            }
        }
    }

    pub fn is_preventing_sleep() -> bool {
        state()
            .lock()
            .map(|g| g.as_ref().is_some_and(|h| !h.ids.is_empty()))
            .unwrap_or(false)
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn note_write_activity() {}
    pub fn is_preventing_sleep() -> bool {
        false
    }
}

/// Record a write-path command (WRITE, SYNCHRONIZE CACHE, CLOSE TRACK/SESSION, format).
pub fn note_write_activity() {
    imp::note_write_activity();
}

/// Whether MacUDF currently holds a "don't sleep" power assertion.
pub fn is_preventing_sleep() -> bool {
    imp::is_preventing_sleep()
}
