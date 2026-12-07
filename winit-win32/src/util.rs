use std::ffi::{OsStr, OsString, c_void};
use std::iter::once;
use std::ops::BitAnd;
use std::os::windows::prelude::{OsStrExt, OsStringExt};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{io, mem, ptr};

use windows_sys::Win32::Foundation::{HANDLE, HMODULE, HWND, NTSTATUS, POINT, RECT, SetLastError};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MapWindowPoints,
    MonitorFromPoint,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows_sys::Win32::System::SystemServices::IMAGE_DOS_HEADER;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, MONITOR_DPI_TYPE, PROCESS_DPI_AWARENESS,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows_sys::Win32::UI::Input::Pointer::{POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GA_ROOT, GW_HWNDNEXT, GW_OWNER, GWL_EXSTYLE, GWLP_HWNDPARENT, GetAncestor,
    GetClientRect, GetClipCursor, GetCursorPos, GetSystemMetrics, GetWindow, GetWindowInfo,
    GetWindowPlacement, GetWindowRect, GetWindowThreadProcessId, IDC_APPSTARTING, IDC_ARROW,
    IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_MAXIMIZE,
    SW_SHOWMINNOACTIVE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPlacement, SetWindowPos,
    ShowCursor, WINDOW_LONG_PTR_INDEX, WINDOWINFO, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows_sys::core::{BOOL, HRESULT, PCWSTR};
use winit_core::cursor::CursorIcon;
use winit_core::error::{NotSupportedError, RequestError};
use winit_core::event::DeviceId;

macro_rules! os_error {
    ($error:expr) => {{ winit_core::error::OsError::new(line!(), file!(), $error) }};
}

pub fn encode_wide(string: impl AsRef<OsStr>) -> Vec<u16> {
    string.as_ref().encode_wide().chain(once(0)).collect()
}

pub fn decode_wide(mut wide_c_string: &[u16]) -> OsString {
    if let Some(null_pos) = wide_c_string.iter().position(|c| *c == 0) {
        wide_c_string = &wide_c_string[..null_pos];
    }

    OsString::from_wide(wide_c_string)
}

pub fn has_flag<T>(bitset: T, flag: T) -> bool
where
    T: Copy + PartialEq + BitAnd<T, Output = T>,
{
    bitset & flag == flag
}

pub(crate) fn win_to_err(result: BOOL) -> Result<(), io::Error> {
    if result != false.into() { Ok(()) } else { Err(io::Error::last_os_error()) }
}

pub enum WindowArea {
    Outer,
    Inner,
}

impl WindowArea {
    pub fn get_rect(self, hwnd: HWND) -> Result<RECT, io::Error> {
        let mut rect = unsafe { mem::zeroed() };

        match self {
            WindowArea::Outer => {
                win_to_err(unsafe { GetWindowRect(hwnd, &mut rect) })?;
            },
            WindowArea::Inner => unsafe {
                win_to_err(GetClientRect(hwnd, &mut rect))?;
                // To the screen, as one rectangle: a mirrored (right-to-left) window's client
                // origin is its right edge, and `MapWindowPoints` swaps a rectangle's left and
                // right where a window is mirrored, "to ensure that left is not greater than
                // right". It returns 0 on failure, and also for a client area at the screen's
                // origin: only the last error tells them apart.
                SetLastError(0);
                if MapWindowPoints(hwnd, ptr::null_mut(), (&raw mut rect).cast::<POINT>(), 2) == 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(0) {
                        return Err(error);
                    }
                }
            },
        }

        Ok(rect)
    }
}

/// The top-left of `hwnd`'s client area relative to the top-left of its window rectangle, in
/// physical pixels: the offset [`Window::surface_position`] reports. `GetClientRect` cannot give
/// it: its rectangle is in client coordinates, whose "left and top members are zero".
///
/// Both rectangles come from one `GetWindowInfo`, so no move from another thread can fall between
/// two reads. Its window rectangle is `GetWindowRect`'s, which [`Window::outer_position`] reports,
/// and its client rectangle is the client area on the screen, left of right in a mirrored window
/// too (`WindowArea::Inner`'s); Microsoft's page for `WINDOWINFO` names no coordinate space, so the
/// tests pin both against those reads.
///
/// The offset spans whatever the window rectangle has above and left of the client area: the title
/// bar, a menu bar and the frame, with the frame's invisible resize border, which the window
/// rectangle "may include" (`GetWindowRect`) and so [`Window::outer_position`] does too. A window
/// with none of these, a `WS_POPUP` window or a decorated window in fullscreen, has (0, 0). An
/// undecorated window's client area is winit's (`WM_NCCALCSIZE`): the whole window rectangle, so
/// (0, 0); 1 pixel lower with a shadow (`with_undecorated_shadow`); and while maximized (in
/// fullscreen too, if maximized before) the monitor's work area, so the offset is how far the
/// window rectangle reaches past it.
///
/// [`Window::surface_position`]: winit_core::window::Window::surface_position
/// [`Window::outer_position`]: winit_core::window::Window::outer_position
pub fn surface_position(hwnd: HWND) -> Result<(i32, i32), io::Error> {
    let mut info = WINDOWINFO { cbSize: mem::size_of::<WINDOWINFO>() as u32, ..Default::default() };
    win_to_err(unsafe { GetWindowInfo(hwnd, &mut info) })?;
    Ok((info.rcClient.left - info.rcWindow.left, info.rcClient.top - info.rcWindow.top))
}

fn window_placement(hwnd: HWND) -> Result<WINDOWPLACEMENT, io::Error> {
    let mut placement: WINDOWPLACEMENT = unsafe { mem::zeroed() };
    placement.length = mem::size_of::<WINDOWPLACEMENT>() as u32;
    win_to_err(unsafe { GetWindowPlacement(hwnd, &mut placement) })?;
    Ok(placement)
}

