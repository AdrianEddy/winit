//! # Winit's Wayland backend.
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.
//! * `wayland-csd-adwaita-notitlebar`.

#![allow(clippy::mutable_key_type)]
#![warn(clippy::exhaustive_enums)]

use std::ffi::c_void;
use std::hash::BuildHasher;
use std::ptr::NonNull;

use dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shm::slot::{Buffer, CreateBufferError, SlotPool};
use wayland_client::protocol::wl_shm::Format;
use winit_core::data_transfer::DataTransferId;
use winit_core::event_loop::ActiveEventLoop as CoreActiveEventLoop;
use winit_core::monitor::MonitorHandle as CoreMonitorHandle;
use winit_core::window::{
    ActivationToken, PlatformWindowAttributes, Window as CoreWindow, WindowId,
};

macro_rules! os_error {
    ($error:expr) => {{ winit_core::error::OsError::new(line!(), file!(), $error) }};
}

mod data_transfer;
mod dialog;
mod event_loop;
mod output;
mod popup;
mod seat;
mod state;
mod types;
mod window;

pub use self::data_transfer::{DataOffer, DragSource, MimeData, MimeType};
pub use self::event_loop::{ActiveEventLoop, EventLoop};
pub use self::popup::Popup;
pub use self::window::Window;
use crate::dialog::Dialog;

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;

    /// A count that grows by one at each change to the monitors, or [`None`] if the
    /// [`ActiveEventLoop`] does not use Wayland.
    ///
    /// A change is a `wl_output` described for the first time (its first `done`), a later change
    /// to its description (each later `done`), or the removal of one described (the global's
    /// `global_remove`).
    /// The count moves once the monitor lists hold the change, and the event loop then runs
    /// [`ApplicationHandler::about_to_wait`] even if nothing else happened: an application that
    /// keeps the count it last read can compare it there, and read
    /// [`ActiveEventLoop::available_monitors`] again when it differs. That list holds only the
    /// outputs described so far, and changes only where the count moves.
    ///
    /// [`ApplicationHandler::about_to_wait`]: winit_core::application::ApplicationHandler::about_to_wait
    /// [`ActiveEventLoop::available_monitors`]: winit_core::event_loop::ActiveEventLoop::available_monitors
    fn monitors_generation(&self) -> Option<u64>;

    /// A count that grows by one each time a window's surface enters or leaves a monitor, or
    /// [`None`] if the [`ActiveEventLoop`] does not use Wayland.
    ///
    /// The compositor tells a surface which outputs it is on (`wl_surface.enter` and
    /// `wl_surface.leave`), and [`Window::current_monitor`] is the first of this event loop's
    /// monitors it entered. A monitor is an output in [`ActiveEventLoop::available_monitors`]: the
    /// proxy that another library on the same connection bound for an output is not one, nor is an
    /// output the compositor removed, and the count ignores their enters and leaves. A monitor's
    /// listing counts as an enter of every window's surface already on the output (the
    /// compositor may send the enter before the output's description is done), and its removal
    /// as a leave of every window's surface that was on it, whether or not the compositor sends
    /// the leave. Wayland reports no window
    /// position, so no [`WindowEvent::Moved`] announces that a window is on
    /// another monitor, and a window that keeps its scale gets no
    /// [`WindowEvent::ScaleFactorChanged`] for it either: where it first lands, or when it is
    /// dragged to a monitor of the same scale. The count moves for each enter and leave of a
    /// window's or popup's surface, and the event loop
    /// then runs [`ApplicationHandler::about_to_wait`] even if nothing else happened: an
    /// application that keeps the count it last read can compare it there, and read its windows'
    /// [`Window::current_monitor`] again when it differs.
    ///
    /// [`Window::current_monitor`]: winit_core::window::Window::current_monitor
    /// [`WindowEvent::Moved`]: winit_core::event::WindowEvent::Moved
    /// [`WindowEvent::ScaleFactorChanged`]: winit_core::event::WindowEvent::ScaleFactorChanged
    /// [`ApplicationHandler::about_to_wait`]: winit_core::application::ApplicationHandler::about_to_wait
    /// [`ActiveEventLoop::available_monitors`]: winit_core::event_loop::ActiveEventLoop::available_monitors
    fn window_outputs_generation(&self) -> Option<u64>;

    /// Read again, away from the event loop's thread, the desktop settings that client-side
    /// decorations are drawn with (the color scheme, the title bar font and the button layout),
    /// and draw every window's decorations with them once read.
    ///
    /// The settings are read when the event loop is created, or, where the compositor can decorate
    /// windows itself, for the first window that shows decorations of its own; and, depending on
    /// [`set_decoration_settings_refresh`], whenever a window begins to show such. An application
    /// that follows the desktop's changes (the settings portal's `SettingChanged` signal for
    /// `org.freedesktop.appearance` `color-scheme`, or `org.gnome.desktop.wm.preferences`
    /// `titlebar-font` or `button-layout`) calls this when they change. Does nothing without the
    /// `sctk-adwaita` feature, if the compositor allows no client-side decorations, or if the
    /// [`ActiveEventLoop`] does not use Wayland.
    ///
    /// [`set_decoration_settings_refresh`]: Self::set_decoration_settings_refresh
    fn reload_decoration_settings(&self);

    /// Set when the decoration settings are read again besides on [`reload_decoration_settings`]
    /// and while a setting could not be read. The default is
    /// [`DecorationSettingsRefresh::OnWindowCreation`]. Does nothing if the [`ActiveEventLoop`]
    /// does not use Wayland.
    ///
    /// The reads that retry a setting that could not be read (four at most behind each read that
    /// was asked for, after 0.25, 1, 4 and 16 seconds) run on the event loop's timer: an
    /// application that waits on the event loop's file descriptor itself gets them when it next
    /// pumps the event loop.
    ///
    /// [`reload_decoration_settings`]: Self::reload_decoration_settings
    fn set_decoration_settings_refresh(&self, refresh: DecorationSettingsRefresh);
}

