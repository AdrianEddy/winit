use std::sync::{Mutex, MutexGuard};
use std::{fmt, io, ptr};

use bitflags::bitflags;
use dpi::{PhysicalPosition, PhysicalSize, Size};
use windows_sys::Win32::Foundation::{HWND, RECT, SetLastError};
use windows_sys::Win32::Graphics::Gdi::InvalidateRgn;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, EnableMenuItem, GWL_EXSTYLE, GWL_STYLE, GetMenu, GetSystemMenu,
    GetWindowLongW, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsZoomed, MF_BYCOMMAND, MF_DISABLED,
    MF_ENABLED, SC_CLOSE, SHOW_WINDOW_CMD, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNA, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOREPOSITION, SWP_NOSIZE,
    SWP_NOZORDER, SendMessageW, SetWindowLongW, SetWindowPos, ShowWindow, WINDOW_EX_STYLE,
    WINDOW_STYLE, WINDOWPLACEMENT, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_ACCEPTFILES, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_EX_WINDOWEDGE, WS_MAXIMIZE,
    WS_MAXIMIZEBOX, WS_MINIMIZE, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SIZEBOX,
    WS_SYSMENU, WS_VISIBLE,
};
use winit_core::error::{NotSupportedError, RequestError};
use winit_core::icon::Icon;
use winit_core::keyboard::ModifiersState;
use winit_core::monitor::Fullscreen;
use winit_core::window::{
    ImeCapabilities, Theme, WindowAttributes, WindowPositioner, WindowState as SystemState,
    WindowType,
};

use crate::{SelectedCursor, WindowAttributesWindows, event_loop, util};

/// Contains information about states and the window that the callback is going to use.
#[derive(Debug)]
pub(crate) struct WindowState {
    pub mouse: MouseProperties,

    /// Used by `WM_GETMINMAXINFO`.
    pub min_size: Option<Size>,
    pub max_size: Option<Size>,

    /// The last known size of the window surface
    pub surface_size: PhysicalSize<u32>,
    /// The window's `surface_position` when it was last moved or sized while neither minimized
    /// nor maximized: the inset of its normal frame, at the normal placement a minimized window's
    /// `outer_position` reads.
    pub restored_surface_position: Option<(i32, i32)>,

    pub surface_resize_increments: Option<Size>,

    pub window_icon: Option<Icon>,
    pub taskbar_icon: Option<Icon>,

    pub saved_window: Option<SavedWindow>,
    pub scale_factor: f64,

    pub modifiers_state: ModifiersState,
    pub fullscreen: Option<Fullscreen>,
    /// The state last sent in `WindowEvent::StateChanged`.
    pub reported_state: SystemState,
    pub current_theme: Theme,
    pub preferred_theme: Option<Theme>,

    pub window_flags: WindowFlags,

    /// The role of this window. Governs creation/role behavior (OS window style, decorations)
    /// only -- see `anchored` for whether this window is positioned via the anchor system.
    pub window_type: WindowType,

    /// Whether this window is positioned relative to its parent using the anchor/gravity/
    /// positioner system, either because it's a [`WindowType::Popup`] or because anchor
    /// attributes were set on a [`WindowType::Window`]. Stored here (rather than only on the
    /// `Window` struct) so it stays reachable from just an `hwnd` via `GWL_USERDATA` -- e.g. to
    /// reposition an anchored window when its parent moves.
    ///
    /// Intentionally not set for [`WindowType::Dialog`]: dialogs use the parent's coordinate frame
    /// (`WindowFlags::ANCHORED`) but are not auto-placed or moved along with the parent.
    pub anchored: bool,

    /// The positioner state backing `anchored` placement, meaningful only when `anchored` is
    /// `true`.
    pub positioner: WindowPositioner,

    pub ime_state: ImeState,
    pub ime_capabilities: Option<ImeCapabilities>,

    // Used by WM_NCACTIVATE, WM_SETFOCUS and WM_KILLFOCUS
    pub is_active: bool,
    pub is_focused: bool,

    // Flag whether redraw was requested.
    pub redraw_requested: bool,

    pub dragging: bool,

    pub skip_taskbar: bool,

    pub use_system_wheel_speed: bool,

    /// For a modal dialog: its owner (an `HWND`), disabled while the dialog is visible.
    pub modal_owner: Option<isize>,
    /// Whether this modal dialog currently holds `modal_owner` disabled.
    pub modal_owner_disabled: bool,
    /// The dialog's last seen outer position, used to compute the delta to move `modal_owner` by.
    pub last_outer_position: Option<(i32, i32)>,
}

#[derive(Clone)]
pub struct SavedWindow {
    pub placement: WINDOWPLACEMENT,
}

