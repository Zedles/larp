//! The layer's own display-awake request for a running title: as on the
//! console, the host's screen stays on for the whole session, not left to
//! the host's screen timeout while a title idles (a loading screen, a pause
//! menu, a cutscene). The title's own deferrals are separate requests of
//! the `larp-hle` `display` shell, taken per title ask; this one spans the
//! session.

use std::sync::Mutex;

use windows_sys::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
};
use windows_sys::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
};

/// The session's request handle (a `PowerCreateRequest` result as an
/// address), `None` while no guard holds one.
static SESSION: Mutex<Option<usize>> = Mutex::new(None);

/// The layer's `PowerRequestDisplayRequired` for a title session: while a
/// guard is out, the host's screen is kept on. One per process: a second
/// `acquire` while one is held is a no-op, and dropping a guard clears and
/// closes the request it made. Under Wine there is no host to keep awake,
/// so `acquire` returns `None` (as on a failed request: the host's own
/// screen timeout then rules, the run is unchanged).
pub struct Guard {
    handle: Option<usize>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let mut session = SESSION.lock().unwrap();
        // Only the guard that still owns the stored request clears it.
        if *session == Some(handle) {
            *session = None;
            // SAFETY: the request we made in `acquire`; the system counts
            // our clear against its own, and the handle was not handed out.
            unsafe {
                PowerClearRequest(handle as *mut std::ffi::c_void, PowerRequestDisplayRequired);
                windows_sys::Win32::Foundation::CloseHandle(handle as *mut std::ffi::c_void);
            }
            tracing::debug!("display awake: the session's request is cleared");
        }
    }
}

/// The session's request, made once per process; `None` under Wine or on a
/// failed creation.
pub fn acquire() -> Option<Guard> {
    if crate::host::on_wine() {
        tracing::debug!("display awake: no request under Wine");
        return None;
    }
    let mut session = SESSION.lock().unwrap();
    if session.is_some() {
        tracing::debug!("display awake: the session's request is already held");
        return None;
    }
    let mut reason: Vec<u16> = "larp title session\0".encode_utf16().collect();
    let mut context = REASON_CONTEXT {
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        ..Default::default()
    };
    context.Reason.SimpleReasonString = reason.as_mut_ptr();
    // SAFETY: a plain context; the call copies its reason string.
    let handle = unsafe { PowerCreateRequest(&context) };
    if handle as usize == usize::MAX {
        // SAFETY: no preconditions.
        let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        tracing::warn!(
            code,
            "display awake: PowerCreateRequest failed, the host's screen timeout rules"
        );
        return None;
    }
    // SAFETY: the request we just made.
    if unsafe { PowerSetRequest(handle, PowerRequestDisplayRequired) } == 0 {
        // SAFETY: as above.
        let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        // SAFETY: not handed out.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
        tracing::warn!(
            code,
            "display awake: PowerSetRequest failed, the host's screen timeout rules"
        );
        return None;
    }
    *session = Some(handle as usize);
    tracing::info!("display awake: the host's screen is kept on for the session");
    Some(Guard {
        handle: Some(handle as usize),
    })
}

#[cfg(test)]
mod tests {
    use super::acquire;

    // One test for the whole lifecycle: the session's request is process
    // global, and the test harness runs functions in parallel.
    #[test]
    fn one_session_request_per_process() {
        let first = acquire();
        assert!(acquire().is_none(), "the session's request is single");
        let made = first.is_some();
        drop(first);
        // A make that could not create a request (Wine, a failed call)
        // stays empty; one that did is held again.
        assert_eq!(acquire().is_some(), made);
    }
}
