use std::sync::MutexGuard;
use std::{fmt, io, ptr};

use bitflags::bitflags;
use dpi::{PhysicalPosition, PhysicalSize, Size};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::InvalidateRgn;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, EnableMenuItem, GWL_EXSTYLE, GWL_STYLE, GetLayeredWindowAttributes,
    GetMenu, GetSystemMenu, GetWindowLongW, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsZoomed,
    LWA_ALPHA, LWA_COLORKEY, MF_BYCOMMAND, MF_DISABLED, MF_ENABLED, SC_CLOSE, SHOW_WINDOW_CMD,
    SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SW_SHOW, SW_SHOWNA, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOREPOSITION, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetWindowLongW,
    SetWindowPos, WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPLACEMENT, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_ACCEPTFILES, WS_EX_APPWINDOW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_EX_WINDOWEDGE, WS_MAXIMIZE, WS_MAXIMIZEBOX, WS_MINIMIZE, WS_MINIMIZEBOX,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SIZEBOX, WS_SYSMENU, WS_VISIBLE,
};
use winit_core::error::NotSupportedError;
use winit_core::icon::Icon;
use winit_core::keyboard::ModifiersState;
use winit_core::monitor::Fullscreen;
use winit_core::window::{
    ImeCapabilities, Theme, WindowAttributes, WindowPositioner, WindowState as SystemState,
    WindowType,
};

use crate::{SelectedCursor, WindowAttributesWindows, bands, event_loop, focusable, util};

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

    /// The repair state: set by a level call or an owner change that began writing, until a call's
    /// owner, band and placement writes all succeed and its read-back matches. Its classification
    /// of the windows of the family that winit did not create is kept in the runner's
    /// [`bands::BandTable`], under each classified window.
    pub owner_repair: bool,
    /// Whether the window's always-on-bottom level is owed: set when its masked level becomes
    /// always on bottom, and whenever the window, recorded always on bottom, is moved in the
    /// z-order by anything but its own bottom call; cleared by a successful bottom call, or a
    /// request for another level.
    pub bottom_owed: bool,
    /// The window's own bottom call while it runs, which tells its own `WM_WINDOWPOSCHANGED`,
    /// whose move owes nothing.
    pub bottom_call: BottomCall,
    /// The window's lifetime, which the runner issued at its registration ([`bands::Lifetime`]):
    /// what a level request, the bottom step and the destroy message its `Window` posts compare
    /// with the lifetime the runner holds for the handle, before anything acts on the window
    /// through it.
    pub lifetime: bands::Lifetime,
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

        /// The window can't get the keyboard focus (`Window::set_focusable`).
        const NOT_FOCUSABLE = 1 << 24;

        const EXCLUSIVE_FULLSCREEN_OR_MASK = WindowFlags::ALWAYS_ON_TOP.bits();

        /// Both level flags.
        const LEVEL = WindowFlags::ALWAYS_ON_TOP.bits() | WindowFlags::ALWAYS_ON_BOTTOM.bits();
    }
}

#[derive(Debug, Eq, PartialEq, Hash)]
pub enum ImeState {
    Disabled,
    Enabled,
    Preedit,
}