impl fmt::Debug for SavedWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedWindow").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct MouseProperties {
    pub(crate) selected_cursor: SelectedCursor,
    pub capture_count: u32,
    cursor_flags: CursorFlags,
    pub last_position: Option<PhysicalPosition<f64>>,
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct CursorFlags: u8 {
        const GRABBED   = 1 << 0;
        const HIDDEN    = 1 << 1;
        const IN_WINDOW = 1 << 2;
        const LOCKED    = 1 << 3;
    }
}
bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct WindowFlags: u32 {
        const RESIZABLE         = 1 << 0;
        const MINIMIZABLE       = 1 << 1;
        const MAXIMIZABLE       = 1 << 2;
        const CLOSABLE          = 1 << 3;
        const VISIBLE           = 1 << 4;
        const ON_TASKBAR        = 1 << 5;
        const ALWAYS_ON_TOP     = 1 << 6;
        const ALWAYS_ON_BOTTOM  = 1 << 7;
        const NO_BACK_BUFFER    = 1 << 8;
        const TRANSPARENT       = 1 << 9;
        const CHILD             = 1 << 10;
        const MAXIMIZED         = 1 << 11;
        const POPUP             = 1 << 12;

        /// Marker flag for fullscreen. Should always match `WindowState::fullscreen`, but is
        /// included here to make masking easier.
        const MARKER_EXCLUSIVE_FULLSCREEN = 1 << 13;
        const MARKER_BORDERLESS_FULLSCREEN = 1 << 14;

        /// The `WM_SIZE` event contains some parameters that can effect the state of `WindowFlags`.
        /// In most cases, it's okay to let those parameters change the state. However, when we're
        /// running the `WindowFlags::apply_diff` function, we *don't* want those parameters to
        /// effect our stored state, because the purpose of `apply_diff` is to update the actual
        /// window's state to match our stored state. This controls whether to accept those changes.
        const MARKER_RETAIN_STATE_ON_SIZE = 1 << 15;

        const MARKER_IN_SIZE_MOVE = 1 << 16;

        const MINIMIZED = 1 << 17;

        const IGNORE_CURSOR_EVENT = 1 << 18;

        /// Fully decorated window (incl. caption, border and drop shadow).
        const MARKER_DECORATIONS = 1 << 19;
        /// Drop shadow for undecorated windows.
        const MARKER_UNDECORATED_SHADOW = 1 << 20;

        const MARKER_ACTIVATE = 1 << 21;

        const CLIP_CHILDREN = 1 << 22;

        /// Whether this window is positioned relative to its parent via the anchor/gravity/
        /// positioner system. Independent of `POPUP`, which only selects the OS window style --
        /// a `WindowType::Window` can be `ANCHORED` too. Also set for `WindowType::Dialog`, which
        /// only uses the parent's coordinate frame. Used to pick the coordinate frame in
        /// `translate_outer_position`/`translate_outer_position_to_parent`.
        const ANCHORED = 1 << 23;

        const EXCLUSIVE_FULLSCREEN_OR_MASK = WindowFlags::ALWAYS_ON_TOP.bits();
    }
}

#[derive(Debug, Eq, PartialEq, Hash)]
pub enum ImeState {
    Disabled,
    Enabled,
    Preedit,
}

impl WindowState {
    pub(crate) fn new(
        attributes: &WindowAttributes,
        _win_attributes: &WindowAttributesWindows,
        scale_factor: f64,
        current_theme: Theme,
        preferred_theme: Option<Theme>,
    ) -> WindowState {
        WindowState {
            mouse: MouseProperties {
                selected_cursor: SelectedCursor::default(),
                capture_count: 0,
                cursor_flags: CursorFlags::empty(),
                last_position: None,
            },

            min_size: attributes.min_surface_size,
            max_size: attributes.max_surface_size,

            surface_size: PhysicalSize::default(),
            restored_surface_position: None,

            surface_resize_increments: attributes.surface_resize_increments,

            window_icon: attributes.window_icon.clone(),
            taskbar_icon: None,

            saved_window: None,
            scale_factor,

            modifiers_state: ModifiersState::default(),
            fullscreen: None,
            reported_state: SystemState::empty(),
            current_theme,
            preferred_theme,
            window_flags: WindowFlags::empty(),

            window_type: attributes.window_type,
            anchored: matches!(attributes.window_type, WindowType::Popup)
                || attributes.positioner.is_some(),
            positioner: attributes.positioner.unwrap_or_default(),

            ime_state: ImeState::Disabled,
            ime_capabilities: None,

            is_active: false,
            is_focused: false,
            redraw_requested: false,

            dragging: false,

            skip_taskbar: false,

            use_system_wheel_speed: true,

            modal_owner: None,
            modal_owner_disabled: false,
            last_outer_position: None,
        }
    }

    pub fn window_flags(&self) -> WindowFlags {
        self.window_flags
    }

    pub fn set_window_flags<F>(mut this: MutexGuard<'_, Self>, window: HWND, f: F)
    where
        F: FnOnce(&mut WindowFlags),
    {
        let old_flags = this.window_flags;
        f(&mut this.window_flags);
        let new_flags = this.window_flags;

        drop(this);
        old_flags.apply_diff(window, new_flags);
    }

    pub fn set_window_flags_in_place<F>(&mut self, f: F)
    where
        F: FnOnce(&mut WindowFlags),
    {
        f(&mut self.window_flags);
    }

    /// Makes `owner` the owner of the window, or leaves the window without one for `None`
    /// ([`util::set_owner`]), and the window's taskbar style follows ([`WindowFlags::set_owned`]):
    /// an owned window is not put on the taskbar, and one without an owner is. Only that style's
    /// bit, `WS_EX_APPWINDOW`, is written, over the window's own extended style: its other styles,
    /// those its flags do not hold included, are kept, and the write neither shows nor activates
    /// it. Takes the state's lock only between the two writes, each of which sends the window
    /// messages, so they find it free.
    ///
    /// The flags follow the owner the window has once the setter is done, also when the setter
    /// failed part way; when that owner cannot be read, they are left as they were. When the
    /// style's read or write fails, the flags still hold the owner, and the next change of the
    /// window's flags, which writes its whole extended style from them
    /// ([`WindowFlags::apply_diff`]), writes the bit. The first failure is the error.
    pub fn set_owner(
        this: &Mutex<Self>,
        window: HWND,
        owner: Option<HWND>,
    ) -> Result<(), RequestError> {
        Self::set_owner_with(this, window, owner, util::is_above)
    }

    /// [`WindowState::set_owner`], with `read`, the setter's reading of whether a window is above
    /// its owner within one band ([`util::set_owner`]): [`util::is_above`], or one a test sets.
    pub(crate) fn set_owner_with(
        this: &Mutex<Self>,
        window: HWND,
        owner: Option<HWND>,
        read: fn(HWND, HWND) -> io::Result<bool>,
    ) -> Result<(), RequestError> {
        let set = unsafe { util::set_owner(window, owner, read) };
        let owned = match util::owner_of(window) {
            Ok(owner) => !owner.is_null(),
            Err(error) => {
                let read = os_error!(io::Error::new(
                    error.kind(),
                    format!("reading the window's owner after the setter: {error}"),
                ));
                return set.and(Err(read.into()));
            },
        };
        let flags = {
            let mut state = this.lock().unwrap();
            state.window_flags.set_owned(owned);
            state.window_flags
        };
        let app_window = flags.to_window_styles().1 & WS_EX_APPWINDOW;
        // A style of zero is a style: "To get extended error information, call GetLastError".
        unsafe { SetLastError(0) };
        let ex_style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
        if ex_style == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(0) {
                let read = os_error!(io::Error::new(
                    error.kind(),
                    format!("reading the window's extended style: {error}"),
                ));
                return set.and(Err(read.into()));
            }
        }
        let written = (ex_style & !WS_EX_APPWINDOW) | app_window;
        if written != ex_style {
            // "If the previous value of the specified 32-bit integer is zero, and the function
            // succeeds, the return value is zero, but the function does not clear the last error
            // information."
            unsafe { SetLastError(0) };
            if unsafe { SetWindowLongW(window, GWL_EXSTYLE, written as i32) } == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(0) {
                    let write = os_error!(io::Error::new(
                        error.kind(),
                        format!("writing the window's taskbar style: {error}"),
                    ));
                    return set.and(Err(write.into()));
                }
            }
        }
        set
    }

    pub fn has_active_focus(&self) -> bool {
        self.is_active && self.is_focused
    }

    // Updates is_active and returns whether active-focus state has changed
    pub fn set_active(&mut self, is_active: bool) -> bool {
        let old = self.has_active_focus();
        self.is_active = is_active;
        old != self.has_active_focus()
    }

    // Updates is_focused and returns whether active-focus state has changed
    pub fn set_focused(&mut self, is_focused: bool) -> bool {
        let old = self.has_active_focus();
        self.is_focused = is_focused;
        old != self.has_active_focus()
    }
}