/// How far `WINDOWPLACEMENT`'s rectangles are from screen coordinates for `hwnd` at `point`: a
/// top-level window without `WS_EX_TOOLWINDOW` has them "in workspace coordinates", whose origin is
/// the top-left of the work area of the monitor at `point` ("Workspace coordinates differ from
/// screen coordinates in that they take the locations and sizes of application toolbars (including
/// the taskbar) into account", `WINDOWPLACEMENT`).
fn workspace_offset(hwnd: HWND, point: POINT) -> (i32, i32) {
    if unsafe { get_window_long(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW != 0 {
        return (0, 0);
    }
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut info =
        MONITORINFO { cbSize: mem::size_of::<MONITORINFO>() as u32, ..unsafe { mem::zeroed() } };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return (0, 0);
    }
    (info.rcWork.left - info.rcMonitor.left, info.rcWork.top - info.rcMonitor.top)
}

/// The window rectangle `hwnd` is restored to, in screen coordinates: its normal placement
/// (`WINDOWPLACEMENT::rcNormalPosition`), which is where a minimized window is, as opposed to the
/// rectangle `GetWindowRect` gives it while minimized.
pub fn normal_window_rect(hwnd: HWND) -> Result<RECT, io::Error> {
    let placement = window_placement(hwnd)?;
    let mut rect = placement.rcNormalPosition;
    let (dx, dy) = workspace_offset(hwnd, POINT { x: rect.left, y: rect.top });
    rect.left += dx;
    rect.right += dx;
    rect.top += dy;
    rect.bottom += dy;
    Ok(rect)
}

/// Put the window rectangle `hwnd` is restored to (its normal placement) at `(x, y)`, in screen
/// coordinates, its size unchanged, leaving the window as it is: minimized, or hidden
/// ([`normal_placement_at`]). A minimized window needs it: `SetWindowPos` would move the minimized
/// window and leave where it is restored to as it was. Call it on the window's thread, which
/// `SetWindowPlacement` blocks on otherwise.
pub fn set_normal_window_position(hwnd: HWND, x: i32, y: i32) -> Result<(), io::Error> {
    let placement = window_placement(hwnd)?;
    let offset = workspace_offset(hwnd, POINT { x, y });
    let visible = unsafe { IsWindowVisible(hwnd) } != 0;
    let iconic = unsafe { IsIconic(hwnd) } != 0;
    let placement = normal_placement_at(placement, x, y, offset, visible, iconic);
    win_to_err(unsafe { SetWindowPlacement(hwnd, &placement) })
}

/// `placement` with its normal rectangle at `(x, y)` in screen coordinates, `offset` the
/// workspace offset there ([`workspace_offset`]), its size unchanged.
///
/// `SetWindowPlacement` applies `showCmd` too, so it keeps the window as it is: a hidden window
/// hidden, and a minimized one minimized without activating it (`SW_SHOWMINNOACTIVE`; a minimized
/// window placed is not made the active one). And the window is restored normal, at that rectangle:
/// placing a window un-maximizes it, so one minimized from maximized no longer restores maximized
/// (`WPF_RESTORETOMAXIMIZED` cleared).
pub(crate) fn normal_placement_at(
    mut placement: WINDOWPLACEMENT,
    x: i32,
    y: i32,
    (dx, dy): (i32, i32),
    visible: bool,
    iconic: bool,
) -> WINDOWPLACEMENT {
    let rect = &mut placement.rcNormalPosition;
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    *rect = RECT { left: x - dx, top: y - dy, right: x - dx + width, bottom: y - dy + height };
    placement.showCmd = if !visible {
        SW_HIDE as u32
    } else if iconic {
        SW_SHOWMINNOACTIVE as u32
    } else {
        placement.showCmd
    };
    placement.flags &= !WPF_RESTORETOMAXIMIZED;
    placement
}

/// Whether the minimized window `hwnd` is restored maximized: its placement's
/// `WPF_RESTORETOMAXIMIZED` (`WINDOWPLACEMENT`), which the system sets when it minimizes a
/// maximized window, and which placing the window clears ([`normal_placement_at`]); both observed
/// on Windows 11. `false` where the placement cannot be read.
pub fn restores_maximized(hwnd: HWND) -> bool {
    window_placement(hwnd).is_ok_and(|placement| placement.flags & WPF_RESTORETOMAXIMIZED != 0)
}

pub fn is_maximized(window: HWND) -> bool {
    unsafe {
        let mut placement: WINDOWPLACEMENT = mem::zeroed();
        placement.length = mem::size_of::<WINDOWPLACEMENT>() as u32;
        GetWindowPlacement(window, &mut placement);
        placement.showCmd == SW_MAXIMIZE as u32
    }
}

pub fn set_cursor_hidden(hidden: bool) {
    static HIDDEN: AtomicBool = AtomicBool::new(false);
    let changed = HIDDEN.swap(hidden, Ordering::SeqCst) ^ hidden;
    if changed {
        unsafe { ShowCursor(BOOL::from(!hidden)) };
    }
}

pub fn get_cursor_position() -> Result<POINT, io::Error> {
    unsafe {
        let mut point: POINT = mem::zeroed();
        win_to_err(GetCursorPos(&mut point)).map(|_| point)
    }
}

pub fn get_cursor_clip() -> Result<RECT, io::Error> {
    unsafe {
        let mut rect: RECT = mem::zeroed();
        win_to_err(GetClipCursor(&mut rect)).map(|_| rect)
    }
}

/// Sets the cursor's clip rect.
///
/// Note that calling this will automatically dispatch a `WM_MOUSEMOVE` event.
pub fn set_cursor_clip(rect: Option<RECT>) -> Result<(), io::Error> {
    unsafe {
        let rect_ptr = rect.as_ref().map(|r| r as *const RECT).unwrap_or_default();
        win_to_err(ClipCursor(rect_ptr))
    }
}

pub fn get_desktop_rect() -> RECT {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        RECT {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

pub fn is_focused(window: HWND) -> bool {
    window == unsafe { GetActiveWindow() }
}

pub fn is_minimized(window: HWND) -> bool {
    unsafe { IsIconic(window) != false.into() }
}

pub fn get_instance_handle() -> HMODULE {
    // Gets the instance handle by taking the address of the
    // pseudo-variable created by the microsoft linker:
    // https://devblogs.microsoft.com/oldnewthing/20041025-00/?p=37483

    // This is preferred over GetModuleHandle(NULL) because it also works in DLLs:
    // https://stackoverflow.com/questions/21718027/getmodulehandlenull-vs-hinstance

    unsafe extern "C" {
        static __ImageBase: IMAGE_DOS_HEADER;
    }

    unsafe { &__ImageBase as *const _ as _ }
}

pub(crate) fn to_windows_cursor(cursor: CursorIcon) -> PCWSTR {
    match cursor {
        CursorIcon::Default => IDC_ARROW,
        CursorIcon::Pointer => IDC_HAND,
        CursorIcon::Crosshair => IDC_CROSS,
        CursorIcon::Text | CursorIcon::VerticalText => IDC_IBEAM,
        CursorIcon::NotAllowed | CursorIcon::NoDrop => IDC_NO,
        CursorIcon::Grab | CursorIcon::Grabbing | CursorIcon::Move | CursorIcon::AllScroll => {
            IDC_SIZEALL
        },
        CursorIcon::EResize
        | CursorIcon::WResize
        | CursorIcon::EwResize
        | CursorIcon::ColResize => IDC_SIZEWE,
        CursorIcon::NResize
        | CursorIcon::SResize
        | CursorIcon::NsResize
        | CursorIcon::RowResize => IDC_SIZENS,
        CursorIcon::NeResize | CursorIcon::SwResize | CursorIcon::NeswResize => IDC_SIZENESW,
        CursorIcon::NwResize | CursorIcon::SeResize | CursorIcon::NwseResize => IDC_SIZENWSE,
        CursorIcon::Wait => IDC_WAIT,
        CursorIcon::Progress => IDC_APPSTARTING,
        CursorIcon::Help => IDC_HELP,
        _ => IDC_ARROW, // use arrow for the missing cases.
    }
}

// Helper function to dynamically load function pointer as some functions
// may not be available on all Windows platforms supported by winit.
//
// `library` and `function` must be zero-terminated.
pub(super) fn get_function_impl(library: &str, function: &str) -> Option<*const c_void> {
    assert_eq!(library.chars().last(), Some('\0'));
    assert_eq!(function.chars().last(), Some('\0'));

    // Library names we will use are ASCII so we can use the A version to avoid string conversion.
    let module = unsafe { LoadLibraryA(library.as_ptr()) };
    if module.is_null() {
        return None;
    }

    unsafe { GetProcAddress(module, function.as_ptr()) }.map(|function_ptr| function_ptr as _)
}

macro_rules! get_function {
    ($lib:expr, $func:ident) => {
        crate::util::get_function_impl(concat!($lib, '\0'), concat!(stringify!($func), '\0'))
            .map(|f| unsafe { std::mem::transmute::<*const _, $func>(f) })
    };
}

pub type SetProcessDPIAware = unsafe extern "system" fn() -> BOOL;
pub type SetProcessDpiAwareness =
    unsafe extern "system" fn(value: PROCESS_DPI_AWARENESS) -> HRESULT;
pub type SetProcessDpiAwarenessContext =
    unsafe extern "system" fn(value: DPI_AWARENESS_CONTEXT) -> BOOL;
pub type GetDpiForWindow = unsafe extern "system" fn(hwnd: HWND) -> u32;
pub type GetDpiForMonitor = unsafe extern "system" fn(
    hmonitor: HMONITOR,
    dpi_type: MONITOR_DPI_TYPE,
    dpi_x: *mut u32,
    dpi_y: *mut u32,
) -> HRESULT;
pub type EnableNonClientDpiScaling = unsafe extern "system" fn(hwnd: HWND) -> BOOL;
pub type AdjustWindowRectExForDpi = unsafe extern "system" fn(
    rect: *mut RECT,
    dw_style: u32,
    b_menu: BOOL,
    dw_ex_style: u32,
    dpi: u32,
) -> BOOL;

pub type GetPointerFrameInfoHistory = unsafe extern "system" fn(
    pointer_id: u32,
    entries_count: *mut u32,
    pointer_count: *mut u32,
    pointer_info: *mut POINTER_INFO,
) -> BOOL;

pub type SkipPointerFrameMessages = unsafe extern "system" fn(pointer_id: u32) -> BOOL;
pub type GetPointerDeviceRects = unsafe extern "system" fn(
    device: HANDLE,
    pointer_device_rect: *mut RECT,
    display_rect: *mut RECT,
) -> BOOL;

pub type GetPointerTouchInfo =
    unsafe extern "system" fn(pointer_id: u32, touch_info: *mut POINTER_TOUCH_INFO) -> BOOL;
pub type GetPointerPenInfo =
    unsafe extern "system" fn(pointer_id: u32, pen_info: *mut POINTER_PEN_INFO) -> BOOL;

pub(crate) static WIN10_BUILD_VERSION: LazyLock<Option<u32>> = LazyLock::new(|| {
    type RtlGetVersion = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> NTSTATUS;
    let handle = get_function!("ntdll.dll", RtlGetVersion);

    if let Some(rtl_get_version) = handle {
        unsafe {
            let mut vi = OSVERSIONINFOW {
                dwOSVersionInfoSize: 0,
                dwMajorVersion: 0,
                dwMinorVersion: 0,
                dwBuildNumber: 0,
                dwPlatformId: 0,
                szCSDVersion: [0; 128],
            };

            let status = (rtl_get_version)(&mut vi);

            if status >= 0 && vi.dwMajorVersion == 10 && vi.dwMinorVersion == 0 {
                Some(vi.dwBuildNumber)
            } else {
                None
            }
        }
    } else {
        None
    }
});

pub(crate) static GET_DPI_FOR_WINDOW: LazyLock<Option<GetDpiForWindow>> =
    LazyLock::new(|| get_function!("user32.dll", GetDpiForWindow));
pub(crate) static ADJUST_WINDOW_RECT_EX_FOR_DPI: LazyLock<Option<AdjustWindowRectExForDpi>> =
    LazyLock::new(|| get_function!("user32.dll", AdjustWindowRectExForDpi));
pub(crate) static GET_DPI_FOR_MONITOR: LazyLock<Option<GetDpiForMonitor>> =
    LazyLock::new(|| get_function!("shcore.dll", GetDpiForMonitor));
pub(crate) static ENABLE_NON_CLIENT_DPI_SCALING: LazyLock<Option<EnableNonClientDpiScaling>> =
    LazyLock::new(|| get_function!("user32.dll", EnableNonClientDpiScaling));
pub(crate) static SET_PROCESS_DPI_AWARENESS_CONTEXT: LazyLock<
    Option<SetProcessDpiAwarenessContext>,
> = LazyLock::new(|| get_function!("user32.dll", SetProcessDpiAwarenessContext));
pub(crate) static SET_PROCESS_DPI_AWARENESS: LazyLock<Option<SetProcessDpiAwareness>> =
    LazyLock::new(|| get_function!("shcore.dll", SetProcessDpiAwareness));
pub(crate) static SET_PROCESS_DPI_AWARE: LazyLock<Option<SetProcessDPIAware>> =
    LazyLock::new(|| get_function!("user32.dll", SetProcessDPIAware));
pub(crate) static GET_POINTER_FRAME_INFO_HISTORY: LazyLock<Option<GetPointerFrameInfoHistory>> =
    LazyLock::new(|| get_function!("user32.dll", GetPointerFrameInfoHistory));
pub(crate) static SKIP_POINTER_FRAME_MESSAGES: LazyLock<Option<SkipPointerFrameMessages>> =
    LazyLock::new(|| get_function!("user32.dll", SkipPointerFrameMessages));
pub(crate) static GET_POINTER_DEVICE_RECTS: LazyLock<Option<GetPointerDeviceRects>> =
    LazyLock::new(|| get_function!("user32.dll", GetPointerDeviceRects));
pub(crate) static GET_POINTER_TOUCH_INFO: LazyLock<Option<GetPointerTouchInfo>> =
    LazyLock::new(|| get_function!("user32.dll", GetPointerTouchInfo));
pub(crate) static GET_POINTER_PEN_INFO: LazyLock<Option<GetPointerPenInfo>> =
    LazyLock::new(|| get_function!("user32.dll", GetPointerPenInfo));

pub(crate) fn wrap_device_id(id: u32) -> DeviceId {
    DeviceId::from_raw(id as i64)
}

#[inline(always)]
pub(crate) const fn get_xbutton_wparam(x: u32) -> u16 {
    hiword(x)
}

#[inline(always)]
pub(crate) const fn get_x_lparam(x: u32) -> i16 {
    loword(x) as _
}

#[inline(always)]
pub(crate) const fn get_y_lparam(x: u32) -> i16 {
    hiword(x) as _
}

#[inline(always)]
pub(crate) const fn primarylangid(lgid: u16) -> u16 {
    lgid & 0x3ff
}

#[inline(always)]
pub(crate) const fn loword(x: u32) -> u16 {
    (x & 0xffff) as u16
}

#[inline(always)]
pub(crate) const fn hiword(x: u32) -> u16 {
    ((x >> 16) & 0xffff) as u16
}

#[inline(always)]
pub(crate) unsafe fn get_window_long(hwnd: HWND, nindex: WINDOW_LONG_PTR_INDEX) -> isize {
    #[cfg(target_pointer_width = "64")]
    return unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, nindex) };
    #[cfg(target_pointer_width = "32")]
    return unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongW(hwnd, nindex) as isize
    };
}

