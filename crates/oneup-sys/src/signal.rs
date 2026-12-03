//! A named event one program waits on and another raises, in the user's
//! session (`Local\`): how the settings window asks the tray to look for
//! an update now, without either polling.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent, SetWaitableTimer,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::HSTRING;

fn full(name: &str) -> HSTRING {
    HSTRING::from(format!("Local\\{name}"))
}

/// The waiting side.
pub struct Signal(pub(crate) HANDLE);

// SAFETY: an event handle may be used and closed from any thread.
unsafe impl Send for Signal {}

impl Signal {
    /// Creates (or opens) the event `name`; it resets as a wait returns.
    pub fn new(name: &str) -> std::io::Result<Signal> {
        // SAFETY: the name is NUL-terminated and lives through the call.
        let h = unsafe { CreateEventW(None, false, false, &full(name)) }
            .map_err(|e| std::io::Error::other(format!("CreateEventW: {e}")))?;
        Ok(Signal(h))
    }

    /// Waits until the event is raised (`true`) or `limit` has passed.
    pub fn wait(&self, limit: Duration) -> bool {
        let ms = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: our own handle, open until drop.
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }

    /// Waits for the signal (`true`) or a wall-clock deadline. An expired
    /// deadline is due on resume without waking the PC from sleep.
    pub fn wait_until(&self, deadline: SystemTime) -> std::io::Result<bool> {
        const UNIX_EPOCH_TICKS: u128 = 116_444_736_000_000_000;
        let since_epoch = deadline.duration_since(UNIX_EPOCH).unwrap_or_default();
        let ticks = i64::try_from(UNIX_EPOCH_TICKS + since_epoch.as_nanos() / 100).map_err(std::io::Error::other)?;
        // SAFETY: an unnamed timer with default security, closed when the wait ends.
        let timer = Signal(unsafe { CreateWaitableTimerW(None, false, None) }.map_err(std::io::Error::other)?);
        // SAFETY: the timer is open and the deadline lives through the call. No callback.
        unsafe { SetWaitableTimer(timer.0, &ticks, 0, None, None, false) }.map_err(std::io::Error::other)?;
        // SAFETY: both handles are valid until the wait returns.
        let state = unsafe { WaitForMultipleObjects(&[self.0, timer.0], false, INFINITE) };
        match state.0 - WAIT_OBJECT_0.0 {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: closing our own handle, once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Raises the event `name`; `false` if nobody is waiting on it (no such
/// event).
pub fn raise(name: &str) -> std::io::Result<bool> {
    // SAFETY: the name is NUL-terminated and lives through the call.
    let h = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &full(name)) } {
        Ok(h) => h,
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(false),
        Err(e) => return Err(std::io::Error::other(format!("OpenEventW: {e}"))),
    };
    // SAFETY: the handle was just opened with the right to set it, and is
    // closed once.
    let r = unsafe {
        let r = SetEvent(h);
        let _ = CloseHandle(h);
        r
    };
    r.map(|()| true).map_err(|e| std::io::Error::other(format!("SetEvent: {e}")))
}

/// Check for a named event without creating or raising it.
pub fn present(name: &str) -> bool {
    // SAFETY: the name is NUL-terminated. The returned handle is closed once.
    unsafe {
        OpenEventW(EVENT_MODIFY_STATE, false, &full(name))
            .map(|h| {
                let _ = CloseHandle(h);
            })
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::Signal;

    #[test]
    fn a_raised_signal_wakes_the_waiter_once() {
        let name = format!("OneUpDrive-test-signal-{}", std::process::id());
        assert!(!super::raise(&name).unwrap(), "nobody waits yet");
        let s = super::Signal::new(&name).unwrap();
        assert!(!s.wait(std::time::Duration::from_millis(10)));
        assert!(super::raise(&name).unwrap());
        assert!(s.wait(std::time::Duration::from_secs(5)));
        assert!(!s.wait(std::time::Duration::from_millis(10)), "it resets");
    }

    #[test]
    fn a_signal_can_wake_the_waiter_before_a_wall_clock_deadline() {
        let name = format!("OneUpDrive-test-deadline-{}", std::process::id());
        let signal = Signal::new(&name).unwrap();
        assert!(super::raise(&name).unwrap());
        assert!(signal.wait_until(SystemTime::now() + Duration::from_secs(5)).unwrap());
        assert!(!signal.wait_until(SystemTime::now() - Duration::from_secs(1)).unwrap());

        let start = std::time::Instant::now();
        assert!(!signal.wait_until(SystemTime::now() + Duration::from_millis(50)).unwrap());
        assert!(start.elapsed() >= Duration::from_millis(25));
    }
}