impl MouseProperties {
    pub fn cursor_flags(&self) -> CursorFlags {
        self.cursor_flags
    }

    pub fn set_cursor_flags<F>(&mut self, window: HWND, f: F) -> Result<(), io::Error>
    where
        F: FnOnce(&mut CursorFlags),
    {
        let old_flags = self.cursor_flags;
        f(&mut self.cursor_flags);
        match self.cursor_flags.refresh_os_cursor(window) {
            Ok(()) => (),
            Err(e) => {
                self.cursor_flags = old_flags;
                return Err(e);
            },
        }

        Ok(())
    }
}

impl WindowFlags {
    /// Makes these the flags of an owned window, or of a window without an owner. An owned window
    /// is not put on the taskbar: the Shell "creates a button on the taskbar whenever an
    /// application creates a window that isn't owned", and `WS_EX_APPWINDOW` "Forces a top-level
    /// window onto the taskbar when the window is visible". One without an owner is, with
    /// `WS_EX_APPWINDOW` (`ON_TASKBAR`).
    pub fn set_owned(&mut self, owned: bool) {
        self.set(WindowFlags::ON_TASKBAR, !owned);
    }

    /// Whether a window with these flags can be given another owner, or why not. A child window
    /// has a parent, and "A window can have either a parent or an owner, or neither, but never both
    /// simultaneously". An anchored window is placed relative to its parent, which Windows keeps as
    /// its owner (or to the screen without one), so its owner stays the one it was created with.
    pub fn owner_settable(self) -> Result<(), NotSupportedError> {
        if self.contains(WindowFlags::CHILD) {
            Err(NotSupportedError::new("a child window has a parent, not an owner"))
        } else if self.contains(WindowFlags::ANCHORED) {
            Err(NotSupportedError::new(
                "an anchored window is placed relative to the owner it was created with",
            ))
        } else {
            Ok(())
        }
    }

    fn mask(mut self) -> WindowFlags {
        if self.contains(WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN) {
            self |= WindowFlags::EXCLUSIVE_FULLSCREEN_OR_MASK;
        }
        self
    }

    pub fn to_window_styles(self) -> (WINDOW_STYLE, WINDOW_EX_STYLE) {
        // Required styles to properly support common window functionality like aero snap.
        let mut style = WS_CLIPSIBLINGS;
        let mut style_ex = WS_EX_WINDOWEDGE | WS_EX_ACCEPTFILES;
        if self.contains(WindowFlags::POPUP) {
            style |= WS_POPUP;
            // Don't activate the popup (and thus don't deactivate the parent) when it is shown or
            // clicked, unless the caller requested activation via `WindowAttributes::active`.
            if !self.contains(WindowFlags::MARKER_ACTIVATE) {
                style_ex |= WS_EX_NOACTIVATE;
            }
        } else {
            style |= WS_CAPTION | WS_SYSMENU | WS_BORDER;

            if self.contains(WindowFlags::RESIZABLE) {
                style |= WS_SIZEBOX;
            }
            if self.contains(WindowFlags::MAXIMIZABLE) {
                style |= WS_MAXIMIZEBOX;
            }
            if self.contains(WindowFlags::MINIMIZABLE) {
                style |= WS_MINIMIZEBOX;
            }

            if self.contains(WindowFlags::ON_TASKBAR) {
                style_ex |= WS_EX_APPWINDOW;
            }
        };

        if self.contains(WindowFlags::VISIBLE) {
            style |= WS_VISIBLE;
        }
        if self.contains(WindowFlags::NO_BACK_BUFFER) {
            style_ex |= WS_EX_NOREDIRECTIONBITMAP;
        }
        if self.contains(WindowFlags::CHILD) && !self.contains(WindowFlags::POPUP) {
            style |= WS_CHILD;

            // Remove decorations window styles for child
            if !self.contains(WindowFlags::MARKER_DECORATIONS) {
                style &= !(WS_CAPTION | WS_BORDER);
                style_ex &= !WS_EX_WINDOWEDGE;
            }
        }
        if self.contains(WindowFlags::MINIMIZED) {
            style |= WS_MINIMIZE;
        }
        if self.contains(WindowFlags::MAXIMIZED) {
            style |= WS_MAXIMIZE;
        }
        if self.contains(WindowFlags::IGNORE_CURSOR_EVENT) {
            style_ex |= WS_EX_TRANSPARENT | WS_EX_LAYERED;
        }
        if self.contains(WindowFlags::CLIP_CHILDREN) {
            style |= WS_CLIPCHILDREN;
        }

        if self.intersects(
            WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN | WindowFlags::MARKER_BORDERLESS_FULLSCREEN,
        ) {
            style &= !WS_OVERLAPPEDWINDOW;
        }

        if self.contains(WindowFlags::ALWAYS_ON_TOP) {
            style_ex |= WS_EX_TOPMOST;

            // A window with WS_EX_TOPMOST set must have one of the following style flags:
            // WS_POPUP, WS_BORDER, WS_CAPTION, WS_SYSMENU, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
            // WS_THICKFRAME, WS_EX_CLIENTEDGE, WS_EX_CONTEXTHELP, WS_EX_DLGMODALFRAME,
            // WS_EX_TOOLWINDOW, WS_EX_WINDOWEDGE.
            // If none of them are set, it will cause a DXGI error when creating a swapchain.
            if style & WS_CAPTION == 0 {
                style |= WS_POPUP;
            }
        }

        (style, style_ex)
    }