#[inline(always)]
pub(crate) unsafe fn set_window_long(
    hwnd: HWND,
    nindex: WINDOW_LONG_PTR_INDEX,
    dwnewlong: isize,
) -> isize {
    #[cfg(target_pointer_width = "64")]
    return unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, nindex, dwnewlong)
    };
    #[cfg(target_pointer_width = "32")]
    return unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongW(hwnd, nindex, dwnewlong as i32)
            as isize
    };
}

/// The owner [`set_owner`] gives the top-level window `hwnd` for `owner`, read before anything
/// changes: `owner`'s top-level window. "Only an overlapped or pop-up window can be an owner
/// window; a child window cannot be an owner window": a child named as the owner gives its
/// top-level window (`GetAncestor`'s `GA_ROOT`), as the system "assigns ownership to the top-level
/// parent window of the child window" of a window created with one.
///
/// Refused, with nothing changed:
/// - an owner that is not a window;
/// - an owner of another thread than `hwnd`'s: "Creating a cross-thread parent/child or owner/owned
///   window relationship implicitly attaches the input queues", and positioning a window of a
///   thread whose input queue is attached to the caller's is a synchronous call into that thread
///   (`SWP_ASYNCWINDOWPOS` posts the request only to "different input queues"), which could wait on
///   `hwnd`'s thread;
/// - `hwnd` itself, and a window `hwnd` owns, directly or through its owners: ownership cannot form
///   a cycle.
pub(crate) fn owner_for(hwnd: HWND, owner: HWND) -> Result<HWND, RequestError> {
    let top_level = unsafe { GetAncestor(owner, GA_ROOT) };
    if top_level.is_null() {
        return Err(os_error!(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the owner is not a window"
        ))
        .into());
    }
    let thread = |window| unsafe { GetWindowThreadProcessId(window, ptr::null_mut()) };
    if thread(top_level) != thread(hwnd) {
        return Err(
            NotSupportedError::new("the owner belongs to another thread than the window").into()
        );
    }
    let mut above = top_level;
    for _ in 0..MOST_WINDOWS {
        if above == hwnd {
            return Err(NotSupportedError::new("the window cannot own its owner").into());
        }
        above = owner_of(above).map_err(|error| os_error!(error))?;
        if above.is_null() {
            return Ok(top_level);
        }
    }
    Err(os_error!(io::Error::other("the owner's chain of owners does not end")).into())
}

/// The owner of the window `hwnd`, or null for none: `GetWindow`'s `GW_OWNER`, whose null answer
/// is told from a failure by the last error.
pub(crate) fn owner_of(hwnd: HWND) -> io::Result<HWND> {
    unsafe { SetLastError(0) };
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    if owner.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(0) {
            return Err(error);
        }
    }
    Ok(owner)
}

