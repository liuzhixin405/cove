//! Brings the terminal window forward when a task ends, or waits for an answer,
//! while the user is in another window. Windows only; `COVE_FOCUS_ON_DONE=0` turns
//! both off.

/// Makes the window that shows this console the active one, unless it already is.
/// Where Windows refuses the switch, its taskbar button flashes instead.
/// Returns whether the window did change, so keys now land in it.
#[cfg(not(test))]
pub fn bring_terminal_forward() -> bool {
    if std::env::var("COVE_FOCUS_ON_DONE").is_ok_and(|value| value.trim() == "0") {
        return false;
    }
    #[cfg(windows)]
    return windows::bring_console_forward();
    #[cfg(not(windows))]
    false
}

/// How often tests asked for the window; no window is touched in tests.
#[cfg(test)]
pub(crate) static RAISED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
pub fn bring_terminal_forward() -> bool {
    RAISED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    false
}

#[cfg(all(windows, not(test)))]
mod windows {
    use windows_sys::Win32::{
        Foundation::HWND,
        System::{
            Console::GetConsoleWindow,
            Threading::{AttachThreadInput, GetCurrentThreadId},
        },
        UI::WindowsAndMessaging::{
            BringWindowToTop, FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx,
            GA_ROOTOWNER, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId,
            IsHungAppWindow, IsIconic, IsWindowVisible, SW_RESTORE, SetForegroundWindow,
            ShowWindow,
        },
    };

    pub(super) fn bring_console_forward() -> bool {
        // SAFETY: plain window calls on handles the system returned; a handle that
        // went stale in between makes the call fail, nothing more.
        unsafe {
            let console = GetConsoleWindow();
            if console.is_null() {
                return false;
            }
            // Windows Terminal hosts the console in a hidden pseudo window owned by
            // the terminal's own window. A host that sets no owner (an editor's
            // terminal, ssh) leaves it hidden: there is no window to bring forward.
            let window = GetAncestor(console, GA_ROOTOWNER);
            if window.is_null() || IsWindowVisible(window) == 0 || GetForegroundWindow() == window {
                return false;
            }
            if IsIconic(window) != 0 {
                ShowWindow(window, SW_RESTORE);
            }
            switch_to(window);
            if GetForegroundWindow() != window {
                flash(window);
                return false;
            }
        }
        true
    }

    /// Windows lets only the foreground input queue change the foreground window, so
    /// this thread joins that queue for the switch. A hung window is not joined: the
    /// call would hang with it.
    unsafe fn switch_to(window: HWND) {
        // SAFETY: see `bring_console_forward`; the queues are detached again.
        unsafe {
            let foreground = GetForegroundWindow();
            let this_thread = GetCurrentThreadId();
            let mut joined = None;
            if !foreground.is_null() && IsHungAppWindow(foreground) == 0 {
                let owner = GetWindowThreadProcessId(foreground, std::ptr::null_mut());
                if owner != 0
                    && owner != this_thread
                    && AttachThreadInput(this_thread, owner, 1) != 0
                {
                    joined = Some(owner);
                }
            }
            BringWindowToTop(window);
            SetForegroundWindow(window);
            if let Some(owner) = joined {
                AttachThreadInput(this_thread, owner, 0);
            }
        }
    }

    /// Flashes the taskbar button until the window comes to the foreground.
    unsafe fn flash(window: HWND) {
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd: window,
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: 0,
            dwTimeout: 0,
        };
        // SAFETY: `info` is complete and outlives the call.
        unsafe {
            FlashWindowEx(&info);
        }
    }
}
