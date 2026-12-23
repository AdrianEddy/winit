//! A window that can't get the keyboard focus (`Window::set_focusable`): nothing winit does with it
//! takes the activation from the window that has it.

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongW, HTCLIENT, IsIconic, IsZoomed, MA_NOACTIVATE, SC_MAXIMIZE,
    SC_RESTORE, SendMessageW, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_SYSCOMMAND, WS_EX_NOACTIVATE,
};
use winit_core::monitor::Fullscreen;
use winit_core::window::Window as _;

use crate::window::Window;
use crate::{focusable, test_support as ts};

const NONE: HWND = std::ptr::null_mut();

/// What Windows would do at a click on the window: the answer to `WM_MOUSEACTIVATE`.
fn asked_at_a_click(w: &Window) -> isize {
    let what = (HTCLIENT | WM_LBUTTONDOWN << 16) as isize;
    unsafe { SendMessageW(w.hwnd(), WM_MOUSEACTIVATE, w.hwnd() as usize, what) }
}

fn has_no_activate(w: &Window) -> bool {
    unsafe { GetWindowLongW(w.hwnd(), GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE != 0 }
}

/// Created so, and told so later, hidden or shown: the show, a hide and show, fullscreen, a
/// minimize and restore, also from maximized, and `focus_window` leave the active window and the
/// focus where they are, and a click is answered with `MA_NOACTIVATE`. Told that it can get the
/// focus, the same window is activated by `focus_window` and by its next show. RED with
/// `NOT_FOCUSABLE` read by the style alone (the show activates the window) and without the hook
/// (the maximize does).
#[test]
fn a_window_that_can_t_get_the_focus_leaves_it_where_it_is() {
    ts::run(|fx| {
        let a = fx.window(ts::attributes(NONE).with_visible(true));
        a.focus_window();
        let kept = |what: &str| {
            let (active, focus) = unsafe { (GetActiveWindow(), GetFocus()) };
            assert!(active == a.hwnd() && focus == a.hwnd(), "{what}: {active:?}, {focus:?}");
        };
        kept("gate");
        for created in [true, false] {
            let w = fx.window(ts::attributes(NONE).with_focusable(!created));
            if !created {
                w.set_focusable(false).unwrap();
            }
            assert!(has_no_activate(&w), "created {created}");
            w.set_visible(true);
            kept("shown");
            assert_eq!(asked_at_a_click(&w), MA_NOACTIVATE as isize);
            w.focus_window();
            kept("focus_window");
            w.set_visible(false);
            w.set_visible(true);
            kept("hidden and shown");
            w.set_fullscreen(Some(Fullscreen::Borderless(None)));
            kept("fullscreen");
            w.set_fullscreen(None);
            kept("out of fullscreen");
            w.set_maximized(true);
            kept("maximized");
            assert_ne!(unsafe { IsZoomed(w.hwnd()) }, 0, "maximized");
            w.set_maximized(false);
            kept("not maximized any more");
            assert_eq!(unsafe { IsZoomed(w.hwnd()) }, 0, "not maximized any more");
            for (command, zoomed) in [(SC_MAXIMIZE, true), (SC_RESTORE, false)] {
                unsafe { SendMessageW(w.hwnd(), WM_SYSCOMMAND, command as usize, 0) };
                kept("a button of the title bar");
                assert_eq!(unsafe { IsZoomed(w.hwnd()) } != 0, zoomed);
            }
            w.set_minimized(true);
            a.focus_window();
            w.set_minimized(false);
            kept("restored");
            assert_eq!(unsafe { IsIconic(w.hwnd()) }, 0, "restored");

            w.set_focusable(true).unwrap();
            kept("told that it can");
            assert!(!has_no_activate(&w));
            w.focus_window();
            assert_eq!(unsafe { GetActiveWindow() }, w.hwnd(), "focus_window");
            a.focus_window();
            w.set_visible(false);
            w.set_visible(true);
            assert_eq!(unsafe { GetActiveWindow() }, w.hwnd(), "shown");

            w.set_maximized(true);
            w.set_focusable(false).unwrap();
            w.set_minimized(true);
            a.focus_window();
            w.set_minimized(false);
            kept("restored to maximized");
            assert_ne!(unsafe { IsZoomed(w.hwnd()) }, 0, "restored to maximized");
            w.set_resizable(false);
            kept("another change while maximized");
            w.set_focusable(true).unwrap();
            kept("told that it can while maximized");
        }
    });
}

/// Nothing is kept for the handle of a window that is gone, also where it is told afterwards that
/// it can't get the focus. RED without the look at the window's lifetime: the hook stays.
#[test]
fn a_window_that_is_gone_is_not_refused() {
    ts::run(|fx| {
        let owner = fx.window(ts::attributes(NONE));
        let told = fx.window(ts::attributes(owner.hwnd()).with_focusable(false));
        let late = fx.window(ts::attributes(owner.hwnd()));
        assert_eq!(focusable::refused(), 1);
        drop(owner);
        ts::pump();
        late.set_focusable(false).unwrap();
        assert_eq!(focusable::refused(), 0);
        drop((told, late));
    });
}