    /// Adjust the window client rectangle to the return value, if present.
    fn apply_diff(mut self, window: HWND, mut new: WindowFlags) {
        self = self.mask();
        new = new.mask();

        let mut diff = self ^ new;

        if diff == WindowFlags::empty() {
            return;
        }

        if new.contains(WindowFlags::VISIBLE) {
            let flag = show_command(
                self.contains(WindowFlags::VISIBLE),
                new.contains(WindowFlags::MARKER_ACTIVATE),
            );
            unsafe {
                ShowWindow(window, flag);
            }
        }

        if diff.intersects(WindowFlags::ALWAYS_ON_TOP | WindowFlags::ALWAYS_ON_BOTTOM) {
            unsafe {
                SetWindowPos(
                    window,
                    match (
                        new.contains(WindowFlags::ALWAYS_ON_TOP),
                        new.contains(WindowFlags::ALWAYS_ON_BOTTOM),
                    ) {
                        (true, false) => HWND_TOPMOST,
                        (false, false) => HWND_NOTOPMOST,
                        (false, true) => HWND_BOTTOM,
                        (true, true) => unreachable!(),
                    },
                    0,
                    0,
                    0,
                    0,
                    SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                InvalidateRgn(window, ptr::null_mut(), false.into());
            }
        }

        // Read after the show above, which may have restored the window already.
        let zoomed_at_show = diff.contains(WindowFlags::VISIBLE)
            && new.contains(WindowFlags::VISIBLE)
            && unsafe { IsZoomed(window) } != 0;
        if let Some(command) = maximize_command(diff, new, zoomed_at_show) {
            unsafe {
                ShowWindow(window, command);
            }
        }

        // Minimize operations should execute after maximize for proper window animations
        if diff.contains(WindowFlags::MINIMIZED) {
            unsafe {
                ShowWindow(window, match new.contains(WindowFlags::MINIMIZED) {
                    true => SW_MINIMIZE,
                    false => SW_RESTORE,
                });
            }

            diff.remove(WindowFlags::MINIMIZED);
        }

        if diff.contains(WindowFlags::CLOSABLE) || new.contains(WindowFlags::CLOSABLE) {
            let flags = MF_BYCOMMAND
                | if new.contains(WindowFlags::CLOSABLE) { MF_ENABLED } else { MF_DISABLED };

            unsafe {
                EnableMenuItem(GetSystemMenu(window, 0), SC_CLOSE, flags);
            }
        }

        if !new.contains(WindowFlags::VISIBLE) {
            unsafe {
                ShowWindow(window, SW_HIDE);
            }
        }

        if diff != WindowFlags::empty() {
            let (mut style, style_ex) = new.to_window_styles();
            // A hidden window keeps the system's maximized state: writing the maximized flag's
            // `WS_MAXIMIZE` would change `IsZoomed` without the geometry, and its show would then
            // find nothing to apply, where its `SW_MAXIMIZE` or `SW_RESTORE` (`maximize_command`)
            // changes both.
            if !new.contains(WindowFlags::VISIBLE) {
                let live = unsafe { GetWindowLongW(window, GWL_STYLE) } as u32;
                style = keep_live_maximize(style, live);
            }

            unsafe {
                SendMessageW(window, event_loop::SET_RETAIN_STATE_ON_SIZE_MSG_ID.get(), 1, 0);

                // This condition is necessary to avoid having an unrestorable window
                if !new.contains(WindowFlags::MINIMIZED) {
                    SetWindowLongW(window, GWL_STYLE, style as i32);
                    SetWindowLongW(window, GWL_EXSTYLE, style_ex as i32);
                }

                let mut flags = SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED;

                // We generally don't want style changes here to affect window
                // focus, but for fullscreen windows they must be activated
                // (i.e. focused) so that they appear on top of the taskbar
                if !new.contains(WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN)
                    && !new.contains(WindowFlags::MARKER_BORDERLESS_FULLSCREEN)
                {
                    flags |= SWP_NOACTIVATE;
                }

                // Refresh the window frame
                SetWindowPos(window, ptr::null_mut(), 0, 0, 0, 0, flags);
                SendMessageW(window, event_loop::SET_RETAIN_STATE_ON_SIZE_MSG_ID.get(), 0, 0);
            }
        }
    }

    pub fn adjust_rect(self, hwnd: HWND, mut rect: RECT) -> Result<RECT, io::Error> {
        unsafe {
            let mut style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let style_ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;

            // Frameless style implemented by manually overriding the non-client area in
            // `WM_NCCALCSIZE`.
            if !self.contains(WindowFlags::MARKER_DECORATIONS) {
                style &= !(WS_CAPTION | WS_SIZEBOX);
            }

            util::win_to_err({
                let b_menu = !GetMenu(hwnd).is_null();
                if let (Some(get_dpi_for_window), Some(adjust_window_rect_ex_for_dpi)) =
                    (*util::GET_DPI_FOR_WINDOW, *util::ADJUST_WINDOW_RECT_EX_FOR_DPI)
                {
                    let dpi = get_dpi_for_window(hwnd);
                    adjust_window_rect_ex_for_dpi(&mut rect, style, b_menu.into(), style_ex, dpi)
                } else {
                    AdjustWindowRectEx(&mut rect, style, b_menu.into(), style_ex)
                }
            })?;
            Ok(rect)
        }
    }

    pub fn adjust_size(self, hwnd: HWND, size: PhysicalSize<u32>) -> PhysicalSize<u32> {
        let (width, height): (u32, u32) = size.into();
        let rect = RECT { left: 0, right: width as i32, top: 0, bottom: height as i32 };
        let rect = self.adjust_rect(hwnd, rect).unwrap_or(rect);

        let outer_x = (rect.right - rect.left).abs();
        let outer_y = (rect.top - rect.bottom).abs();

        PhysicalSize::new(outer_x as _, outer_y as _)
    }

    pub fn set_size(self, hwnd: HWND, size: PhysicalSize<u32>) {
        unsafe {
            let (width, height): (u32, u32) = self.adjust_size(hwnd, size).into();
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                0,
                0,
                width as _,
                height as _,
                SWP_ASYNCWINDOWPOS | SWP_NOZORDER | SWP_NOREPOSITION | SWP_NOMOVE | SWP_NOACTIVATE,
            );
            InvalidateRgn(hwnd, ptr::null_mut(), false.into());
        }
    }
}