/// Makes `owner` the owner of the top-level window `hwnd`, or leaves `hwnd` without one for
/// `None`. `owner` is refused as [`owner_for`] refuses it, with nothing changed.
///
/// 1. The owner is written with `SetWindowLongPtrW`'s `GWLP_HWNDPARENT`, which "Sets a new owner
///    for a top-level window", when it changes.
/// 2. "An owned window is always above its owner in the z-order", as one created owned is; but the
///    owner's write moves nothing in the z-order, and a window shown without activation
///    (`SW_SHOWNOACTIVATE`) keeps its place there. A window below its new owner is placed right
///    above it, not activated: right below its owner, then the owner right below it, so it takes
///    its owner's place. Only the window and its owner are named. The window above the owner is
///    not: it can belong to any process, and "A lower-privilege process cannot: Perform a window
///    handle validation of a process running with higher rights", so `SetWindowPos` naming it fails
///    with `ERROR_ACCESS_DENIED`. Windows keeps each window's owned windows above it as it moves,
///    and its owner below it (the calls do not pass `SWP_NOOWNERZORDER`, which "Does not change the
///    owner window's position in the Z order" and leaves a moved window's owned windows where they
///    were), and "Any window (for example, a dialog box) owned by a topmost window is itself made a
///    topmost window": a window placed above a topmost owner is topmost, and the owner stays so.
///
///    Whether the window is below its owner is decided by the two windows' bands when they differ
///    ([`restacks`]): their `WS_EX_TOPMOST`, read before anything is written. Every topmost window
///    is above every window that is not, so a window that is not topmost is below a topmost owner,
///    and is placed; and a topmost window is above an owner that is not ("A non-topmost window can
///    own a topmost window") and is left where it is: placed after that owner, it would leave its
///    band ("If a topmost window is repositioned to the bottom (HWND_BOTTOM) of the Z order or
///    after any non-topmost window, it is no longer topmost").
///
///    Within one band it is a best-effort reading, not a guarantee: a walk down the list of windows
///    from the window ([`is_above`]), which other processes' windows can move under, as
///    `GetWindow`'s documentation warns of a `GetWindow` loop ("risks being caught in an infinite
///    loop or referencing a handle to a window that has been destroyed"). A window read above its
///    owner is not moved, as a window created owned, which Windows places at the top of its band,
///    is not. A walk that fails reads nothing, and the window is placed: within one band, placing
///    it is right whether it was below its owner or above it. Another process's window moved at
///    the right moment during the walk can make a window below its owner read as above it; it is
///    then left there until either window's place in the z-order next changes.
///
/// The result is the calls' results, as their documentation gives them: "If the function succeeds,
/// the return value is nonzero" (`SetWindowPos`). The order is not read back after the calls: a
/// window's procedure that refuses its move in `WM_WINDOWPOSCHANGING` is the application's own, and
/// a later move by another process is that process's. The first call that fails is the error,
/// naming its step, and the steps after it are not taken.
///
/// `read` is the reading within one band: [`is_above`], or one a test sets.
pub(crate) unsafe fn set_owner(
    hwnd: HWND,
    owner: Option<HWND>,
    read: fn(HWND, HWND) -> io::Result<bool>,
) -> Result<(), RequestError> {
    let owner = match owner {
        Some(owner) => owner_for(hwnd, owner)?,
        None => ptr::null_mut(),
    };
    let failed = |step: &str, error: io::Error| -> RequestError {
        os_error!(io::Error::new(error.kind(), format!("{step}: {error}"))).into()
    };
    let bands = if owner.is_null() {
        None
    } else {
        let window = topmost(hwnd).map_err(|error| failed("reading the window's band", error))?;
        let owner = topmost(owner).map_err(|error| failed("reading the owner's band", error))?;
        Some((window, owner))
    };
    let current = owner_of(hwnd).map_err(|error| failed("reading the window's owner", error))?;
    if current != owner {
        // "If the previous value is zero and the function succeeds, the return value is zero, but
        // the function does not clear the last error information."
        unsafe { SetLastError(0) };
        if unsafe { set_window_long(hwnd, GWLP_HWNDPARENT, owner as isize) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(0) {
                return Err(failed("writing the owner", error));
            }
        }
    }
    let Some((window_topmost, owner_topmost)) = bands else {
        return Ok(());
    };
    if !restacks(window_topmost, owner_topmost, || read(hwnd, owner)) {
        return Ok(());
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    if unsafe { SetWindowPos(hwnd, owner, 0, 0, 0, 0, flags) } == 0 {
        return Err(failed("placing the window right below its owner", io::Error::last_os_error()));
    }
    if unsafe { SetWindowPos(owner, hwnd, 0, 0, 0, 0, flags) } == 0 {
        return Err(failed("placing the owner right below the window", io::Error::last_os_error()));
    }
    Ok(())
}

/// Whether [`set_owner`] places a window right above its owner. Across the bands the bands decide,
/// and `read` is not called: a topmost window is above an owner that is not, and is left; a window
/// that is not topmost is below a topmost owner, and is placed. Within one band, unless `read` (a
/// walk, [`is_above`]) reads the window above its owner; a walk that failed read nothing.
fn restacks(
    window_topmost: bool,
    owner_topmost: bool,
    read: impl FnOnce() -> io::Result<bool>,
) -> bool {
    match (window_topmost, owner_topmost) {
        (true, false) => false,
        (false, true) => true,
        _ => !matches!(read(), Ok(true)),
    }
}

/// Whether the window `hwnd` is in the topmost band: its extended style's `WS_EX_TOPMOST`, read
/// with `GetWindowLongPtrW`, whose zero answer is told from a failure by the last error ("If the
/// function fails, the return value is zero. To get extended error information, call
/// GetLastError").
pub(crate) fn topmost(hwnd: HWND) -> io::Result<bool> {
    unsafe { SetLastError(0) };
    let ex_style = unsafe { get_window_long(hwnd, GWL_EXSTYLE) } as u32;
    if ex_style == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(0) {
            return Err(error);
        }
    }
    Ok(ex_style & WS_EX_TOPMOST != 0)
}

/// The most windows a walk of the z-order steps through: "There is a theoretical limit of 65,536
/// user handles per session".
const MOST_WINDOWS: usize = 65_536;

/// Whether the window `upper` is above the window `lower` in the z-order: `lower` follows it in
/// the list of windows (`GW_HWNDNEXT`). A `GetWindow` loop "risks being caught in an infinite loop
/// or referencing a handle to a window that has been destroyed": the walk fails when a window it
/// stands on is destroyed under it, or when it passes [`MOST_WINDOWS`]. Other processes move their
/// windows while it walks, so the answer is a reading of the order, not a guarantee of it.
pub(crate) fn is_above(upper: HWND, lower: HWND) -> io::Result<bool> {
    let mut next = upper;
    for _ in 0..MOST_WINDOWS {
        // The end of the list sets no error; a destroyed window does.
        unsafe { SetLastError(0) };
        next = unsafe { GetWindow(next, GW_HWNDNEXT) };
        if next.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(0) { Ok(false) } else { Err(error) };
        }
        if next == lower {
            return Ok(true);
        }
    }
    Err(io::Error::other("the z-order walk passed the most windows a session holds"))
}