/// When the desktop settings that client-side decorations are drawn with are read again, besides
/// on [`ActiveEventLoopExtWayland::reload_decoration_settings`] and while a setting could not be
/// read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DecorationSettingsRefresh {
    /// Also whenever a window begins to show decorations of its own, or its own theme is given up
    /// for the system's, so that it reflects the desktop's current settings: it is drawn at once
    /// with the settings read last, and with the new ones once they are read.
    #[default]
    OnWindowCreation,
    /// Only when the application asks, for an application that follows the desktop's changes
    /// itself.
    OnRequest,
}

impl ActiveEventLoopExtWayland for dyn CoreActiveEventLoop + '_ {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.cast_ref::<ActiveEventLoop>().is_some()
    }

    #[inline]
    fn monitors_generation(&self) -> Option<u64> {
        let event_loop = self.cast_ref::<ActiveEventLoop>()?;
        Some(event_loop.state.borrow().monitors_generation)
    }

    #[inline]
    fn window_outputs_generation(&self) -> Option<u64> {
        let event_loop = self.cast_ref::<ActiveEventLoop>()?;
        Some(event_loop.state.borrow().window_outputs_generation)
    }

    fn reload_decoration_settings(&self) {
        #[cfg(feature = "sctk-adwaita")]
        if let Some(event_loop) = self.cast_ref::<ActiveEventLoop>() {
            let settings = event_loop.state.borrow().decoration_settings.clone();
            if let Some(settings) = settings {
                settings.request(window::csd_settings::ReadKind::Full);
            }
        }
    }

    fn set_decoration_settings_refresh(&self, refresh: DecorationSettingsRefresh) {
        #[cfg(feature = "sctk-adwaita")]
        if let Some(event_loop) = self.cast_ref::<ActiveEventLoop>()
            && let Some(settings) = &event_loop.state.borrow().decoration_settings
        {
            settings.set_refresh(refresh);
        }
        #[cfg(not(feature = "sctk-adwaita"))]
        let _ = refresh;
    }
}

/// Additional methods on [`MonitorHandle`] that are specific to Wayland.
///
/// [`MonitorHandle`]: winit_core::monitor::MonitorHandle
pub trait MonitorHandleExtWayland {
    /// The monitor's rectangle in the compositor's logical space, in which windows are placed and
    /// sized: its position and size as `xdg_output` describes them, or [`None`] if the monitor is
    /// not a Wayland output or the compositor has described no size for it.
    ///
    /// [`MonitorHandleProvider::position`] is the logical position times the output's integer
    /// scale, and the current video mode is the output's size in its own pixels. At a fractional
    /// scale the compositor advertises that scale rounded up (a `wl_output` scale of 2 for 1.5), so
    /// the mode divided by the monitor's [`scale_factor`] is not its logical size; this rectangle
    /// is. Without `xdg_output`, or where its size is the mode's on a scaled output (which Mutter
    /// sent in error), it is the `wl_output` position with the current mode's size divided by the
    /// output's scale, rounded half away from zero. A compositor that sends an `xdg_output`
    /// position and no size, or a `wl_output` with no current mode and no `xdg_output`, has
    /// described no size.
    ///
    /// [`MonitorHandleProvider::position`]: winit_core::monitor::MonitorHandleProvider::position
    /// [`scale_factor`]: winit_core::monitor::MonitorHandleProvider::scale_factor
    fn logical_rect(&self) -> Option<(LogicalPosition<i32>, LogicalSize<i32>)>;
}