impl CursorFlags {
    fn refresh_os_cursor(self, window: HWND) -> Result<(), io::Error> {
        let client_rect = util::WindowArea::Inner.get_rect(window)?;

        if util::is_focused(window) {
            let cursor_clip = match self.contains(CursorFlags::GRABBED) {
                true => {
                    if self.contains(CursorFlags::LOCKED) {
                        if let Ok(pos) = util::get_cursor_position() {
                            Some(RECT {
                                left: pos.x,
                                right: pos.x + 1,
                                top: pos.y,
                                bottom: pos.y + 1,
                            })
                        } else {
                            // If lock is applied while the cursor is not available, lock it to the
                            // middle of the window.
                            let cx = (client_rect.left + client_rect.right) / 2;
                            let cy = (client_rect.top + client_rect.bottom) / 2;
                            Some(RECT { left: cx, right: cx + 1, top: cy, bottom: cy + 1 })
                        }
                    } else {
                        Some(client_rect)
                    }
                },
                false => None,
            };

            let rect_to_tuple = |rect: RECT| (rect.left, rect.top, rect.right, rect.bottom);
            let active_cursor_clip = rect_to_tuple(util::get_cursor_clip()?);
            let desktop_rect = rect_to_tuple(util::get_desktop_rect());

            let active_cursor_clip = match desktop_rect == active_cursor_clip {
                true => None,
                false => Some(active_cursor_clip),
            };

            // We do this check because calling `set_cursor_clip` incessantly will flood the event
            // loop with `WM_MOUSEMOVE` events, and `refresh_os_cursor` is called by
            // `set_cursor_flags` which at times gets called once every iteration of the
            // eventloop.
            if active_cursor_clip != cursor_clip.map(rect_to_tuple) {
                util::set_cursor_clip(cursor_clip)?;
            }
        }

        let cursor_in_client = self.contains(CursorFlags::IN_WINDOW);
        if cursor_in_client {
            util::set_cursor_hidden(self.contains(CursorFlags::HIDDEN));
        } else {
            util::set_cursor_hidden(false);
        }

        Ok(())
    }
}

/// Whether a `WM_WINDOWPOSCHANGED` with these `WINDOWPOS` flags can have changed the window's frame
/// inset (the distance from its outer frame to its client area): a size change, or a frame change
/// (`SWP_FRAMECHANGED`, after a style change). The inset is computed at `WM_NCCALCSIZE`, which "is
/// sent only when the window's size is being changed" unless `SWP_FRAMECHANGED` is given; a move,
/// a z-order change or an activation alone leaves it.
pub(crate) fn frame_may_have_changed(flags: u32) -> bool {
    flags & SWP_NOSIZE == 0 || flags & SWP_FRAMECHANGED != 0
}

/// The size type the window is in now — what a `WM_SIZE` sent for it now would carry — from
/// whether it is iconic and zoomed (`IsIconic`, `IsZoomed`): read after the application has
/// handled a `WM_SIZE`, which may have minimized or maximized the window, so that the state
/// reported last is the window's own.
pub(crate) fn live_size_type(iconic: bool, zoomed: bool) -> u32 {
    if iconic {
        SIZE_MINIMIZED
    } else if zoomed {
        SIZE_MAXIMIZED
    } else {
        SIZE_RESTORED
    }
}

/// The `ShowWindow` command `apply_diff` shows a visible window with: `SW_SHOW` for a window to
/// activate (`WindowAttributes::active`); otherwise, at its first show, `SW_SHOWNOACTIVATE`
/// ("Displays a window in its most recent size and position", not activated), and when it is
/// visible already `SW_SHOWNA` ("Displays the window in its current size and position", not
/// activated): `SW_SHOWNOACTIVATE`, like `SW_SHOWNORMAL`, would restore a maximized or minimized
/// window at every other flag change, and the restore and the flag's own change both be reported.
pub(crate) fn show_command(visible: bool, activate: bool) -> SHOW_WINDOW_CMD {
    if activate {
        SW_SHOW
    } else if visible {
        SW_SHOWNA
    } else {
        SW_SHOWNOACTIVATE
    }
}

/// The style `apply_diff` writes to a hidden window: `style`, the flags' own, with the window's
/// live `WS_MAXIMIZE` bit (`live`) in place of the maximized flag's. A hidden window is maximized
/// or restored at its show ([`maximize_command`]), so its bit changes only there, with its
/// geometry.
pub(crate) fn keep_live_maximize(style: WINDOW_STYLE, live: WINDOW_STYLE) -> WINDOW_STYLE {
    (style & !WS_MAXIMIZE) | (live & WS_MAXIMIZE)
}