/// A hidden top-level window of `style` and `ex_style`, of the predefined `STATIC` class, so no
/// class is registered; never shown.
#[cfg(test)]
pub(crate) fn hidden_window(style: u32, ex_style: u32) -> HWND {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::CreateWindowExW;

    let class = encode_wide("STATIC");
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            ptr::null(),
            style,
            100,
            100,
            400,
            300,
            ptr::null_mut(),
            ptr::null_mut(),
            GetModuleHandleW(ptr::null()),
            ptr::null(),
        )
    };
    assert!(!hwnd.is_null(), "CreateWindowExW: {}", io::Error::last_os_error());
    hwnd
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::SystemServices::{
        SE_GROUP_INTEGRITY, SECURITY_MANDATORY_LOW_RID,
    };
    use windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GW_HWNDPREV, GWL_STYLE, GetWindowLongW, SWP_NOACTIVATE,
        SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WS_EX_LAYOUTRTL, WS_MINIMIZE, WS_OVERLAPPEDWINDOW,
        WS_POPUP,
    };

    use super::*;

    /// **A placement written for a window moves its normal rectangle and keeps the window as it
    /// is**: the rectangle at the position, less the workspace offset, its size kept; a hidden
    /// window hidden; a minimized one minimized without activating it (`SW_SHOWMINNOACTIVE`); and
    /// restored normal, as placing a window un-maximizes it (`WPF_RESTORETOMAXIMIZED` cleared).
    #[test]
    fn a_normal_placement_moves_the_rectangle_and_keeps_the_window_as_it_is() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWMINIMIZED, SW_SHOWNORMAL};

        let mut placement: WINDOWPLACEMENT = unsafe { mem::zeroed() };
        placement.length = mem::size_of::<WINDOWPLACEMENT>() as u32;
        placement.rcNormalPosition = RECT { left: 10, top: 20, right: 110, bottom: 220 };
        placement.showCmd = SW_SHOWMINIMIZED as u32;
        placement.flags = WPF_RESTORETOMAXIMIZED;
        let rect = |p: &WINDOWPLACEMENT| {
            let r = p.rcNormalPosition;
            (r.left, r.top, r.right, r.bottom)
        };

        let minimized = normal_placement_at(placement, 300, 400, (5, 7), true, true);
        assert_eq!(rect(&minimized), (295, 393, 395, 593), "at the position, its size kept");
        assert_eq!(minimized.showCmd, SW_SHOWMINNOACTIVE as u32, "minimized, not activated");
        assert_eq!(minimized.flags & WPF_RESTORETOMAXIMIZED, 0, "restored normal, not maximized");

        let hidden = normal_placement_at(placement, 300, 400, (0, 0), false, true);
        assert_eq!(hidden.showCmd, SW_HIDE as u32, "a hidden window stays hidden");

        placement.showCmd = SW_SHOWNORMAL as u32;
        let shown = normal_placement_at(placement, 300, 400, (0, 0), true, false);
        assert_eq!(shown.showCmd, SW_SHOWNORMAL as u32, "a shown window keeps its show state");
    }

    type SetThreadDpiAwarenessContext =
        unsafe extern "system" fn(value: DPI_AWARENESS_CONTEXT) -> DPI_AWARENESS_CONTEXT;

    /// The calling thread per-monitor (v2) DPI aware, as a winit process is
    /// (`dpi::become_dpi_aware`), until dropped. A window it creates is too ("the window that is
    /// created will be associated with the DPI awareness that you set via
    /// SetThreadDpiAwarenessContext"), so nothing read from it is DPI-virtualized, and its frame is
    /// the one its monitor's DPI gives, at any scale. A test process builds no `EventLoop`, so it
    /// is DPI-unaware otherwise.
    struct PerMonitorDpiAware {
        set: SetThreadDpiAwarenessContext,
        previous: DPI_AWARENESS_CONTEXT,
    }

    impl PerMonitorDpiAware {
        fn new() -> Self {
            let set = get_function!("user32.dll", SetThreadDpiAwarenessContext)
                .expect("Windows 10 1607 or later");
            let previous = unsafe { set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            assert!(!previous.is_null(), "per-monitor v2 DPI awareness: Windows 10 1703 or later");
            Self { set, previous }
        }
    }

    impl Drop for PerMonitorDpiAware {
        fn drop(&mut self) {
            unsafe { (self.set)(self.previous) };
        }
    }

    /// A minimized window is placed where it is restored to: its normal placement moves, in screen
    /// coordinates, and it stays minimized and hidden, a tool window too (whose placement is in
    /// screen coordinates).
    #[test]
    fn a_minimized_window_is_placed_where_it_is_restored_to() {
        for ex_style in [0, WS_EX_TOOLWINDOW] {
            let hwnd = hidden_window(WS_OVERLAPPEDWINDOW | WS_MINIMIZE, ex_style);
            assert!(unsafe { IsIconic(hwnd) } != 0, "precondition: minimized ({ex_style:#x})");
            let before = normal_window_rect(hwnd).unwrap();
            assert_eq!((before.left, before.top), (100, 100), "created there ({ex_style:#x})");

            // The premise: a plain move of a minimized window leaves where it is restored to.
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            unsafe { SetWindowPos(hwnd, ptr::null_mut(), 300, 200, 0, 0, flags) };
            let moved = normal_window_rect(hwnd).unwrap();
            assert_eq!(
                (moved.left, moved.top),
                (100, 100),
                "SetWindowPos keeps the normal placement"
            );

            set_normal_window_position(hwnd, 300, 200).unwrap();

            let after = normal_window_rect(hwnd).unwrap();
            assert_eq!((after.left, after.top), (300, 200), "moved ({ex_style:#x})");
            assert_eq!(
                (after.right - after.left, after.bottom - after.top),
                (before.right - before.left, before.bottom - before.top),
                "its size kept ({ex_style:#x})"
            );
            assert!(unsafe { IsIconic(hwnd) } != 0, "still minimized ({ex_style:#x})");
            assert!(unsafe { IsWindowVisible(hwnd) } == 0, "still hidden ({ex_style:#x})");
            unsafe { DestroyWindow(hwnd) };
        }
    }

    /// A window neither minimized nor maximized moves as it is: its normal placement is where it
    /// is.
    #[test]
    fn a_normal_window_moves_where_it_is() {
        let hwnd = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let rect = normal_window_rect(hwnd).unwrap();
        let mut window = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut window) };
        assert_eq!(
            (rect.left, rect.top),
            (window.left, window.top),
            "its normal placement is its rectangle"
        );
        unsafe { DestroyWindow(hwnd) };
    }

    /// The setter as winit runs it: its reading within one band is the walk, [`is_above`].
    unsafe fn set_owner(hwnd: HWND, owner: Option<HWND>) -> Result<(), RequestError> {
        unsafe { super::set_owner(hwnd, owner, is_above) }
    }

    /// Whether the window `hwnd` is in the topmost band (`WS_EX_TOPMOST`).
    fn is_topmost(hwnd: HWND) -> bool {
        topmost(hwnd).unwrap()
    }

    /// The windows of `hwnds` stand in this order, from the top, as the window list reads now.
    fn in_order(hwnds: &[HWND]) -> bool {
        hwnds.windows(2).all(|pair| is_above(pair[0], pair[1]).unwrap())
    }

    /// Places `hwnd` right below `upper`, without activating either.
    fn place_below(hwnd: HWND, upper: HWND) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let placed = unsafe { SetWindowPos(hwnd, upper, 0, 0, 0, 0, flags) };
        assert_ne!(placed, 0, "SetWindowPos: {}", io::Error::last_os_error());
    }

    fn destroy(hwnds: &[HWND]) {
        for &hwnd in hwnds {
            unsafe { DestroyWindow(hwnd) };
        }
    }

    /// **A window given an owner is owned by it and right above it, and unowned again without
    /// one**: the owner is written; a window below its owner takes the owner's place, the owner
    /// right below it, and the windows around them keep their order; a child named as the owner
    /// gives its top-level window.
    #[test]
    fn a_window_given_an_owner_is_owned_by_it_and_right_above_it() {
        use windows_sys::Win32::UI::WindowsAndMessaging::WS_CHILD;

        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let between = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let above = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        // From the top: `above`, the owner, `between`, the window. Other windows of the thread (the
        // input method's, which the system creates with its first window) can stand among them, so
        // their order is asserted, and adjacency only where the setter puts it: right above the
        // owner.
        place_below(owner, above);
        place_below(between, owner);
        place_below(window, between);
        assert!(in_order(&[above, owner, between, window]), "gate: in order");

        unsafe { set_owner(window, Some(owner)) }.unwrap();
        assert_eq!(owner_of(window).unwrap(), owner, "owned by the owner named");
        assert_eq!(unsafe { GetWindow(owner, GW_HWNDPREV) }, window, "right above its owner");
        assert!(in_order(&[above, window, owner, between]), "in the owner's place");
        unsafe { set_owner(window, None) }.unwrap();
        assert!(owner_of(window).unwrap().is_null(), "without an owner again");

        let class = encode_wide("STATIC");
        let child = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                WS_CHILD,
                0,
                0,
                100,
                80,
                owner,
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null(),
            )
        };
        assert!(!child.is_null(), "CreateWindowExW: {}", io::Error::last_os_error());
        unsafe { set_owner(window, Some(child)) }.unwrap();
        assert_eq!(owner_of(window).unwrap(), owner, "by its top-level window");
        unsafe { set_owner(window, None) }.unwrap();
        // The child is destroyed with its parent.
        destroy(&[above, owner, between, window]);
    }

    /// **An owner that cannot be taken is refused, and the window keeps the owner it has**: a
    /// window that no longer exists, the window itself, a window the window owns through another
    /// (a cycle), and a window of another thread.
    #[test]
    fn an_owner_that_cannot_be_taken_is_refused_and_the_owner_kept() {
        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        unsafe { set_owner(window, Some(owner)) }.unwrap();

        let gone = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        destroy(&[gone]);
        let refused = unsafe { set_owner(window, Some(gone)) };
        assert!(matches!(refused, Err(RequestError::Os(_))), "a destroyed window: {refused:?}");
        assert_eq!(owner_of(window).unwrap(), owner, "the owner kept");

        let refused = unsafe { set_owner(window, Some(window)) };
        assert!(matches!(refused, Err(RequestError::NotSupported(_))), "itself: {refused:?}");
        assert_eq!(owner_of(window).unwrap(), owner, "the owner kept");

        let owned = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owned_by_owned = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        unsafe { set_owner(owned, Some(window)) }.unwrap();
        unsafe { set_owner(owned_by_owned, Some(owned)) }.unwrap();
        let refused = unsafe { set_owner(window, Some(owned_by_owned)) };
        assert!(matches!(refused, Err(RequestError::NotSupported(_))), "a cycle: {refused:?}");
        assert_eq!(owner_of(window).unwrap(), owner, "the owner kept");

        let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let foreign = hidden_window(WS_OVERLAPPEDWINDOW, 0);
            hwnd_tx.send(foreign as usize).unwrap();
            let _ = done_rx.recv();
            destroy(&[foreign]);
        });
        let foreign = hwnd_rx.recv().unwrap() as HWND;
        let refused = unsafe { set_owner(window, Some(foreign)) };
        assert!(
            matches!(refused, Err(RequestError::NotSupported(_))),
            "another thread's window: {refused:?}"
        );
        assert_eq!(owner_of(window).unwrap(), owner, "the owner kept");
        done_tx.send(()).unwrap();
        other.join().unwrap();

        destroy(&[owned_by_owned, owned, window, owner]);
    }

    /// **The windows around the window and its owner keep their ownership order**: an owner that
    /// has an owner of its own stays above that one, and a window the window owns stays above the
    /// window.
    #[test]
    fn an_owner_with_an_owner_and_a_window_with_an_owned_window_keep_their_order() {
        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let popup = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owners_owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        unsafe { set_owner(owner, Some(owners_owner)) }.unwrap();
        unsafe { set_owner(popup, Some(window)) }.unwrap();
        // From the top: the owner, its owner, the popup, the window.
        place_below(owners_owner, owner);
        place_below(window, owners_owner);
        assert!(in_order(&[owner, owners_owner, popup, window]), "gate: the window below them all");

        unsafe { set_owner(window, Some(owner)) }.unwrap();
        assert!(
            in_order(&[popup, window, owner, owners_owner]),
            "the popup above the window, above its owner, above the owner's owner"
        );
        destroy(&[popup, window, owner, owners_owner]);
    }

    /// **A window placed above a topmost owner is topmost; a topmost window given an owner that is
    /// not stays as it is**: "Any window (for example, a dialog box) owned by a topmost window is
    /// itself made a topmost window", and "A non-topmost window can own a topmost window". The
    /// owner keeps its band either way.
    #[test]
    fn a_window_given_a_topmost_owner_is_topmost_and_a_topmost_window_stays() {
        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, WS_EX_TOPMOST);
        assert!(is_topmost(owner) && !is_topmost(window), "gate: the bands");
        assert!(is_above(owner, window).unwrap(), "gate: the topmost owner above the window");
        unsafe { set_owner(window, Some(owner)) }.unwrap();
        assert!(is_topmost(window), "the window made topmost");
        assert!(is_above(window, owner).unwrap(), "above its owner");
        assert!(is_topmost(owner), "the owner still topmost");
        destroy(&[window, owner]);

        let window = hidden_window(WS_OVERLAPPEDWINDOW, WS_EX_TOPMOST);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let next = unsafe { GetWindow(window, GW_HWNDNEXT) };
        unsafe { set_owner(window, Some(owner)) }.unwrap();
        assert!(is_topmost(window) && !is_topmost(owner), "the bands kept");
        assert!(is_above(window, owner).unwrap(), "above its owner, across the bands");
        assert_eq!(unsafe { GetWindow(window, GW_HWNDNEXT) }, next, "and not moved");
        destroy(&[window, owner]);
    }

    /// **A minimized owner**: the window is placed above it, and no window's visibility or
    /// minimized state changes.
    #[test]
    fn a_window_given_a_minimized_owner_keeps_its_visibility() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};

        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        unsafe { ShowWindow(owner, SW_SHOWMINNOACTIVE) };
        unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
        let state = || unsafe {
            (IsWindowVisible(window), IsIconic(window), IsWindowVisible(owner), IsIconic(owner))
        };
        let before = state();
        assert_ne!(before.3, 0, "gate: the owner minimized");
        place_below(window, owner);
        unsafe { set_owner(window, Some(owner)) }.unwrap();
        assert!(is_above(window, owner).unwrap(), "above its owner");
        assert_eq!(state(), before, "visibility and minimized state unchanged");
        destroy(&[window, owner]);
    }

    /// A walk that fails, as one does when a window it stands on is destroyed under it
    /// (`ERROR_INVALID_WINDOW_HANDLE`).
    fn walk_failed(_: HWND, _: HWND) -> io::Result<bool> {
        Err(io::Error::from_raw_os_error(1400))
    }

    /// A walk that misses the owner, as one does when a window it stands on is moved below it.
    fn walk_missed(_: HWND, _: HWND) -> io::Result<bool> {
        Ok(false)
    }

    /// A walk that reads the window above its owner, as one does when a window it stands on is
    /// moved right above the owner.
    fn walk_read_above(_: HWND, _: HWND) -> io::Result<bool> {
        Ok(true)
    }

    /// **The setter's decision: across the bands the bands decide, and within one band the
    /// walk**: a topmost window over an owner that is not is left, and a window that is not
    /// topmost under a topmost owner is placed, whatever a walk would read, and no walk is made;
    /// within one band, a window read above its owner is left, and one read below it, or not read
    /// at all, is placed.
    #[test]
    fn across_the_bands_the_bands_decide_and_within_one_the_walk() {
        let walked = std::cell::Cell::new(0);
        let walk = |reading: fn(HWND, HWND) -> io::Result<bool>| {
            let walked = &walked;
            move || {
                walked.set(walked.get() + 1);
                reading(ptr::null_mut(), ptr::null_mut())
            }
        };
        for reading in [walk_failed, walk_missed, walk_read_above] {
            assert!(!restacks(true, false, walk(reading)), "a topmost window over its owner: left");
            assert!(
                restacks(false, true, walk(reading)),
                "a window under its topmost owner: placed"
            );
        }
        assert_eq!(walked.get(), 0, "across the bands, no walk");
        for band in [false, true] {
            assert!(!restacks(band, band, walk(walk_read_above)), "read above its owner: left");
            assert!(restacks(band, band, walk(walk_missed)), "read below its owner: placed");
            assert!(
                restacks(band, band, walk(walk_failed)),
                "a walk that failed read nothing: placed"
            );
        }
        assert_eq!(walked.get(), 6, "within one band, one walk each");
    }

    /// **Across the bands, on real windows, whatever the walk reads**: a topmost window given an
    /// owner that is not keeps its band and its place, with a walk that failed or missed the
    /// owner, where placing it after the owner would have ended its topmost status; a window that
    /// is not topmost given a topmost owner is placed right above it, and made topmost, with a
    /// walk that read it above.
    #[test]
    fn across_the_bands_a_window_keeps_its_band_whatever_the_walk_reads() {
        for reading in [walk_failed, walk_missed] {
            let window = hidden_window(WS_OVERLAPPEDWINDOW, WS_EX_TOPMOST);
            let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
            let next = unsafe { GetWindow(window, GW_HWNDNEXT) };
            unsafe { super::set_owner(window, Some(owner), reading) }.unwrap();
            assert_eq!(owner_of(window).unwrap(), owner, "owned");
            assert!(is_topmost(window) && !is_topmost(owner), "the bands kept");
            assert_eq!(unsafe { GetWindow(window, GW_HWNDNEXT) }, next, "and not moved");
            destroy(&[window, owner]);
        }
        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, WS_EX_TOPMOST);
        unsafe { super::set_owner(window, Some(owner), walk_read_above) }.unwrap();
        assert!(is_topmost(window) && is_topmost(owner), "made topmost, and the owner still so");
        assert_eq!(unsafe { GetWindow(owner, GW_HWNDPREV) }, window, "right above its owner");
        destroy(&[window, owner]);
    }

    /// Whether [`refusing_wndproc`] refuses z-order changes.
    static REFUSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// The windows whose z-order change [`refusing_wndproc`] refused, by handle, in order.
    static REFUSED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

    /// The window procedure of [`a_restack_the_windows_refuse_is_theirs`]'s windows: while
    /// [`REFUSING`] is set, every z-order change is refused (`SWP_NOZORDER` set in
    /// `WM_WINDOWPOSCHANGING`), and the call that asked for it still succeeds. A refused change
    /// is recorded in [`REFUSED`].
    unsafe extern "system" fn refusing_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, SWP_NOZORDER, WINDOWPOS, WM_WINDOWPOSCHANGING,
        };

        if msg == WM_WINDOWPOSCHANGING && REFUSING.load(std::sync::atomic::Ordering::SeqCst) {
            let position = unsafe { &mut *(lparam as *mut WINDOWPOS) };
            if position.flags & SWP_NOZORDER == 0 {
                REFUSED.lock().unwrap().push(hwnd as usize);
            }
            position.flags |= SWP_NOZORDER;
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// **A restack the windows' own procedures refuse is theirs**: each window's procedure refuses
    /// the move the setter asks of it, every call succeeds, so the setter does, with the owner
    /// written; the window is left below its owner, where its procedure kept it. The setter's
    /// result is its calls' results, not a reading of the order after them.
    #[test]
    fn a_restack_the_windows_refuse_is_theirs() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{RegisterClassW, WNDCLASSW};

        let class = encode_wide("winit set_owner refusing window");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(refusing_wndproc),
            hInstance: unsafe { GetModuleHandleW(ptr::null()) },
            lpszClassName: class.as_ptr(),
            ..unsafe { mem::zeroed() }
        };
        unsafe { RegisterClassW(&wc) };
        let refusing = || {
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    ptr::null(),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    100,
                    80,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    GetModuleHandleW(ptr::null()),
                    ptr::null(),
                )
            };
            assert!(!hwnd.is_null(), "CreateWindowExW: {}", io::Error::last_os_error());
            hwnd
        };
        let window = refusing();
        let owner = refusing();
        place_below(window, owner);
        assert!(is_above(owner, window).unwrap(), "gate: the window below its owner");

        REFUSED.lock().unwrap().clear();
        REFUSING.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = unsafe { set_owner(window, Some(owner)) };
        REFUSING.store(false, std::sync::atomic::Ordering::SeqCst);
        let refused = REFUSED.lock().unwrap().clone();
        assert!(
            refused.contains(&(window as usize)) && refused.contains(&(owner as usize)),
            "each window's procedure refused a move: {refused:x?}"
        );
        assert!(result.is_ok(), "the calls succeeded: {result:?}");
        assert_eq!(owner_of(window).unwrap(), owner, "the owner written");
        assert!(is_above(owner, window).unwrap(), "the window left below its owner");
        destroy(&[window, owner]);
    }

    /// The marker the low-integrity half of
    /// [`a_window_is_placed_above_its_owner_under_another_process_s_window`] finds on its command
    /// line: a second test name filter, which matches no test.
    const LOW_INTEGRITY_HALF: &str = "set-owner-low-integrity-half";

    /// What the process at low integrity writes before each line meant for the test.
    const REPORT: &str = "set-owner-report";

    /// How long the low-integrity half may take, from its start to its exit.
    const HALF_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

    /// **A window is placed right above its owner when the window above the owner belongs to a
    /// process with higher rights**: "A lower-privilege process cannot: Perform a window handle
    /// validation of a process running with higher rights", so `SetWindowPos` naming that window
    /// as the one to insert after fails with `ERROR_ACCESS_DENIED`, and the setter names only the
    /// window and its owner.
    ///
    /// The setter runs in a process at low integrity, this test binary started again with a
    /// duplicate of this process's token labelled low ("Designing Applications to Run at a Low
    /// Integrity Level"), which makes the window and its owner. This process, at a higher level,
    /// places a window of its own right above that owner and the window right below it, so the
    /// window above the owner belongs to a process with higher rights than the setter's.
    #[test]
    fn a_window_is_placed_above_its_owner_under_another_process_s_window() {
        use std::io::{BufRead, Write};

        if std::env::args().any(|argument| argument == LOW_INTEGRITY_HALF) {
            return low_integrity_half();
        }
        let level = integrity_level();
        assert!(
            level > SECURITY_MANDATORY_LOW_RID as u32,
            "gate: this process runs above low integrity ({level:#x})"
        );
        let higher = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let (_, test) = module_path!().split_once("::").unwrap();
        let mut child = LowIntegrityChild::start(&format!(
            "{test}::a_window_is_placed_above_its_owner_under_another_process_s_window"
        ));
        let (lines_tx, lines) = std::sync::mpsc::channel::<String>();
        let stdout = child.stdout.take().unwrap();
        // It ends when the child's end of the pipe closes, at the child's exit at the latest.
        let reader = std::thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let _ = lines_tx.send(line);
            }
        });
        let deadline = std::time::Instant::now() + HALF_DEADLINE;
        let mut output = Vec::new();
        let report = |output: &mut Vec<String>| loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = lines.recv_timeout(left).unwrap_or_else(|_| {
                panic!("the low-integrity half reported nothing more:\n{}", output.join("\n"))
            });
            output.push(line.clone());
            // The test harness writes the test's name on the line the half's first report starts.
            if let Some((_, report)) = line.split_once(REPORT) {
                break report.trim().to_owned();
            }
        };

        let windows = report(&mut output);
        let fields: Vec<&str> = windows.split(' ').collect();
        let [window, owner] =
            [0, 1].map(|at| usize::from_str_radix(fields[at], 16).unwrap() as HWND);
        let half_level = u32::from_str_radix(fields[2], 16).unwrap();
        assert_eq!(
            half_level, SECURITY_MANDATORY_LOW_RID as u32,
            "gate: the half runs at low integrity"
        );
        for hwnd in [window, owner] {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            assert_eq!(pid, child.pid, "gate: {hwnd:?} is the half's");
        }
        place_below(owner, higher);
        place_below(window, owner);
        let previous = |hwnd| unsafe { GetWindow(hwnd, GW_HWNDPREV) };
        assert_eq!(previous(owner), higher, "gate: this process's window right above the owner");
        assert!(is_above(owner, window).unwrap(), "gate: the window below its owner");

        child.stdin.write_all(b"set the owner\n").unwrap();
        child.stdin.flush().unwrap();
        let result = report(&mut output);
        assert_eq!(result, "Ok(())", "the setter's result: {output:#?}");
        assert_eq!(previous(owner), window, "right above its owner");
        assert!(
            is_above(higher, window).unwrap(),
            "in the owner's place, below this process's window"
        );
        child.stdin.write_all(b"done\n").unwrap();
        child.stdin.flush().unwrap();
        assert_eq!(child.wait(), Some(0), "the low-integrity half's exit code: {output:#?}");
        reader.join().unwrap();
        destroy(&[higher]);
    }

    /// The test's other half, at low integrity: makes the window and its owner, reports them and
    /// its integrity level, keeps its windows answering (the other process's moves send them
    /// messages) until it is told to go on, sets the owner, reports the result, and keeps its
    /// windows until it is told it is done.
    fn low_integrity_half() {
        use std::io::Write;

        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP,
        };

        let window = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let owner = hidden_window(WS_OVERLAPPEDWINDOW, 0);
        let mut stdout = io::stdout();
        writeln!(
            stdout,
            "{REPORT} {:x} {:x} {:x}",
            window as usize,
            owner as usize,
            integrity_level()
        )
        .unwrap();
        stdout.flush().unwrap();
        let thread = unsafe { GetCurrentThreadId() };
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            unsafe { PostThreadMessageW(thread, WM_APP, 0, 0) };
        });
        let mut msg: MSG = unsafe { mem::zeroed() };
        loop {
            let got = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
            assert!(got > 0, "GetMessageW: {}", io::Error::last_os_error());
            if msg.hwnd.is_null() && msg.message == WM_APP {
                break;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let result = unsafe { set_owner(window, Some(owner)) };
        writeln!(stdout, "{REPORT} {result:?}").unwrap();
        stdout.flush().unwrap();
        // The windows stay until the other half has read their order.
        let _ = io::stdin().read_line(&mut String::new());
        destroy(&[window, owner]);
    }

    /// This process's integrity level: the last sub-authority of its token's label.
    fn integrity_level() -> u32 {
        use windows_sys::Win32::Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        assert_ne!(opened, 0, "OpenProcessToken: {}", io::Error::last_os_error());
        let token = Owned(token, close_handle);
        // A `TOKEN_MANDATORY_LABEL` and the SID it points into, in one buffer.
        let mut buffer = [0u64; 16];
        let mut needed = 0;
        let read = unsafe {
            GetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                buffer.as_mut_ptr().cast(),
                mem::size_of_val(&buffer) as u32,
                &mut needed,
            )
        };
        assert_ne!(read, 0, "GetTokenInformation: {}", io::Error::last_os_error());
        let label = unsafe { &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
        unsafe {
            let count = *GetSidSubAuthorityCount(label.Label.Sid);
            *GetSidSubAuthority(label.Label.Sid, u32::from(count) - 1)
        }
    }

    /// A native resource, released by its function when dropped.
    struct Owned<T: Copy>(T, fn(T));

    impl<T: Copy> Drop for Owned<T> {
        fn drop(&mut self) {
            (self.1)(self.0);
        }
    }

    fn close_handle(handle: HANDLE) {
        unsafe { CloseHandle(handle) };
    }

    /// This test binary, started again at low integrity, its standard input and output pipes to
    /// this process, and a watchdog that ends it at [`HALF_DEADLINE`].
    struct LowIntegrityChild {
        process: Owned<HANDLE>,
        pid: u32,
        stdin: io::PipeWriter,
        stdout: Option<io::PipeReader>,
    }

    impl LowIntegrityChild {
        /// Starts the test `test` in a process with a duplicate of this process's token labelled
        /// low, with [`LOW_INTEGRITY_HALF`] on its command line. It inherits its two pipe ends and
        /// nothing else (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), and this process's environment.
        fn start(test: &str) -> Self {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
            use windows_sys::Win32::Security::{
                AllocateAndInitializeSid, DuplicateTokenEx, FreeSid, GetLengthSid, PSID,
                SECURITY_MANDATORY_LABEL_AUTHORITY, SID_AND_ATTRIBUTES, SecurityImpersonation,
                SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
                TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, TokenPrimary,
            };
            use windows_sys::Win32::System::Threading::{
                CreateProcessAsUserW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetCurrentProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
                OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
                STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
            };

            let (stdin_read, stdin) = io::pipe().unwrap();
            let (stdout, stdout_write) = io::pipe().unwrap();
            let inherited =
                [stdin_read.as_raw_handle() as HANDLE, stdout_write.as_raw_handle() as HANDLE];
            for handle in inherited {
                let set = unsafe {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
                };
                assert_ne!(set, 0, "SetHandleInformation: {}", io::Error::last_os_error());
            }

            let mut token = ptr::null_mut();
            let access =
                TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY;
            let opened = unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) };
            assert_ne!(opened, 0, "OpenProcessToken: {}", io::Error::last_os_error());
            let token = Owned(token, close_handle);
            let mut low = ptr::null_mut();
            let duplicated = unsafe {
                DuplicateTokenEx(
                    token.0,
                    0,
                    ptr::null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut low,
                )
            };
            assert_ne!(duplicated, 0, "DuplicateTokenEx: {}", io::Error::last_os_error());
            let low = Owned(low, close_handle);
            let mut sid = ptr::null_mut();
            let allocated = unsafe {
                AllocateAndInitializeSid(
                    &SECURITY_MANDATORY_LABEL_AUTHORITY,
                    1,
                    SECURITY_MANDATORY_LOW_RID as u32,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    &mut sid,
                )
            };
            assert_ne!(allocated, 0, "AllocateAndInitializeSid: {}", io::Error::last_os_error());
            let sid = Owned(sid, |sid: PSID| {
                unsafe { FreeSid(sid) };
            });
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES { Sid: sid.0, Attributes: SE_GROUP_INTEGRITY as u32 },
            };
            let labelled = unsafe {
                SetTokenInformation(
                    low.0,
                    TokenIntegrityLevel,
                    (&label as *const TOKEN_MANDATORY_LABEL).cast(),
                    mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(sid.0),
                )
            };
            assert_ne!(labelled, 0, "SetTokenInformation: {}", io::Error::last_os_error());

            let mut size = 0;
            unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
            let mut list = vec![0u64; size.div_ceil(8)];
            let attributes: LPPROC_THREAD_ATTRIBUTE_LIST = list.as_mut_ptr().cast();
            let initialized =
                unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) };
            assert_ne!(
                initialized,
                0,
                "InitializeProcThreadAttributeList: {}",
                io::Error::last_os_error()
            );
            let attributes = Owned(attributes, |attributes| {
                unsafe { DeleteProcThreadAttributeList(attributes) };
            });
            let updated = unsafe {
                UpdateProcThreadAttribute(
                    attributes.0,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    inherited.as_ptr().cast(),
                    mem::size_of_val(&inherited),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            assert_ne!(updated, 0, "UpdateProcThreadAttribute: {}", io::Error::last_os_error());

            let mut startup: STARTUPINFOEXW = unsafe { mem::zeroed() };
            startup.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = inherited[0];
            startup.StartupInfo.hStdOutput = inherited[1];
            startup.StartupInfo.hStdError = inherited[1];
            startup.lpAttributeList = attributes.0;

            let exe = std::env::current_exe().unwrap();
            let mut command_line = encode_wide(format!(
                "\"{}\" --exact {test} {LOW_INTEGRITY_HALF} --nocapture --test-threads=1",
                exe.display()
            ));
            let mut information: PROCESS_INFORMATION = unsafe { mem::zeroed() };
            let created = unsafe {
                CreateProcessAsUserW(
                    low.0,
                    ptr::null(),
                    command_line.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT,
                    ptr::null(),
                    ptr::null(),
                    &startup.StartupInfo,
                    &mut information,
                )
            };
            assert_ne!(created, 0, "CreateProcessAsUserW: {}", io::Error::last_os_error());
            close_handle(information.hThread);
            let process = Owned(information.hProcess, close_handle);
            // This process's copies of the child's ends: the pipes close when the child exits.
            drop(stdin_read);
            drop(stdout_write);
            // The watchdog: ends the child at the deadline, so that no wait in this test, a
            // `SetWindowPos` to its windows included, outlives it.
            // The watchdog's own handle, closed by its guard on the watchdog's thread.
            let watched = duplicate(process.0);
            let watched_raw = watched.0 as usize;
            mem::forget(watched);
            std::thread::spawn(move || {
                use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
                use windows_sys::Win32::System::Threading::{
                    TerminateProcess, WaitForSingleObject,
                };

                let watched = Owned(watched_raw as HANDLE, close_handle);
                let deadline = HALF_DEADLINE.as_millis() as u32;
                if unsafe { WaitForSingleObject(watched.0, deadline) } == WAIT_TIMEOUT {
                    unsafe { TerminateProcess(watched.0, 1) };
                }
            });
            Self { process, pid: information.dwProcessId, stdin, stdout: Some(stdout) }
        }

        /// Waits for the process to exit, at most until the watchdog ends it, and answers its exit
        /// code.
        fn wait(&mut self) -> Option<u32> {
            use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
            use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

            let limit = HALF_DEADLINE.as_millis() as u32;
            if unsafe { WaitForSingleObject(self.process.0, limit) } != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0;
            let read = unsafe { GetExitCodeProcess(self.process.0, &mut code) };
            (read != 0).then_some(code)
        }
    }

    impl Drop for LowIntegrityChild {
        /// A half left running by a failed assertion is ended, and its exit waited for; for one
        /// that exited, the termination fails and changes nothing.
        fn drop(&mut self) {
            use windows_sys::Win32::System::Threading::TerminateProcess;

            unsafe { TerminateProcess(self.process.0, 1) };
            let _ = self.wait();
        }
    }

    /// A second handle to `process`, owned by the returned guard.
    fn duplicate(process: HANDLE) -> Owned<HANDLE> {
        use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let mut copy = ptr::null_mut();
        let duplicated = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                process,
                GetCurrentProcess(),
                &mut copy,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        assert_ne!(duplicated, 0, "DuplicateHandle: {}", io::Error::last_os_error());
        Owned(copy, close_handle)
    }

    /// The frame `AdjustWindowRectExForDpi` gives `hwnd` for its styles and DPI: how far its window
    /// rectangle reaches past its client area on each side (left and top negative).
    fn frame_of(hwnd: HWND) -> RECT {
        let adjust = ADJUST_WINDOW_RECT_EX_FOR_DPI.expect("Windows 10 1607 or later");
        let get_dpi = GET_DPI_FOR_WINDOW.expect("Windows 10 1607 or later");
        let mut frame = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let ok = unsafe {
            adjust(
                &mut frame,
                GetWindowLongW(hwnd, GWL_STYLE) as u32,
                false.into(),
                GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
                get_dpi(hwnd),
            )
        };
        assert!(ok != false.into(), "AdjustWindowRectExForDpi: {}", io::Error::last_os_error());
        frame
    }

    /// A titled window's surface position, and its frame's top-left as `AdjustWindowRectExForDpi`
    /// gives it, negated.
    fn titled_window(ex_style: u32) -> ((i32, i32), (i32, i32)) {
        let _aware = PerMonitorDpiAware::new();
        let hwnd = hidden_window(WS_OVERLAPPEDWINDOW, ex_style);
        let position = surface_position(hwnd);
        let frame = frame_of(hwnd);
        unsafe { DestroyWindow(hwnd) };
        (position.unwrap(), (-frame.left, -frame.top))
    }

    /// A titled window's client area starts its frame's width in from the left and its title bar
    /// and frame down from the top: the frame `AdjustWindowRectExForDpi` gives for the window's
    /// styles and DPI, not `GetClientRect`'s (0, 0).
    #[test]
    fn a_titled_window_s_surface_position_is_its_frame() {
        let ((x, y), frame) = titled_window(0);
        assert!(y > x && x >= 0, "a title bar above, a border beside: ({x}, {y})");
        assert_eq!((x, y), frame);
    }

    /// A mirrored (right-to-left) window's client origin is its client area's right edge; its
    /// client area still starts the frame's width in from the window rectangle's left.
    #[test]
    fn a_mirrored_titled_window_s_surface_position_is_its_frame() {
        let ((x, y), frame) = titled_window(WS_EX_LAYOUTRTL);
        assert!(y > x && x >= 0, "a title bar above, a border beside: ({x}, {y})");
        assert_eq!((x, y), frame);
    }

    /// A window without a frame has its client area where the window is.
    #[test]
    fn a_frameless_window_s_surface_position_is_zero() {
        let _aware = PerMonitorDpiAware::new();
        let hwnd = hidden_window(WS_POPUP, 0);
        let position = surface_position(hwnd);
        unsafe { DestroyWindow(hwnd) };
        assert_eq!(position.unwrap(), (0, 0));
    }

    /// `GetWindowInfo` reads the rectangles the separate reads do: its window rectangle is
    /// `GetWindowRect`'s, and its client rectangle `WindowArea::Inner`'s, on the screen and left of
    /// right, the client area the frame's width in from the left, in a mirrored window too.
    #[test]
    fn window_info_reads_the_window_and_client_rectangles_on_the_screen() {
        let _aware = PerMonitorDpiAware::new();
        let edges = |rect: RECT| (rect.left, rect.top, rect.right, rect.bottom);
        for ex_style in [0, WS_EX_LAYOUTRTL] {
            let hwnd = hidden_window(WS_OVERLAPPEDWINDOW, ex_style);
            let mut info =
                WINDOWINFO { cbSize: mem::size_of::<WINDOWINFO>() as u32, ..Default::default() };
            let read = win_to_err(unsafe { GetWindowInfo(hwnd, &mut info) });
            let outer = WindowArea::Outer.get_rect(hwnd);
            let inner = WindowArea::Inner.get_rect(hwnd);
            let frame = frame_of(hwnd);
            unsafe { DestroyWindow(hwnd) };
            read.unwrap();
            let (outer, inner) = (outer.unwrap(), inner.unwrap());
            let style = format!("ex-style {ex_style:#x}");
            assert_eq!(edges(info.rcWindow), edges(outer), "window rectangle, {style}");
            assert_eq!(edges(info.rcClient), edges(inner), "client rectangle, {style}");
            assert_eq!(inner.left - outer.left, -frame.left, "client's left, {style}");
            assert!(inner.left < inner.right, "left of right, {style}");
        }
    }
}