/// Which level request a flag change is: what is left of it after a level call that could not read
/// the window's family, which writes no band, bottom or knit call ([`WindowFlags::apply_diff`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LevelRequest {
    /// `set_window_level`, and an equal `set_fullscreen`: the flag change is the level's, and ends
    /// there.
    Level,
    /// A changed `set_fullscreen`: the flag change is the fullscreen's own (its markers, styles and
    /// frame refresh), and goes on.
    Fullscreen,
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

            owner_repair: false,
            bottom_owed: false,
            bottom_call: BottomCall::default(),
            lifetime: bands::Lifetime::default(),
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
        let lifetime = this.lifetime;

        drop(this);
        old_flags.apply_diff(window, new_flags, None, lifetime);
    }

    /// A level request (`set_window_level`, an equal `set_fullscreen`): the flag change, with the
    /// level call at the level's place in it, even when no flag changes, and the level call's end
    /// (the bottom level and the read-back) as its last calls. A level declined over a window of
    /// another thread, or a call that failed, is then applied by the same request made again.
    pub fn request_level<F>(this: MutexGuard<'_, Self>, window: HWND, f: F)
    where
        F: FnOnce(&mut WindowFlags),
    {
        if let Some(call) = Self::begin_level_request(this, window, LevelRequest::Level, f) {
            bands::finish_level(call);
        }
    }

    /// A level request whose end the caller runs, with [`bands::finish_level`], once its own later
    /// calls that can move the window have run. A request whose handle no longer names this window
    /// (it was destroyed, and the handle reused) records the level and writes nothing.
    pub fn begin_level_request<F>(
        mut this: MutexGuard<'_, Self>,
        window: HWND,
        request: LevelRequest,
        f: F,
    ) -> Option<bands::LevelCall>
    where
        F: FnOnce(&mut WindowFlags),
    {
        let old_flags = this.window_flags;
        f(&mut this.window_flags);
        let new_flags = this.window_flags;
        // A child window keeps today's single call, and owes nothing.
        if !new_flags.contains(WindowFlags::CHILD) {
            this.bottom_owed = bottom_owed_after(old_flags, new_flags, this.bottom_owed);
        }
        let lifetime = this.lifetime;

        drop(this);
        if !bands::is_this_window(window, lifetime) {
            let id = window as isize;
            tracing::warn!("window level of {id:x}: recorded, the handle names another window");
            return None;
        }
        old_flags.apply_diff(window, new_flags, Some(request), lifetime)
    }

    pub fn set_window_flags_in_place<F>(&mut self, f: F)
    where
        F: FnOnce(&mut WindowFlags),
    {
        f(&mut self.window_flags);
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
    /// has no `WS_EX_APPWINDOW`, which "Forces a top-level window onto the taskbar when the window
    /// is visible"; one without an owner has it (`ON_TASKBAR`).
    pub fn set_owned(&mut self, owned: bool) {
        self.set(WindowFlags::ON_TASKBAR, !owned);
    }

    /// Whether a window with these flags can be given another owner, or why not. A child window
    /// has a parent, and "A window can have either a parent or an owner, or neither, but never both
    /// simultaneously". An anchored window is placed relative to its parent, which Windows keeps as
    /// its owner, so its owner stays the one it was created with.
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

    /// The flags as applied: exclusive fullscreen puts the window always on top.
    pub(crate) fn mask(mut self) -> WindowFlags {
        if self.contains(WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN) {
            self |= WindowFlags::EXCLUSIVE_FULLSCREEN_OR_MASK;
        }
        self
    }

    /// Whether winit's own calls activate the window as they show it: it was created to be
    /// ([`WindowFlags::MARKER_ACTIVATE`]), and it can get the focus.
    pub(crate) fn activates(self) -> bool {
        self.contains(WindowFlags::MARKER_ACTIVATE) && !self.contains(WindowFlags::NOT_FOCUSABLE)
    }

    pub fn to_window_styles(self) -> (WINDOW_STYLE, WINDOW_EX_STYLE) {
        // Required styles to properly support common window functionality like aero snap.
        let mut style = WS_CLIPSIBLINGS;
        let mut style_ex = WS_EX_WINDOWEDGE | WS_EX_ACCEPTFILES;
        if self.contains(WindowFlags::POPUP) {
            style |= WS_POPUP;
            // Don't activate the popup (and thus don't deactivate the parent) when it is shown or
            // clicked, unless the caller requested activation via `WindowAttributes::active`.
            if !self.activates() {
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

        if self.contains(WindowFlags::NOT_FOCUSABLE) {
            style_ex |= WS_EX_NOACTIVATE;
        }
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

    /// Applies the change from `self` to `new` to the window. A level request (`request`) runs the
    /// level call even when no flag changes: its bands and knit at the level's place; its end, the
    /// bottom level and read-back, is returned for the caller to run last. `lifetime` is the
    /// window's ([`bands::Lifetime`]): the level call and the bottom level reach the window's state
    /// through its handle only when the handle still names it, and a level request makes each of
    /// its calls after the level call only while it does.
    fn apply_diff(
        mut self,
        window: HWND,
        mut new: WindowFlags,
        request: Option<LevelRequest>,
        lifetime: bands::Lifetime,
    ) -> Option<bands::LevelCall> {
        self = self.mask();
        new = new.mask();
        let level_request = request.is_some();

        let mut diff = self ^ new;

        if diff == WindowFlags::empty() {
            return if level_request { apply_level(window, new, diff, lifetime) } else { None };
        }

        // Before the first call that can activate the window; lifted after the last one (below).
        if diff.contains(WindowFlags::NOT_FOCUSABLE) && new.contains(WindowFlags::NOT_FOCUSABLE) {
            focusable::set_focusable(window, false);
        }

        // Only a change of visibility shows the window: a show at every flag change would activate
        // a window marked active each time, lift its owner past unrelated windows, and wait on the
        // thread of any window of its family.
        if diff.contains(WindowFlags::VISIBLE) && new.contains(WindowFlags::VISIBLE) {
            let flag = show_command(self.contains(WindowFlags::VISIBLE), new.activates());
            bands::sys::show_window(window, flag);
        }

        let mut level = if level_request { apply_level(window, new, diff, lifetime) } else { None };
        // A level call that could not read the window's family wrote nothing. `set_window_level`'s
        // request ends here: no show command, style write or frame refresh after it. A changed
        // `set_fullscreen`'s flag change is the fullscreen's own, and goes on.
        if request == Some(LevelRequest::Level)
            && level.as_ref().is_some_and(bands::LevelCall::family_unknown)
        {
            return level;
        }
        // A level request makes each later call only while its handle still names the window: the
        // messages the level call and each call below send can destroy it, and its handle can then
        // name another window. The request then ends, and its caller ends its level call.
        let gone = || level_request && !bands::is_this_window(window, lifetime);
        if gone() {
            return level;
        }

        // Read after the show above, which may have restored the window already.
        let zoomed_at_show = diff.contains(WindowFlags::VISIBLE)
            && new.contains(WindowFlags::VISIBLE)
            && unsafe { IsZoomed(window) } != 0;
        if let Some(command) = maximize_command(diff, new, zoomed_at_show) {
            // `SW_MAXIMIZE` and `SW_RESTORE` can activate the window, which can hand the default
            // IME window over after the level call's writes.
            bands::activating(&mut level, || {
                bands::sys::show_window(window, command);
                true
            });
            if gone() {
                return level;
            }
        }

        // Minimize operations should execute after maximize for proper window animations
        if diff.contains(WindowFlags::MINIMIZED) {
            if new.contains(WindowFlags::MINIMIZED) {
                bands::sys::show_window(window, SW_MINIMIZE);
            } else {
                bands::activating(&mut level, || {
                    bands::sys::show_window(window, SW_RESTORE);
                    true
                });
            }

            diff.remove(WindowFlags::MINIMIZED);
        }

        if diff.contains(WindowFlags::CLOSABLE) || new.contains(WindowFlags::CLOSABLE) {
            let flags = MF_BYCOMMAND
                | if new.contains(WindowFlags::CLOSABLE) { MF_ENABLED } else { MF_DISABLED };

            #[cfg(test)]
            bands::trace::native("close menu item", window);
            unsafe {
                EnableMenuItem(GetSystemMenu(window, 0), SC_CLOSE, flags);
            }
        }

        // Also puts a hidden window back out of sight after the minimize block's restore.
        if !new.contains(WindowFlags::VISIBLE) {
            bands::sys::show_window(window, SW_HIDE);
            if gone() {
                return level;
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
                if gone() {
                    return level;
                }

                // This condition is necessary to avoid having an unrestorable window
                if !new.contains(WindowFlags::MINIMIZED) {
                    #[cfg(test)]
                    bands::trace::native("style", window);
                    SetWindowLongW(window, GWL_STYLE, style as i32);
                    if gone() {
                        return level;
                    }
                }
                // Also of a minimized window: its restore writes no style.
                #[cfg(test)]
                bands::trace::native("extended style", window);
                let live = GetWindowLongW(window, GWL_EXSTYLE) as u32;
                let style_ex = extended_style(live, style_ex, has_alpha(window));
                SetWindowLongW(window, GWL_EXSTYLE, style_ex as i32);
                if gone() {
                    return level;
                }

                let mut flags = SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED;

                // We generally don't want style changes here to affect window focus, but a visible
                // window entering fullscreen must be activated (i.e. focused) so that it appears on
                // top of the taskbar, unless it is not to be activated. Only then: any other change
                // would activate a fullscreen window that is not active, and a hidden window would
                // be activated before its show.
                let activates = activates_fullscreen(self, new);
                if !activates {
                    flags |= SWP_NOACTIVATE;
                }

                // Refresh the window frame. Entering fullscreen, it can activate the window, which
                // can hand the default IME window over after the level call's writes.
                let refresh = || bands::sys::set_window_pos(window, ptr::null_mut(), flags);
                if activates {
                    bands::activating(&mut level, refresh);
                } else {
                    refresh();
                }
                if gone() {
                    return level;
                }
                SendMessageW(window, event_loop::SET_RETAIN_STATE_ON_SIZE_MSG_ID.get(), 0, 0);
            }
        }

        // Only now, so that the change itself doesn't activate the window.
        if diff.contains(WindowFlags::NOT_FOCUSABLE) && !new.contains(WindowFlags::NOT_FOCUSABLE) {
            focusable::set_focusable(window, true);
        }

        // The bottom level, owed by this change or before it, after every show and the frame
        // refresh, so nothing later in this change lifts the window again. A level request's, and
        // its read-back, are the caller's to run.
        if !level_request
            && !new.contains(WindowFlags::CHILD)
            && (new & WindowFlags::LEVEL) == WindowFlags::ALWAYS_ON_BOTTOM
        {
            bands::bottom_after_change(window, lifetime);
        }
        level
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

/// The extended style to write to a window that has `live`, for flags whose styles are `flags`
/// ([`WindowFlags::to_window_styles`]). The styles that winit's flags stand for follow the flags;
/// every other one is the application's, set on the window itself, and stays: `WS_EX_TOOLWINDOW`,
/// say.
///
/// `WS_EX_LAYERED` can be either's. The application sets it to give the window an alpha
/// ([`has_alpha`]), and winit sets it with `WS_EX_TRANSPARENT` for a window that ignores the
/// cursor. It is taken away with `WS_EX_TRANSPARENT` from a window without an alpha, and stays
/// otherwise.
fn extended_style(
    live: WINDOW_EX_STYLE,
    flags: WINDOW_EX_STYLE,
    has_alpha: bool,
) -> WINDOW_EX_STYLE {
    let mut of_flags = WS_EX_WINDOWEDGE
        | WS_EX_ACCEPTFILES
        | WS_EX_NOACTIVATE
        | WS_EX_APPWINDOW
        | WS_EX_NOREDIRECTIONBITMAP
        | WS_EX_TRANSPARENT
        | WS_EX_TOPMOST;
    if live & WS_EX_TRANSPARENT != 0 && !has_alpha {
        of_flags |= WS_EX_LAYERED;
    }
    live & !of_flags | flags
}

/// Whether the application gave the window an alpha or a color key (`SetLayeredWindowAttributes`).
/// The full alpha counts for none: Windows reports it, or no attribute at all, for a shown layered
/// window that was never given one.
fn has_alpha(window: HWND) -> bool {
    let (mut alpha, mut given) = (0, 0);
    let read =
        unsafe { GetLayeredWindowAttributes(window, ptr::null_mut(), &mut alpha, &mut given) };
    read != 0 && (given & LWA_COLORKEY != 0 || given & LWA_ALPHA != 0 && alpha < u8::MAX)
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
/// activate ([`WindowFlags::activates`]); otherwise, at its first show, `SW_SHOWNOACTIVATE`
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

/// The level part of a level request, from the masked flags `new` and their change `diff`. A
/// top-level window gets the level call's bands and knit ([`bands::begin_level`]), whose end the
/// caller runs last. A child window gets one call when its level changes: its `WS_EX_TOPMOST` does
/// not follow a band call, so there is no band to read back, and in exclusive fullscreen both level
/// flags put it on top.
fn apply_level(
    window: HWND,
    new: WindowFlags,
    diff: WindowFlags,
    lifetime: bands::Lifetime,
) -> Option<bands::LevelCall> {
    let changed = diff.intersects(WindowFlags::LEVEL);
    // A child window gets the single call. Once the event loop is dropped, the table and its
    // subclasses are gone, and a top-level window gets no call: the single call would be today's
    // group call, which undoes the bands and can wait on another thread. The level stays recorded.
    let call = if !new.contains(WindowFlags::CHILD) {
        if bands::loop_dropped() {
            let id = window as isize;
            tracing::warn!("window level of {id:x}: not applied after the event loop");
            None
        } else {
            bands::begin_level(window, lifetime)
        }
    } else {
        if changed {
            let after = match (
                new.contains(WindowFlags::ALWAYS_ON_TOP),
                new.contains(WindowFlags::ALWAYS_ON_BOTTOM),
            ) {
                (true, _) => HWND_TOPMOST,
                (false, false) => HWND_NOTOPMOST,
                (false, true) => HWND_BOTTOM,
            };
            bands::sys::set_window_pos(window, after, bands::SINGLE_CALL);
        }
        None
    };
    // The call's messages can destroy the window, whose handle can then name another window.
    if changed && bands::is_this_window(window, lifetime) {
        bands::sys::invalidate(window);
    }
    call
}

/// Whether the frame refresh of a change from `old` to `new` activates the window: when a
/// fullscreen flag enters, entering fullscreen or switching between exclusive and borderless, on a
/// window that is visible and to be activated ([`WindowFlags::activates`]). "If this flag
/// [`SWP_NOACTIVATE`] is not set, the window is activated and moved to the top of either the
/// topmost or non-topmost group", hidden or not: a hidden window is activated by its show if it is
/// to be activated, and a window that is not is never activated.
pub(crate) fn activates_fullscreen(old: WindowFlags, new: WindowFlags) -> bool {
    let fullscreen =
        WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN | WindowFlags::MARKER_BORDERLESS_FULLSCREEN;
    new.contains(WindowFlags::VISIBLE)
        && new.activates()
        && !((new & fullscreen) - (old & fullscreen)).is_empty()
}

/// The window's own bottom call while it runs: the window's `WM_WINDOWPOSCHANGING` and
/// `WM_WINDOWPOSCHANGED` messages, recorded as winit's procedure receives them. A message whose
/// flags carry `SWP_NOZORDER` cannot move the window off the bottom and is left out: a nested call
/// that moves no window in the z-order, or the `WM_WINDOWPOSCHANGED` of a frame change a procedure
/// added. At the call's end the call owes nothing only when what remains is exactly the call's
/// own: one `WM_WINDOWPOSCHANGING` that moves the window to `HWND_BOTTOM`, followed either by
/// nothing (a window already at the bottom gets that message alone and is not moved) or by one
/// `WM_WINDOWPOSCHANGED` with the same move. Anything else leaves the level owed: a z-order move a
/// window procedure makes inside the call's messages, before or after passing them on; a
/// procedure above winit's that vetoes or redirects the call's move before passing the message
/// on; a redirect made after passing it on that moves the window; no message at all. What winit's
/// procedure never receives it cannot see: a veto, or a redirect to where the window already
/// stands, made after passing the message on, or some of the messages withheld from it.
///
/// A record of the messages and not their order: winit's procedure sees them in the order the
/// procedures above it pass them on, so a procedure that moves the window before passing the
/// call's own `WM_WINDOWPOSCHANGED` on looks the same as a move nested inside the call's
/// `WM_WINDOWPOSCHANGING`, though the first leaves the window at the top and the second at the
/// bottom. The call carries `SWP_NOOWNERZORDER`, so its own messages read `HWND_BOTTOM` as
/// `WINDOWPOS.hwndInsertAfter` also when the window owns the thread's default IME window (without
/// it, Windows reports that window there).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BottomCall {
    running: bool,
    changing: u32,
    changed: u32,
    /// Every z-order move recorded was to `HWND_BOTTOM`.
    to_bottom: bool,
}

impl BottomCall {
    pub(crate) fn start(&mut self) {
        *self = BottomCall { running: true, to_bottom: true, ..BottomCall::default() };
    }

    /// Ends the call: whether the window's position messages during it were the call's own.
    pub(crate) fn end(&mut self) -> bool {
        let own = self.changing == 1 && self.changed <= 1 && self.to_bottom;
        *self = BottomCall::default();
        own
    }

    /// A `WM_WINDOWPOSCHANGING` of the window, which moves it in the z-order if `z_move` (its
    /// flags lack `SWP_NOZORDER`), to `HWND_BOTTOM` if `to_bottom`.
    pub(crate) fn changing(&mut self, z_move: bool, to_bottom: bool) {
        if self.running && z_move {
            self.changing += 1;
            self.to_bottom &= to_bottom;
        }
    }

    /// A `WM_WINDOWPOSCHANGED` of the window, whose move owes the level by the move rule if
    /// `owes`, and moves the window in the z-order if `z_move`, to `HWND_BOTTOM` if `to_bottom`:
    /// whether the level is owed now. During the call the record decides, at its end.
    pub(crate) fn changed(&mut self, owes: bool, z_move: bool, to_bottom: bool) -> bool {
        if !self.running {
            return owes;
        }
        if z_move {
            self.changed += 1;
            self.to_bottom &= to_bottom;
        }
        false
    }
}

/// Whether a move of the window, a `WM_WINDOWPOSCHANGED` whose `WINDOWPOS.flags` are `swp_flags`,
/// owes its always-on-bottom level again: a change of its place in the z-order (no
/// `SWP_NOZORDER`) while it is recorded always on bottom. That covers its shows, its maximize and
/// restore, a band change, a placement, and a move Windows makes with a window it owns. A child
/// window owes nothing. During the window's own bottom call, [`BottomCall`] decides when.
pub(crate) fn bottom_owed_by_move(flags: WindowFlags, swp_flags: u32) -> bool {
    swp_flags & SWP_NOZORDER == 0
        && flags.contains(WindowFlags::ALWAYS_ON_BOTTOM)
        && !flags.contains(WindowFlags::CHILD)
}

/// Whether the always-on-bottom level is owed after a level request changes the flags from `old` to
/// `new`, given whether it was (`owed`). It is owed again when the masked level becomes always on
/// bottom, which leaving exclusive fullscreen also does; a request for another level clears it; and
/// anything else, an equal request or exclusive fullscreen included, keeps it.
pub(crate) fn bottom_owed_after(old: WindowFlags, new: WindowFlags, owed: bool) -> bool {
    if (old & WindowFlags::LEVEL) != (new & WindowFlags::LEVEL)
        && !new.contains(WindowFlags::ALWAYS_ON_BOTTOM)
    {
        return false;
    }
    let masked = |flags: WindowFlags| flags.mask() & WindowFlags::LEVEL;
    if masked(old) != masked(new) && masked(new) == WindowFlags::ALWAYS_ON_BOTTOM {
        return true;
    }
    owed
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
mod level_tests;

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

        // Windows winit did not create: no lifetime.
        let none = bands::Lifetime::default();
        let window = util::hidden_window(style, ex_style);
        let made = rect(window);
        flags.apply_diff(window, flags | WindowFlags::MAXIMIZED, None, none);
        assert!(!zoomed(window), "maximized while hidden: not zoomed yet");
        assert_eq!(rect(window), made, "maximized while hidden: its rectangle kept");
        unsafe { DestroyWindow(window) };

        let window = util::hidden_window(style | WS_MAXIMIZE, ex_style);
        assert!(zoomed(window), "gate: made maximized");
        (flags | WindowFlags::MAXIMIZED).apply_diff(window, flags, None, none);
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
}