/// The `ShowWindow` command that applies the maximized flag when the flags change from `new ^ diff`
/// to `new`, if any. A visible maximized window is maximized, and one whose flag was cleared is
/// restored. A hidden window gets neither: `SW_MAXIMIZE` "Activates the window and displays it as
/// a maximized window", and `SW_RESTORE` "Activates and displays the window". It keeps the
/// system's maximized state until its show ([`keep_live_maximize`]), which applies the flag: a
/// maximized one is maximized, and one the system still has maximized (`zoomed_at_show`, read
/// after the show's own command, which may have restored it) while the flag says not is restored.
pub(crate) fn maximize_command(
    diff: WindowFlags,
    new: WindowFlags,
    zoomed_at_show: bool,
) -> Option<SHOW_WINDOW_CMD> {
    if !new.contains(WindowFlags::VISIBLE) {
        None
    } else if new.contains(WindowFlags::MAXIMIZED) {
        Some(SW_MAXIMIZE)
    } else if diff.contains(WindowFlags::MAXIMIZED)
        || (diff.contains(WindowFlags::VISIBLE) && zoomed_at_show)
    {
        Some(SW_RESTORE)
    } else {
        None
    }
}

/// The window's state after a `WM_SIZE` whose type (its `wParam`) is `size_type`, given whether a
/// minimized window is restored maximized (its placement's `WPF_RESTORETOMAXIMIZED`,
/// [`util::restores_maximized`]) and whether the window is fullscreen (winit's own state, as the
/// system has none), or `None` for the types that report another window's change
/// (`SIZE_MAXSHOW`, `SIZE_MAXHIDE`).
///
/// A minimized window is maximized as it returns to, which its placement records, and is
/// fullscreen as winit has it; a maximized or restored one is that, and fullscreen as winit has
/// it.
pub(crate) fn state_after_size(
    size_type: u32,
    restores_maximized: bool,
    fullscreen: bool,
) -> Option<SystemState> {
    let fullscreen = if fullscreen { SystemState::FULLSCREEN } else { SystemState::empty() };
    match size_type {
        SIZE_MINIMIZED => {
            let maximized =
                if restores_maximized { SystemState::MAXIMIZED } else { SystemState::empty() };
            Some(maximized | fullscreen | SystemState::MINIMIZED)
        },
        SIZE_MAXIMIZED => Some(SystemState::MAXIMIZED | fullscreen),
        SIZE_RESTORED => Some(fullscreen),
        _ => None,
    }
}

