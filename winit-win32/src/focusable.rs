//! The windows that can't get the keyboard focus (`Window::set_focusable`): a hook of their thread
//! refuses their activation.
//!
//! `WS_EX_NOACTIVATE` keeps a window from being activated by a click. `ShowWindow` with
//! `SW_MAXIMIZE` or `SW_RESTORE`, `SetWindowPlacement` and the buttons of the title bar activate it
//! like any other window, and there is no form of them that doesn't. `HCBT_ACTIVATE` comes before
//! all of them: "to prevent the operation, return a nonzero value". The active window isn't even
//! asked then, so it hears of nothing.

use std::cell::RefCell;
use std::ptr;

use tracing::warn;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HCBT_ACTIVATE, HHOOK, SetWindowsHookExW, UnhookWindowsHookEx, WH_CBT,
};

struct Refusal {
    /// The thread's windows that can't get the focus.
    windows: Vec<HWND>,
    /// The hook, while there is such a window.
    hook: Option<HHOOK>,
}

thread_local! {
    static REFUSAL: RefCell<Refusal> =
        const { RefCell::new(Refusal { windows: Vec::new(), hook: None }) };
}

/// Whether `window`, of the calling thread, can be activated. Told that it can as it is destroyed,
/// so that nothing is kept for its handle.
pub(crate) fn set_focusable(window: HWND, focusable: bool) {
    REFUSAL.with_borrow_mut(|refusal| {
        refusal.windows.retain(|&w| w != window);
        if !focusable {
            refusal.windows.push(window);
        }
        match (refusal.windows.is_empty(), refusal.hook) {
            (false, None) => {
                let hook = unsafe {
                    SetWindowsHookExW(WH_CBT, Some(hook), ptr::null_mut(), GetCurrentThreadId())
                };
                if hook.is_null() {
                    let error = std::io::Error::last_os_error();
                    warn!("a window that can't get the focus may still get it: {error}");
                } else {
                    refusal.hook = Some(hook);
                }
            },
            (true, Some(hook)) => {
                unsafe { UnhookWindowsHookEx(hook) };
                refusal.hook = None;
            },
            _ => {},
        }
    });
}

/// How many windows of the calling thread can't be activated.
#[cfg(test)]
pub(crate) fn refused() -> usize {
    REFUSAL.with_borrow(|refusal| {
        assert_eq!(refusal.windows.is_empty(), refusal.hook.is_none());
        refusal.windows.len()
    })
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let refused = code == HCBT_ACTIVATE as i32
        && REFUSAL
            .try_with(|refusal| refusal.borrow().windows.contains(&(wparam as HWND)))
            .unwrap_or(false);
    if refused { 1 } else { unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) } }
}