impl MonitorHandleExtWayland for CoreMonitorHandle {
    #[inline]
    fn logical_rect(&self) -> Option<(LogicalPosition<i32>, LogicalSize<i32>)> {
        let rect = self.cast_ref::<output::MonitorHandle>()?.logical_geometry();
        let size = rect.size();
        (size.width > 0 && size.height > 0).then(|| (rect.position(), size))
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

/// Additional methods when building event loop that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;
}

impl WindowExtWayland for dyn CoreWindow + '_ {
    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        if let Some(window) = self.cast_ref::<Window>() {
            return window.xdg_toplevel();
        }
        self.cast_ref::<Dialog>()?.xdg_toplevel()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplicationName {
    pub(crate) general: String,
    pub(crate) instance: String,
}

/// Window attributes methods specific to Wayland.
#[derive(Debug, Default, Clone)]
pub struct WindowAttributesWayland {
    pub(crate) name: Option<ApplicationName>,
    pub(crate) activation_token: Option<ActivationToken>,
    pub(crate) prefer_csd: bool,
}

impl WindowAttributesWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    #[inline]
    pub fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.name = Some(ApplicationName { general: general.into(), instance: instance.into() });
        self
    }

    /// Sets an activation token to use when creating the window.
    ///
    /// The activation token allows the compositor to grant focus to the new window,
    /// overriding focus-stealing prevention. Obtain a token via
    /// [`Window::request_activation_token`].
    #[inline]
    pub fn with_activation_token(mut self, token: ActivationToken) -> Self {
        self.activation_token = Some(token);
        self
    }

    /// Builds the window with a given preference for client-side decorations.
    ///
    /// When set to `true`, the window will tell the compositor that it prefers
    /// client-side decorations, even if server-side decorations are available.
    /// When set to `false` (the default), the window will indicate a preference
    /// for server-side decorations.
    #[inline]
    pub fn with_prefer_csd(mut self, prefer_csd: bool) -> Self {
        self.prefer_csd = prefer_csd;
        self
    }
}

impl PlatformWindowAttributes for WindowAttributesWayland {
    fn box_clone(&self) -> Box<dyn PlatformWindowAttributes> {
        Box::from(self.clone())
    }
}

/// Get the WindowId out of the surface.
#[inline]
fn make_wid(surface: &WlSurface) -> WindowId {
    WindowId::from_raw(surface.id().as_ptr() as usize)
}

/// Create a `DataTransferId` for the given data device and serial.
///
/// It's currently unclear if this will result in the same ID when transferring to the same
/// application.
#[inline]
fn make_data_transfer_id(data_device_id: ObjectId, serial: u32) -> DataTransferId {
    const BUILD_HASHER: foldhash::fast::FixedState = foldhash::fast::FixedState::with_seed(0);

    DataTransferId::from_raw(BUILD_HASHER.hash_one((data_device_id, serial)) as i64)
}

/// The default routine does floor, but we need round on Wayland.
fn logical_to_physical_rounded(size: LogicalSize<u32>, scale_factor: f64) -> PhysicalSize<u32> {
    let width = size.width as f64 * scale_factor;
    let height = size.height as f64 * scale_factor;
    (width.round(), height.round()).into()
}

/// Converts an image buffer to a Wayland buffer (`wl_buffer`)
fn image_to_buffer(
    width: i32,
    height: i32,
    data: &[u8],
    format: Format,
    pool: &mut SlotPool,
) -> Result<Buffer, CreateBufferError> {
    let (buffer, canvas) = pool.create_buffer(width, height, 4 * width, format)?;

    let data_chunks = data.as_chunks::<4>();
    let canvas_chunks = canvas.as_chunks_mut::<4>();
    for (canvas_chunk, rgba) in canvas_chunks.0.iter_mut().zip(data_chunks.0.iter()) {
        // Alpha in buffer is premultiplied.
        let alpha = rgba[3] as f32 / 255.;
        let r = (rgba[0] as f32 * alpha) as u32;
        let g = (rgba[1] as f32 * alpha) as u32;
        let b = (rgba[2] as f32 * alpha) as u32;
        let color = ((rgba[3] as u32) << 24) + (r << 16) + (g << 8) + b;
        *canvas_chunk = color.to_le_bytes();
    }

    Ok(buffer)
}