/// Whether the state `new` is to be reported, given the state last reported and the flags
/// considered: a report goes out when one of them differs.
pub(crate) fn report_needed(
    new: SystemState,
    reported: SystemState,
    considered: SystemState,
) -> bool {
    !((new ^ reported) & considered).is_empty()
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SIZE_MAXHIDE, SIZE_MAXSHOW};

    use super::*;

    #[test]
    fn a_size_message_gives_the_state_the_window_is_in() {
        let none = SystemState::empty();
        let max = SystemState::MAXIMIZED;
        let full = SystemState::FULLSCREEN;
        let min = SystemState::MINIMIZED;
        // Minimized: maximized as the window returns to, from its placement.
        assert_eq!(state_after_size(SIZE_MINIMIZED, false, false), Some(min));
        assert_eq!(state_after_size(SIZE_MINIMIZED, true, false), Some(min | max));
        assert_eq!(state_after_size(SIZE_MINIMIZED, false, true), Some(min | full));
        assert_eq!(state_after_size(SIZE_MINIMIZED, true, true), Some(min | max | full));
        // Restored, to maximized or to normal: what the window is; the placement is a minimized
        // window's.
        assert_eq!(state_after_size(SIZE_MAXIMIZED, false, false), Some(max));
        assert_eq!(state_after_size(SIZE_RESTORED, true, false), Some(none));
        assert_eq!(state_after_size(SIZE_RESTORED, false, false), Some(none));
        // Fullscreen is winit's.
        assert_eq!(state_after_size(SIZE_RESTORED, false, true), Some(full));
        assert_eq!(state_after_size(SIZE_MAXIMIZED, false, true), Some(max | full));
        // Another window's change.
        assert_eq!(state_after_size(SIZE_MAXSHOW, false, false), None);
        assert_eq!(state_after_size(SIZE_MAXHIDE, true, false), None);
    }

    #[test]
    fn a_minimize_reports_the_maximized_flag_the_window_returns_to() {
        let max = SystemState::MAXIMIZED;
        let min = SystemState::MINIMIZED;
        // A handler that minimizes a window it restored from maximized: the window returns to
        // normal, though the state last reported was maximized.
        assert_eq!(state_after_size(SIZE_MINIMIZED, false, false), Some(min));
        // A handler that minimizes a window it maximized: the window returns to maximized, though
        // the state last reported was normal.
        assert_eq!(state_after_size(SIZE_MINIMIZED, true, false), Some(min | max));
    }

    #[test]
    fn the_retain_marker_s_clear_reports_only_a_minimize_or_maximize() {
        let none = SystemState::empty();
        let max = SystemState::MAXIMIZED;
        let full = SystemState::FULLSCREEN;
        let min = SystemState::MINIMIZED;
        let min_max = SystemState::MINIMIZED | SystemState::MAXIMIZED;
        // A minimize made under the marker: reported at its clear.
        assert!(report_needed(min, none, min_max));
        assert!(report_needed(min | max, max, min_max));
        // Only the fullscreen flag differs (a borderless fullscreen's refresh): not reported at
        // the clear, but after the resize to the monitor.
        assert!(!report_needed(full, none, min_max));
        // Nothing differs.
        assert!(!report_needed(max, max, min_max));
        // Every flag is considered by the size and state messages' report.
        assert!(report_needed(full, none, SystemState::all()));
    }

    #[test]
    fn a_window_not_to_activate_is_shown_in_its_current_state_once_visible() {
        // First show: in its most recent size and position, not activated.
        assert_eq!(show_command(false, false), SW_SHOWNOACTIVATE);
        // Visible already: in its current size and position (a maximized window stays so), not
        // activated.
        assert_eq!(show_command(true, false), SW_SHOWNA);
        // A window to activate.
        assert_eq!(show_command(false, true), SW_SHOW);
        assert_eq!(show_command(true, true), SW_SHOW);
    }

    #[test]
    fn a_hidden_window_is_neither_maximized_nor_restored() {
        let max = WindowFlags::MAXIMIZED;
        let other = WindowFlags::RESIZABLE;
        // Another flag written to a hidden maximized window: no command, which would show it.
        assert_eq!(maximize_command(other, max | other, false), None);
        // Maximized, or restored, while hidden: applied at the show.
        assert_eq!(maximize_command(max, max, false), None);
        assert_eq!(maximize_command(max, WindowFlags::empty(), true), None);
        // A visible maximized window is hidden: nothing either.
        assert_eq!(maximize_command(WindowFlags::VISIBLE, max, true), None);
    }

    #[test]
    fn a_visible_window_and_a_show_apply_the_maximized_flag() {
        let max = WindowFlags::MAXIMIZED;
        let vis = WindowFlags::VISIBLE;
        let other = WindowFlags::RESIZABLE;
        // Visible: maximized, restored, and maximized again at another flag's change.
        assert_eq!(maximize_command(max, vis | max, false), Some(SW_MAXIMIZE));
        assert_eq!(maximize_command(max, vis, true), Some(SW_RESTORE));
        assert_eq!(maximize_command(other, vis | max | other, true), Some(SW_MAXIMIZE));
        // Another flag's change on a visible window that is not maximized: nothing.
        assert_eq!(maximize_command(other, vis | other, false), None);
        // A show: a maximized window is maximized; one the system still has maximized while the
        // flag says not (it was restored while hidden) is restored; any other gets nothing.
        assert_eq!(maximize_command(vis, vis | max, false), Some(SW_MAXIMIZE));
        assert_eq!(maximize_command(vis, vis, true), Some(SW_RESTORE));
        assert_eq!(maximize_command(vis, vis, false), None);
    }

    /// **A hidden window's style keeps the system's maximized state**: the window's own
    /// `WS_MAXIMIZE`, set or clear, takes the maximized flag's place, and every other bit is the
    /// flags'.
    #[test]
    fn a_hidden_window_keeps_its_live_maximized_bit() {
        let style = WS_CAPTION | WS_SIZEBOX;
        let (max, vis) = (WS_MAXIMIZE, WS_VISIBLE);
        assert_eq!(keep_live_maximize(style | max, 0), style, "maximized while hidden: not yet");
        assert_eq!(keep_live_maximize(style, max), style | max, "restored while hidden: not yet");
        assert_eq!(keep_live_maximize(style, max | vis), style | max, "only the maximized bit");
    }

    /// **A hidden window is neither maximized nor restored before its show**, on real (hidden,
    /// never shown) windows: one given the maximized flag keeps `IsZoomed` false and its
    /// rectangle, and one the system has maximized keeps `WS_MAXIMIZE` when the flag is cleared.
    #[test]
    fn a_hidden_window_keeps_its_system_maximized_state() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, GetWindowRect};

        let flags = WindowFlags::RESIZABLE | WindowFlags::MAXIMIZABLE;
        let (style, ex_style) = flags.to_window_styles();
        let zoomed = |window| unsafe { IsZoomed(window) } != 0;
        let rect = |window| {
            let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            unsafe { GetWindowRect(window, &mut r) };
            (r.left, r.top, r.right, r.bottom)
        };

        let window = util::hidden_window(style, ex_style);
        let made = rect(window);
        flags.apply_diff(window, flags | WindowFlags::MAXIMIZED);
        assert!(!zoomed(window), "maximized while hidden: not zoomed yet");
        assert_eq!(rect(window), made, "maximized while hidden: its rectangle kept");
        unsafe { DestroyWindow(window) };

        let window = util::hidden_window(style | WS_MAXIMIZE, ex_style);
        assert!(zoomed(window), "gate: made maximized");
        (flags | WindowFlags::MAXIMIZED).apply_diff(window, flags);
        assert!(zoomed(window), "restored while hidden: still zoomed");
        unsafe { DestroyWindow(window) };
    }

    #[test]
    fn only_a_size_or_frame_change_can_change_the_frame_inset() {
        // A move, a z-order change, an activation: no size change, no frame change.
        assert!(!frame_may_have_changed(SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE));
        assert!(!frame_may_have_changed(SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE));
        assert!(!frame_may_have_changed(SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER));
        // A resize, and a frame change at any size.
        assert!(frame_may_have_changed(SWP_NOMOVE | SWP_NOZORDER));
        assert!(frame_may_have_changed(SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED));
    }

    #[test]
    fn the_size_type_the_window_is_in_comes_from_its_styles() {
        assert_eq!(live_size_type(false, false), SIZE_RESTORED);
        assert_eq!(live_size_type(false, true), SIZE_MAXIMIZED);
        // An iconic window is minimized, whether or not it returns to maximized.
        assert_eq!(live_size_type(true, false), SIZE_MINIMIZED);
        assert_eq!(live_size_type(true, true), SIZE_MINIMIZED);
    }

    /// The flags of a window without an owner, as its creation sets them: decorated, resizable,
    /// closable, on the taskbar.
    fn unowned_flags() -> WindowFlags {
        let mut flags =
            WindowFlags::MARKER_DECORATIONS | WindowFlags::RESIZABLE | WindowFlags::CLOSABLE;
        flags.set_owned(false);
        flags
    }

    fn app_window(ex_style: WINDOW_EX_STYLE) -> bool {
        ex_style & WS_EX_APPWINDOW != 0
    }

    #[test]
    fn an_owned_window_is_not_put_on_the_taskbar() {
        let mut flags = unowned_flags();
        assert!(app_window(flags.to_window_styles().1), "without an owner: on the taskbar");
        flags.set_owned(true);
        assert!(!app_window(flags.to_window_styles().1), "owned: not on the taskbar");
        flags.set_owned(false);
        assert!(app_window(flags.to_window_styles().1), "without an owner again: on it again");
    }

    #[test]
    fn a_child_or_anchored_window_keeps_its_owner() {
        assert!(unowned_flags().owner_settable().is_ok(), "a top-level window");
        assert!((unowned_flags() | WindowFlags::CHILD).owner_settable().is_err(), "a child");
        assert!((unowned_flags() | WindowFlags::ANCHORED).owner_settable().is_err(), "anchored");
    }

    /// **A window given an owner after its creation leaves the taskbar, and returns to it once it
    /// is without an owner again**: on a real (hidden, never shown) window, its owner, its flags
    /// and its extended style follow.
    #[test]
    fn a_window_given_an_owner_leaves_the_taskbar_and_returns_without_one() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, GW_OWNER, GetWindow, WS_OVERLAPPEDWINDOW,
        };

        let flags = unowned_flags();
        let (style, ex_style) = flags.to_window_styles();
        let window = util::hidden_window(style, ex_style);
        let owner = util::hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let state = Mutex::new(WindowState::new(
            &WindowAttributes::default(),
            &WindowAttributesWindows::default(),
            1.0,
            Theme::Light,
            None,
        ));
        state.lock().unwrap().set_window_flags_in_place(|f| *f = flags);
        let live = || app_window(unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32);
        let flagged = || state.lock().unwrap().window_flags.contains(WindowFlags::ON_TASKBAR);
        assert!(live() && flagged(), "gate: made on the taskbar");

        WindowState::set_owner(&state, window, Some(owner)).unwrap();
        assert_eq!(unsafe { GetWindow(window, GW_OWNER) }, owner, "owned");
        assert!(!flagged(), "owned: its flags off the taskbar");
        assert!(!live(), "owned: its extended style off the taskbar");

        WindowState::set_owner(&state, window, None).unwrap();
        assert!(unsafe { GetWindow(window, GW_OWNER) }.is_null(), "without an owner");
        assert!(flagged() && live(), "without an owner: on the taskbar again");

        unsafe { DestroyWindow(owner) };
        unsafe { DestroyWindow(window) };
    }

    /// **A window always on top keeps its level when given an owner that is not, whatever the
    /// setter's walk reads**: on a real (hidden, never shown) window, with the walk failing (a
    /// window destroyed under it) or missing the owner, its flags still hold `ALWAYS_ON_TOP` and
    /// its extended style `WS_EX_TOPMOST`: across the bands the bands decide, and the window is
    /// not placed after its owner, which would end its topmost status.
    #[test]
    fn a_window_always_on_top_given_an_owner_that_is_not_keeps_its_level() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, GW_OWNER, GetWindow, WS_OVERLAPPEDWINDOW,
        };

        fn walk_failed(_: HWND, _: HWND) -> io::Result<bool> {
            Err(io::Error::from_raw_os_error(1400))
        }
        fn walk_missed(_: HWND, _: HWND) -> io::Result<bool> {
            Ok(false)
        }

        for reading in [walk_failed, walk_missed] {
            let flags = unowned_flags() | WindowFlags::ALWAYS_ON_TOP;
            let (style, ex_style) = flags.to_window_styles();
            let window = util::hidden_window(style, ex_style);
            let owner = util::hidden_window(WS_OVERLAPPEDWINDOW, 0);
            let state = Mutex::new(WindowState::new(
                &WindowAttributes::default(),
                &WindowAttributesWindows::default(),
                1.0,
                Theme::Light,
                None,
            ));
            state.lock().unwrap().set_window_flags_in_place(|f| *f = flags);
            assert!(util::topmost(window).unwrap(), "gate: made topmost");

            WindowState::set_owner_with(&state, window, Some(owner), reading).unwrap();
            assert_eq!(unsafe { GetWindow(window, GW_OWNER) }, owner, "owned");
            let level = state.lock().unwrap().window_flags.contains(WindowFlags::ALWAYS_ON_TOP);
            assert!(level, "its flags: always on top");
            assert!(util::topmost(window).unwrap(), "its band: topmost");

            unsafe { DestroyWindow(owner) };
            unsafe { DestroyWindow(window) };
        }
    }

    /// **Giving a window an owner, or taking it away, writes only its taskbar style**: on a real
    /// (hidden, never shown) window, styles set on it directly, which its flags do not hold
    /// (`WS_DISABLED`, which `EnableWindow` sets, and `WS_EX_LAYERED`), are kept, and it stays
    /// hidden.
    #[test]
    fn a_window_given_an_owner_keeps_its_other_styles() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, IsWindowVisible, WS_DISABLED, WS_OVERLAPPEDWINDOW,
        };

        let flags = unowned_flags();
        let (style, ex_style) = flags.to_window_styles();
        let window = util::hidden_window(style | WS_DISABLED, ex_style | WS_EX_LAYERED);
        let owner = util::hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let state = Mutex::new(WindowState::new(
            &WindowAttributes::default(),
            &WindowAttributesWindows::default(),
            1.0,
            Theme::Light,
            None,
        ));
        state.lock().unwrap().set_window_flags_in_place(|f| *f = flags);
        let styles = || unsafe {
            (GetWindowLongW(window, GWL_STYLE) as u32, GetWindowLongW(window, GWL_EXSTYLE) as u32)
        };
        let (made, made_ex) = styles();
        assert!(made & WS_DISABLED != 0 && made_ex & WS_EX_LAYERED != 0, "gate: made with both");
        assert!(app_window(made_ex), "gate: made on the taskbar");

        WindowState::set_owner(&state, window, Some(owner)).unwrap();
        assert_eq!(styles(), (made, made_ex & !WS_EX_APPWINDOW), "owned: its taskbar style only");
        WindowState::set_owner(&state, window, None).unwrap();
        assert_eq!(styles(), (made, made_ex), "without an owner: its taskbar style only");
        assert_eq!(unsafe { IsWindowVisible(window) }, 0, "still hidden");

        unsafe { DestroyWindow(owner) };
        unsafe { DestroyWindow(window) };
    }
}
