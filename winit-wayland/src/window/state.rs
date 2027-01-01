//! The state of the window, which is shared with the event-loop.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, Weak};

use dpi::{LogicalPosition, LogicalSize, PhysicalSize, Size};
use foldhash::HashSet;
use sctk::compositor::{CompositorState, Region};
use sctk::globals::GlobalData;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_shm::WlShm;
use sctk::reexports::client::{Proxy, QueueHandle};
use sctk::reexports::csd_frame::{DecorationsFrame, WindowState as XdgWindowState};
use sctk::reexports::protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1;
use sctk::reexports::protocols::wp::text_input::zv3::client::zwp_text_input_v3::ZwpTextInputV3;
use sctk::reexports::protocols::wp::viewporter::client::wp_viewport::WpViewport;
use sctk::reexports::protocols::xdg::shell::client::xdg_toplevel::ResizeEdge as XdgResizeEdge;
use sctk::seat::pointer::{PointerData, ThemedPointer};
use sctk::shell::WaylandSurface;
use sctk::shell::xdg::XdgSurface;
use sctk::shell::xdg::window::WindowConfigure;
use sctk::shm::slot::SlotPool;
use tracing::{info, warn};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols::xdg::shell::client::xdg_toplevel;
use wayland_protocols::xdg::toplevel_icon::v1::client::xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1;
use winit_core::error::{CreateWindowError, InvalidInput, NotSupportedError, RequestError};
use winit_core::monitor::{Fullscreen, MonitorHandle as CoreMonitorHandle};
use winit_core::window::{
    ResizeDirection, Theme, WindowAttributes, WindowId, WindowState as SystemState,
};

use crate::event_loop::OwnedDisplayHandle;
use crate::seat::{ImeWindow, PointerConstraintsState, WinitPointerData, WinitPointerDataExt};
use crate::state::WinitState;
use crate::types::bgr_effects::{BgrEffectManager, SurfaceBlurEffect};
use crate::types::cursor::SelectedCursor;
use crate::types::xdg_toplevel_icon_manager::ToplevelIcon;
use crate::{ActiveEventLoop, logical_to_physical_rounded, output};

mod configure;
mod cursor;
mod frame;
mod ime;
mod window_type;
use cursor::GrabState;
pub use frame::FrameCallbackState;
pub use window_type::WindowType;

#[cfg(feature = "sctk-adwaita")]
pub type WinitFrame = sctk_adwaita::AdwaitaFrame<WinitState>;
#[cfg(not(feature = "sctk-adwaita"))]
pub type WinitFrame = sctk::shell::xdg::fallback_frame::FallbackFrame<WinitState>;

// Minimum window surface size.
const MIN_WINDOW_SIZE: LogicalSize<u32> = LogicalSize::new(2, 1);

/// The largest surface size that an application gives a window, far above any desktop's. With the
/// borders it has to fit the protocol's `i32`, and so has the memory that those are drawn into, at
/// every scale up to 5.
const MAX_WINDOW_SIZE: u32 = (1 << 14) - 1;

/// The surface size that an application gives, in logical pixels: at least one, as a size below
/// that converts to 0, which neither the frame nor the protocol takes, and at most
/// [`MAX_WINDOW_SIZE`].
pub(crate) fn given_surface_size(size: Size, scale_factor: f64) -> LogicalSize<u32> {
    let size: LogicalSize<u32> = size.to_logical(scale_factor);
    LogicalSize::new(size.width.clamp(1, MAX_WINDOW_SIZE), size.height.clamp(1, MAX_WINDOW_SIZE))
}

/// The parent of a window or popup.
pub struct WindowParent {
    /// The id of the parent.
    pub id: WindowId,

    /// Keeps the parent alive for as long as the child exists.
    ///
    /// A parent must never be destroyed before its children: xdg-shell requires nested popups
    /// to be destroyed topmost first, and a dialog should not outlive the window it belongs to.
    /// When the parent is closed, the event loop closes its children as well; their Wayland
    /// objects, and then the parent's, are destroyed once the application drops the children.
    pub state: Arc<Mutex<WindowState>>,
}

impl WindowParent {
    /// Resolves the parent window set in `attributes`, or [`None`] if no parent is set.
    ///
    /// Fails if the parent is not a Wayland window, or not a window of this event loop.
    pub fn from_attributes(
        state: &WinitState,
        attributes: &WindowAttributes,
    ) -> Result<Option<Self>, CreateWindowError> {
        let Some(parent_window_handle) = attributes.parent_window() else { return Ok(None) };
        let rwh_06::RawWindowHandle::Wayland(parent_window_handle) = parent_window_handle else {
            return Err(InvalidInput::new("The parent must be a Wayland window handle").into());
        };

        let id = WindowId::from_raw(parent_window_handle.surface.as_ptr() as usize);
        let Some(parent_state) = state.windows.borrow().get(&id).cloned() else {
            return Err(InvalidInput::new("Unknown parent window id").into());
        };
        Ok(Some(Self { id, state: parent_state }))
    }
}

impl fmt::Debug for WindowParent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Don't print the parent's whole state.
        f.debug_struct("WindowParent").field("id", &self.id).finish_non_exhaustive()
    }
}

/// The state of the window which is being updated from the [`WinitState`].
#[derive(Debug)]
pub struct WindowState {
    /// The connection to Wayland server.
    pub handle: Arc<OwnedDisplayHandle>,

    /// The `Shm` to set cursor.
    pub shm: WlShm,

    /// The pointers observed on the window.
    pub pointers: Vec<Weak<ThemedPointer<WinitPointerData>>>,

    /// The seat and serial of the touch currently down on the window, if any.
    pub touch_down: Option<(WlSeat, u32)>,

    /// The seat and serial of the latest key press, button press, touch down or press of a tablet
    /// tool's tip or button on the window.
    pub last_input: Option<(WlSeat, u32)>,
    /// The seat and serial of the tablet tool currently down on the window, if any.
    pub tablet_down: Option<(WlSeat, u32)>,

    selected_cursor: SelectedCursor,

    /// Whether the cursor is visible.
    pub cursor_visible: bool,

    /// Pointer constraints to lock/confine pointer.
    pub pointer_constraints: Option<Arc<PointerConstraintsState>>,

    /// Queue handle.
    pub queue_handle: QueueHandle<WinitState>,

    /// Theme variant.
    theme: Option<Theme>,

    /// The desktop settings the frame is drawn with, shared with the event loop and every window.
    #[cfg(feature = "sctk-adwaita")]
    decoration_settings: Option<Arc<super::csd_settings::DecorationSettings>>,

    /// The generation of the decoration settings the frame shows (0: the defaults).
    #[cfg(feature = "sctk-adwaita")]
    decoration_generation: u64,

    /// The current window title.
    title: String,

    /// Xdg toplevel icon manager to request icon setting.
    xdg_toplevel_icon_manager: Option<XdgToplevelIconManagerV1>,

    /// The current window toplevel icon
    toplevel_icon: Option<ToplevelIcon>,

    /// A shared pool where to allocate images (used for window icons and custom cursors)
    image_pool: Arc<Mutex<SlotPool>>,

    /// Whether the frame is resizable.
    resizable: bool,

    // NOTE: we can't use simple counter, since it's racy when seat getting destroyed and new
    // is created, since add/removed stuff could be delivered a bit out of order.
    /// Seats that has keyboard focus on that window.
    seat_focus: HashSet<ObjectId>,

    /// The scale factor of the window.
    scale_factor: f64,

    /// Whether the compositor has given the surface's scale: by reporting it, or by implying the
    /// protocol's default (`WinitState::apply_scale_defaults`). Until it has, `scale_factor` is the
    /// placeholder taken at creation.
    scale_reported: bool,

    /// Whether the monitors the surface is on changed since the event loop last judged the
    /// protocol's default scale for it (`WinitState::apply_scale_defaults`).
    scale_default_due: bool,

    /// Whether the window is transparent.
    transparent: bool,

    /// The state of the compositor to create WlRegions.
    compositor: Arc<CompositorState>,

    /// The current cursor grabbing mode.
    cursor_grab_mode: GrabState,

    /// The input method of the window: the state the application requested, and the text inputs
    /// entered on the window.
    ime: ImeWindow<ZwpTextInputV3>,

    /// The surface size of the window, as in without client side decorations.
    size: LogicalSize<u32>,

    /// Whether the CSD fail to create, so we don't try to create them on each iteration.
    csd_fails: bool,

    /// Whether we should decorate the frame.
    decorate: bool,

    /// Whether we should tell the compositor that we prefer drawing decorations ourself.
    prefer_csd: bool,

    /// Min size.
    min_surface_size: LogicalSize<u32>,
    max_surface_size: Option<LogicalSize<u32>>,
    resize_increments: Option<LogicalSize<u32>>,

    /// The size of the window when no states were applied to it. The primary use for it
    /// is to fallback to original window size, before it was maximized, if the compositor
    /// sends `None` for the new size in the configure.
    stateless_size: LogicalSize<u32>,

    /// Initial window size provided by the user. Removed on the first
    /// configure.
    initial_size: Option<Size>,

    /// The minimum and maximum surface sizes and the resize increments the user gave at creation.
    /// Removed on the first configure, which converts them again, at the scale the window has
    /// then.
    initial_min_surface_size: Option<Size>,
    initial_max_surface_size: Option<Size>,
    initial_resize_increments: Option<Size>,

    /// The state of the frame callback.
    frame_callback_state: FrameCallbackState,

    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    blur: Option<SurfaceBlurEffect>,
    blur_manager: Option<BgrEffectManager>,

    /// Whether the client side decorations have pending move operations.
    ///
    /// The value is the serial of the event triggered moved.
    has_pending_move: Option<u32>,

    /// The underlying SCTK window.
    pub window: WindowType,

    // NOTE: The spec says that destroying parent(`window` in our case), will unmap the
    // subsurfaces. Thus to achieve atomic unmap of the client, drop the decorations
    // frame after the `window` is dropped. To achieve that we rely on rust's struct
    // field drop order guarantees.
    /// The window frame, which is created from the configure request.
    frame: Option<WinitFrame>,

    /// Children of this window like popups, dialogs or other windows
    children: Vec<WindowId>,

    /// The event loop's monitors, the only outputs `current_monitor` names.
    monitors: Arc<Mutex<Vec<output::MonitorHandle>>>,

    /// The state last sent in `WindowEvent::StateChanged`.
    reported_state: SystemState,

    /// Parent window if available.
    ///
    /// NOTE: This must stay the last field, so the parent is released only after this
    /// window's own Wayland objects (`window`, `frame`) have been destroyed.
    parent: Option<WindowParent>,
}

impl WindowState {
    /// Create new window state.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        active_event_loop: &ActiveEventLoop,
        winit_state: &WinitState,
        initial_size: Size,
        window: WindowType,
        theme: Option<Theme>,
        prefer_csd: bool,
        scale_factor: f64,
        parent: Option<WindowParent>,
    ) -> Self {
        let handle = active_event_loop.handle.clone();
        let queue_handle = &active_event_loop.queue_handle;
        let compositor = winit_state.compositor_state.clone();
        let pointer_constraints = winit_state.pointer_constraints.clone();
        let viewport = winit_state
            .viewporter_state
            .as_ref()
            .map(|state| state.get_viewport(window.wl_surface(), queue_handle));
        let fractional_scale = winit_state
            .fractional_scaling_manager
            .as_ref()
            .map(|fsm| fsm.fractional_scaling(window.wl_surface(), queue_handle));

        let xdg_toplevel_icon_manager = winit_state
            .xdg_toplevel_icon_manager
            .as_ref()
            .map(|toplevel_icon_manager_state| toplevel_icon_manager_state.global().clone());

        let mut window_state = Self {
            toplevel_icon: None,
            xdg_toplevel_icon_manager,
            blur: None,
            blur_manager: winit_state.blur_manager.clone(),
            compositor,
            handle,
            csd_fails: false,
            cursor_grab_mode: GrabState::new(),
            selected_cursor: Default::default(),
            cursor_visible: true,
            decorate: true,
            prefer_csd,
            fractional_scale,
            frame: None,
            frame_callback_state: FrameCallbackState::None,
            seat_focus: Default::default(),
            has_pending_move: None,
            ime: ImeWindow::default(),
            max_surface_size: None,
            min_surface_size: LogicalSize::new(0, 0),
            resize_increments: None,
            pointer_constraints,
            pointers: Default::default(),
            touch_down: None,
            last_input: None,
            tablet_down: None,
            queue_handle: queue_handle.clone(),
            resizable: true,
            scale_factor,
            scale_reported: false,
            scale_default_due: false,
            shm: winit_state.shm.wl_shm().clone(),
            image_pool: winit_state.image_pool.clone(),
            size: given_surface_size(initial_size, scale_factor),
            stateless_size: given_surface_size(initial_size, scale_factor),
            initial_size: Some(initial_size),
            initial_min_surface_size: None,
            initial_max_surface_size: None,
            initial_resize_increments: None,
            theme,
            #[cfg(feature = "sctk-adwaita")]
            decoration_settings: winit_state.decoration_settings.clone(),
            #[cfg(feature = "sctk-adwaita")]
            decoration_generation: 0,
            title: String::default(),
            transparent: false,
            viewport,
            window,
            children: Default::default(),
            parent,
            monitors: winit_state.monitors.clone(),
            reported_state: SystemState::empty(),
        };

        // The surface takes the window's scale before its first buffer is attached. A newly
        // created surface has a buffer scale of 1.
        if scale_factor != 1.0 {
            window_state.set_scale_factor(scale_factor);
        }

        window_state
    }

    pub(crate) fn xdg_toplevel(&self) -> Option<&xdg_toplevel::XdgToplevel> {
        self.window.xdg_toplevel()
    }

    /// The seats whose keyboard focus is on the window.
    pub(crate) fn focused_seats(&self) -> impl Iterator<Item = &ObjectId> {
        self.seat_focus.iter()
    }

    /// The seat and latest button serial of a pointer on the window, if any has one.
    pub(crate) fn pointer_press(&self) -> Option<(WlSeat, u32)> {
        let mut press = None;
        self.apply_on_pointer(|_, data| {
            if let Some(serial) = data.latest_button_serial() {
                press = Some((data.seat().clone(), serial));
            }
        });
        press
    }

    /// Apply closure on the given pointer.
    fn apply_on_pointer<
        F: FnMut(&ThemedPointer<WinitPointerData>, &PointerData<WinitPointerData>),
    >(
        &self,
        mut callback: F,
    ) {
        self.pointers.iter().filter_map(Weak::upgrade).for_each(|pointer| {
            let data = pointer.pointer().winit_data();
            callback(pointer.as_ref(), data);
        })
    }

    /// Compute the bounds for the surface size of the surface.
    fn surface_size_bounds(
        &self,
        configure: &WindowConfigure,
    ) -> (Option<NonZeroU32>, Option<NonZeroU32>) {
        let configure_bounds = match configure.suggested_bounds {
            Some((width, height)) => (NonZeroU32::new(width), NonZeroU32::new(height)),
            None => (None, None),
        };

        if let Some(frame) = self.frame.as_ref() {
            let (width, height) = frame.subtract_borders(
                configure_bounds.0.unwrap_or(NonZeroU32::new(1).unwrap()),
                configure_bounds.1.unwrap_or(NonZeroU32::new(1).unwrap()),
            );
            (configure_bounds.0.and(width), configure_bounds.1.and(height))
        } else {
            configure_bounds
        }
    }

    /// Whether the window has no state that gives it its size. A tiled one has: at one edge, a half
    /// or a corner too, where `WindowConfigure::is_tiled` asks for all four edges.
    #[inline]
    fn is_stateless(configure: &WindowConfigure) -> bool {
        !(configure.is_maximized()
            || configure.is_fullscreen()
            || configure.state.intersects(XdgWindowState::TILED))
    }

    /// Start interacting drag resize.
    pub fn drag_resize_window(&self, direction: ResizeDirection) -> Result<(), RequestError> {
        let xdg_toplevel = match &self.window {
            WindowType::Window { window, .. } => window.xdg_toplevel(),
            WindowType::Dialog { dialog, .. } => dialog.xdg_toplevel(),
            WindowType::Popup { .. } => {
                return Err(RequestError::NotSupported(NotSupportedError::new(
                    "drag_resize_window is not supported for WindowType::Popup",
                )));
            },
        };

        if let Some((seat, serial)) = &self.touch_down {
            xdg_toplevel.resize(seat, *serial, resize_direction_to_xdg(direction));
            return Ok(());
        }

        self.apply_on_pointer(|_, data| {
            if let Some(serial) = data.latest_button_serial() {
                let seat = data.seat();
                xdg_toplevel.resize(seat, serial, resize_direction_to_xdg(direction));
            }
        });
        Ok(())
    }

    /// Start the window drag.
    pub fn drag_window(&self) -> Result<(), RequestError> {
        let xdg_toplevel = match &self.window {
            WindowType::Window { window, .. } => window.xdg_toplevel(),
            WindowType::Dialog { dialog, .. } => dialog.xdg_toplevel(),
            WindowType::Popup { .. } => {
                return Err(RequestError::NotSupported(NotSupportedError::new(
                    "drag_window is not supported for WindowType::Popup",
                )));
            },
        };

        if let Some((seat, serial)) = &self.touch_down {
            xdg_toplevel._move(seat, *serial);
            return Ok(());
        }

        self.apply_on_pointer(|_, data| {
            if let Some(serial) = data.latest_button_serial() {
                let seat = data.seat();
                xdg_toplevel._move(seat, serial);
            }
        });

        Ok(())
    }

    /// Get the stored resizable state.
    #[inline]
    pub fn resizable(&self) -> bool {
        self.resizable
    }

    /// Set the resizable state on the window.
    ///
    /// Returns `true` when the state was applied.
    #[inline]
    pub fn set_resizable(&mut self, resizable: bool) -> bool {
        if self.resizable == resizable {
            return false;
        }

        self.resizable = resizable;
        self.reload_min_max_hints();

        // Reload the state on the frame as well.
        if let Some(frame) = self.frame.as_mut() {
            frame.set_resizable(resizable);
        }

        true
    }

    /// Whether the window is focused by any seat.
    #[inline]
    pub fn has_focus(&self) -> bool {
        !self.seat_focus.is_empty()
    }

    /// Get the size of the window.
    #[inline]
    pub fn surface_size(&self) -> LogicalSize<u32> {
        self.size
    }

    /// Whether the window received initial configure event from the compositor.
    #[inline]
    pub fn is_configured(&self) -> bool {
        self.window.is_configured()
    }

    /// Get the outer size of the window.
    #[inline]
    pub fn outer_size(&self) -> LogicalSize<u32> {
        self.frame
            .as_ref()
            .map(|frame| frame.add_borders(self.size.width, self.size.height).into())
            .unwrap_or(self.size)
    }

    /// Reissue the transparency hint to the compositor.
    pub fn reload_transparency_hint(&self) {
        let surface = self.window.wl_surface();

        if self.transparent {
            surface.set_opaque_region(None);
        } else if let Ok(region) = Region::new(&*self.compositor) {
            region.add(0, 0, i32::MAX, i32::MAX);
            surface.set_opaque_region(Some(region.wl_region()));
        } else {
            warn!("Failed to mark window opaque.");
        }
    }

    /// Try to resize the window when the user can do so.
    pub fn request_surface_size(&mut self, surface_size: Size) -> PhysicalSize<u32> {
        match &self.window {
            WindowType::Window { last_configure, .. } => {
                if last_configure.as_ref().map(Self::is_stateless).unwrap_or(true) {
                    self.resize(given_surface_size(surface_size, self.scale_factor))
                }
            },
            WindowType::Dialog { last_configure, .. } => {
                if last_configure.as_ref().map(Self::is_stateless).unwrap_or(true) {
                    self.resize(given_surface_size(surface_size, self.scale_factor))
                }
            },
            WindowType::Popup { popup, xdg_positioner, .. } => {
                let size = given_surface_size(surface_size, self.scale_factor);
                xdg_positioner.set_size(size.width as i32, size.height as i32);
                if popup.xdg_popup().version() >= 3 {
                    popup.reposition(xdg_positioner, 0);
                }
            },
        }

        self.surface_size_physical()
    }

    /// Resize the window to the new surface size.
    fn resize(&mut self, surface_size: LogicalSize<u32>) {
        self.size = surface_size;

        // Update the stateless size.
        if let WindowType::Window { last_configure, .. } | WindowType::Dialog { last_configure, .. } =
            &mut self.window
            && let Some(true) = last_configure.as_ref().map(Self::is_stateless)
        {
            self.stateless_size = surface_size;
        }

        // Update the inner frame.
        let ((x, y), outer_size) = if let Some(frame) = self.frame.as_mut() {
            // Resize only visible frame.
            if !frame.is_hidden() {
                frame.resize(
                    NonZeroU32::new(self.size.width).unwrap(),
                    NonZeroU32::new(self.size.height).unwrap(),
                );
            }

            (frame.location(), frame.add_borders(self.size.width, self.size.height).into())
        } else {
            ((0, 0), self.size)
        };

        // Reload the hint.
        self.reload_transparency_hint();

        // Set the window geometry.
        self.window.xdg_surface().set_window_geometry(
            x,
            y,
            outer_size.width as i32,
            outer_size.height as i32,
        );

        // Update the target viewport, this is used if and only if fractional scaling is in use.
        if let Some(viewport) = self.viewport.as_ref() {
            // Set surface size without the borders.
            viewport.set_destination(self.size.width as _, self.size.height as _);
        }

        // Update blur region with new size.
        if self.blur.is_some() {
            // NOTE: either user resized or configure, in both cases
            // the redraw scheduling is done on the caller side.
            let _ = self.set_blur(true);
        }

        self.reload_min_max_hints();
    }

    pub(crate) fn set_maximized(&self, maximized: bool) {
        let Some(xdg_toplevel) = self.window.xdg_toplevel() else { return };

        if maximized { xdg_toplevel.set_maximized() } else { xdg_toplevel.unset_maximized() }
    }

    pub(crate) fn fullscreen(&self) -> Option<Fullscreen> {
        let is_fullscreen = match &self.window {
            WindowType::Window { last_configure, .. }
            | WindowType::Dialog { last_configure, .. } => last_configure
                .as_ref()
                .map(|last_configure| last_configure.is_fullscreen())
                .unwrap_or_default(),
            _ => false,
        };

        if is_fullscreen {
            let current_monitor = self.current_monitor();
            Some(Fullscreen::Borderless(current_monitor))
        } else {
            None
        }
    }

    pub(crate) fn set_fullscreen(&self, fullscreen: Option<Fullscreen>) {
        let Some(xdg_toplevel) = self.xdg_toplevel() else {
            return;
        };
        match fullscreen {
            Some(Fullscreen::Borderless(monitor)) => {
                let output = monitor.as_ref().and_then(|monitor| {
                    monitor.cast_ref::<output::MonitorHandle>().map(|handle| &handle.proxy)
                });

                xdg_toplevel.set_fullscreen(output)
            },
            Some(_) => {
                warn!("this fullscreen mode is ignored on Wayland");
            },
            None => xdg_toplevel.unset_fullscreen(),
        }
    }

    /// The window's state as its last configure has it, if it differs from the state last
    /// reported: maximized and fullscreen as the compositor configured them. The protocol has no
    /// minimized state: a client asks for it (`xdg_toplevel.set_minimized`) and is not told of it.
    pub(crate) fn take_state_change(&mut self) -> Option<SystemState> {
        let configure = match &self.window {
            WindowType::Window { last_configure: Some(configure), .. }
            | WindowType::Dialog { last_configure: Some(configure), .. } => configure,
            _ => return None,
        };
        let mut state = SystemState::empty();
        if configure.is_maximized() {
            state |= SystemState::MAXIMIZED;
        }
        if configure.is_fullscreen() {
            state |= SystemState::FULLSCREEN;
        }
        if state == self.reported_state {
            return None;
        }
        self.reported_state = state;
        Some(state)
    }

    pub(crate) fn is_maximized(&self) -> bool {
        let last_configure = match &self.window {
            WindowType::Window { last_configure, .. } => last_configure,
            WindowType::Dialog { last_configure, .. } => last_configure,
            WindowType::Popup { .. } => return false,
        };
        last_configure
            .as_ref()
            .map(|last_configure| last_configure.is_maximized())
            .unwrap_or_default()
    }

    /// Get the scale factor of the window.
    #[inline]
    pub fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    /// Set the resize increments of the window, at least one logical pixel on each axis: an
    /// increment smaller than that converts to 0, and a step of one pixel snaps nothing.
    pub fn set_resize_increments(&mut self, increments: Option<LogicalSize<u32>>) {
        self.resize_increments = increments.map(|size| {
            LogicalSize::new(
                size.width.clamp(1, MAX_WINDOW_SIZE),
                size.height.clamp(1, MAX_WINDOW_SIZE),
            )
        });
        // NOTE: We don't update the window size here, because it will be done on the next resize
        // or configure event.
    }

    /// Get the resize increments of the window.
    pub fn resize_increments(&self) -> Option<LogicalSize<u32>> {
        self.resize_increments
    }

    /// Set minimum inner window size.
    pub fn set_min_surface_size(&mut self, size: Option<LogicalSize<u32>>) {
        self.min_surface_size = size.unwrap_or_default();
        self.reload_min_max_hints();
    }

    /// Set maximum inner window size.
    pub fn set_max_surface_size(&mut self, size: Option<Size>) {
        // 0 is no maximum, which a size below a logical pixel isn't, though it converts to 0.
        self.max_surface_size = size.map(|size| {
            let given: PhysicalSize<f64> = size.to_physical(self.scale_factor);
            let size: LogicalSize<u32> = size.to_logical(self.scale_factor);
            LogicalSize::new(
                size.width.max((given.width > 0.).into()),
                size.height.max((given.height > 0.).into()),
            )
        });
        self.reload_min_max_hints();
    }

    /// Set the CSD theme, returning whether the frame has to be redrawn for it.
    pub fn set_theme(&mut self, theme: Option<Theme>) -> bool {
        let previous = std::mem::replace(&mut self.theme, theme);
        #[cfg(feature = "sctk-adwaita")]
        if self.frame.is_some() {
            let newer = self.newer_decoration_reading();
            let settings = match &newer {
                Some(reading) => reading.clone(),
                None => self
                    .decoration_settings
                    .as_ref()
                    .map(|settings| settings.current().1)
                    .unwrap_or_default(),
            };
            if theme.is_none()
                && previous.is_some()
                && let Some(settings) = &self.decoration_settings
            {
                settings.theme_reset();
            }
            let changed = previous != theme || newer.is_some();
            return self.frame.as_mut().is_some_and(|frame| {
                frame.set_config(create_sctk_adwaita_config(theme, &settings));
                if let Some(reading) = &newer {
                    frame.set_settings(reading);
                }
                // The frame may be dirty from before, and a hidden one stays so until it is shown.
                changed && frame.is_dirty() && !frame.is_hidden()
            });
        }
        #[cfg(not(feature = "sctk-adwaita"))]
        let _ = previous;
        false
    }

    /// Give the frame the latest reading of the decoration settings, if it shows an older one.
    #[cfg(feature = "sctk-adwaita")]
    pub(crate) fn apply_decoration_settings(&mut self) {
        if self.frame.is_none() {
            return;
        }
        let Some(reading) = self.newer_decoration_reading() else { return };
        let theme = self.theme;
        if let Some(frame) = self.frame.as_mut() {
            frame.set_settings(&reading);
            if theme.is_none() {
                frame.set_config(create_sctk_adwaita_config(None, &reading));
            }
        }
    }

    /// The latest reading of the decoration settings if it is newer than the one the frame shows,
    /// then recorded as shown. Every update of the frame takes it here, under the window's lock, so
    /// the frame never goes back to an older reading.
    #[cfg(feature = "sctk-adwaita")]
    fn newer_decoration_reading(&mut self) -> Option<sctk_adwaita::DesktopSettings> {
        let (generation, reading) =
            self.decoration_settings.as_ref()?.newer_than(self.decoration_generation)?;
        self.decoration_generation = generation;
        tracing::debug!(
            window = ?crate::make_wid(self.window.wl_surface()),
            generation,
            settings = ?reading,
            explicit_theme = ?self.theme,
            "decoration settings applied"
        );
        Some(reading)
    }

    /// The current theme for CSD decorations.
    #[inline]
    pub fn theme(&self) -> Option<Theme> {
        self.theme
    }

    /// Set the minimum and maximum surface sizes the user gave at creation, at the window's scale,
    /// and keep them for the first configure (`reapply_initial_surface_size_limits`).
    pub fn set_initial_surface_size_limits(&mut self, min: Option<Size>, max: Option<Size>) {
        self.set_min_surface_size(min.map(|size| size.to_logical(self.scale_factor)));
        self.set_max_surface_size(max);
        self.initial_min_surface_size = min;
        self.initial_max_surface_size = max;
    }

    /// Set the resize increments the user gave at creation, at the window's scale, and keep them
    /// for the first configure (`reapply_initial_surface_size_limits`).
    pub fn set_initial_resize_increments(&mut self, increments: Option<Size>) {
        self.set_resize_increments(increments.map(|size| size.to_logical(self.scale_factor)));
        self.initial_resize_increments = increments;
    }

    /// At the first configure, set the size limits and the resize increments again at the window's
    /// scale, which may have changed since its creation. This runs before the configure's size is
    /// snapped to the increments.
    fn reapply_initial_surface_size_limits(&mut self) {
        let increments = self.initial_resize_increments.take();
        if increments.is_some() {
            self.set_resize_increments(increments.map(|size| size.to_logical(self.scale_factor)));
        }
        let min = self.initial_min_surface_size.take();
        let max = self.initial_max_surface_size.take();
        self.set_min_surface_size(min.map(|size| size.to_logical(self.scale_factor)));
        self.set_max_surface_size(max);
    }

    /// Reload the hints for minimum and maximum sizes.
    pub fn reload_min_max_hints(&mut self) {
        let Some(xdg_toplevel) = self.window.xdg_toplevel() else { return };

        let (mut min, max) = if self.resizable {
            (self.min_surface_size, self.max_surface_size)
        } else {
            (self.stateless_size, Some(self.stateless_size))
        };

        // Ensure that the window has the right minimum size.
        min.width = min.width.clamp(MIN_WINDOW_SIZE.width, MAX_WINDOW_SIZE);
        min.height = min.height.clamp(MIN_WINDOW_SIZE.height, MAX_WINDOW_SIZE);
        // A maximum smaller than the minimum is a protocol error, which ends the connection. 0 is
        // no maximum, and a huge one is none either: an application that limits one axis alone
        // gives it for the other.
        let at_least = |max: u32, min: u32| match max {
            1..=MAX_WINDOW_SIZE => max.max(min),
            _ => 0,
        };
        let max = max.map(|max| {
            LogicalSize::new(at_least(max.width, min.width), at_least(max.height, min.height))
        });

        // Add the borders.
        let add_borders = |size: LogicalSize<u32>| {
            self.frame
                .as_ref()
                .map(|frame| frame.add_borders(size.width, size.height).into())
                .unwrap_or(size)
        };

        let min = add_borders(min);
        xdg_toplevel.set_min_size(min.width as _, min.height as _);
        let max = max.unwrap_or_default();
        let outer_max = add_borders(max);
        xdg_toplevel.set_max_size(
            if max.width == 0 { 0 } else { outer_max.width as _ },
            if max.height == 0 { 0 } else { outer_max.height as _ },
        );
    }

    pub fn show_window_menu(&self, position: LogicalPosition<u32>) {
        let Some(xdg_toplevel) = self.xdg_toplevel() else { return };

        if let Some((seat, serial)) = &self.touch_down {
            xdg_toplevel.show_window_menu(seat, *serial, position.x as _, position.y as _);
            return;
        }

        self.apply_on_pointer(|_, data| {
            if let Some(serial) = data.latest_button_serial() {
                let seat = data.seat();
                xdg_toplevel.show_window_menu(seat, serial, position.x as _, position.y as _);
            }
        });
    }

    /// Add seat focus for the window.
    #[inline]
    pub fn add_seat_focus(&mut self, seat: ObjectId) {
        self.seat_focus.insert(seat);
    }

    /// Remove seat focus from the window.
    #[inline]
    pub fn remove_seat_focus(&mut self, seat: &ObjectId) {
        self.seat_focus.remove(seat);
    }

    /// Whether the compositor has given the surface's scale.
    #[inline]
    pub fn scale_reported(&self) -> bool {
        self.scale_reported
    }

    /// Record that the compositor has given the surface's scale.
    #[inline]
    pub fn mark_scale_reported(&mut self) {
        self.scale_reported = true;
    }

    /// Record that the monitors the surface is on changed: the protocol's default scale is to be
    /// judged again for it.
    #[inline]
    pub fn mark_scale_default_due(&mut self) {
        self.scale_default_due = true;
    }

    /// Whether the protocol's default scale is to be judged again for the surface, clearing it.
    #[inline]
    pub fn take_scale_default_due(&mut self) -> bool {
        std::mem::take(&mut self.scale_default_due)
    }

    /// Set the scale factor for the given window.
    #[inline]
    pub fn set_scale_factor(&mut self, scale_factor: f64) {
        self.scale_factor = scale_factor;

        // NOTE: When fractional scaling is not used update the buffer scale.
        if self.fractional_scale.is_none() {
            let _ = self.window.set_buffer_scale(self.scale_factor as _);
        }

        if let Some(frame) = self.frame.as_mut() {
            frame.set_scaling_factor(scale_factor);
        }
    }

    /// Make window background blurred.
    ///
    /// Returns `true` if redraw is required.
    #[must_use]
    pub fn set_blur(&mut self, blurred: bool) -> bool {
        if !blurred {
            self.blur = None;
            return true;
        }

        let mgr = match self.blur_manager.as_mut() {
            Some(mgr) => mgr,
            None => {
                info!("Blur manager unavailable, unable to change blur");
                return false;
            },
        };

        let blur = match self.blur.as_ref() {
            Some(blur) => blur,
            None => {
                self.blur = Some(mgr.new_blur_effect(self.window.wl_surface(), &self.queue_handle));
                self.blur.as_ref().unwrap()
            },
        };

        if let Ok(region) = Region::new(&*self.compositor) {
            region.add(0, 0, i32::MAX, i32::MAX);
            blur.set_blur(Some(&region))
        } else {
            false
        }
    }

    /// Set the window title to a new value.
    ///
    /// This will automatically truncate the title to something meaningful.
    pub fn set_title(&mut self, mut title: String) {
        // Truncate the title to at most 1024 bytes, so that it does not blow up the protocol
        // messages
        if title.len() > 1024 {
            let mut new_len = 1024;
            while !title.is_char_boundary(new_len) {
                new_len -= 1;
            }
            title.truncate(new_len);
        }

        // Update the CSD title.
        if let Some(frame) = self.frame.as_mut() {
            frame.set_title(&title);
        }

        if let Some(xdg_toplevel) = self.window.xdg_toplevel() {
            xdg_toplevel.set_title(title.clone());
        }

        self.title = title;
    }

    /// Set the window's icon
    pub fn set_window_icon(&mut self, window_icon: Option<winit_core::icon::Icon>) {
        let Some(xdg_toplevel) = self.xdg_toplevel() else { return };

        let xdg_toplevel_icon_manager = match self.xdg_toplevel_icon_manager.as_ref() {
            Some(xdg_toplevel_icon_manager) => xdg_toplevel_icon_manager,
            None => {
                warn!("`xdg_toplevel_icon_manager_v1` is not supported");
                return;
            },
        };

        let (toplevel_icon, xdg_toplevel_icon) = match window_icon {
            Some(icon) => {
                let mut image_pool = self.image_pool.lock().unwrap();
                let toplevel_icon = match ToplevelIcon::new(icon, &mut image_pool) {
                    Ok(toplevel_icon) => toplevel_icon,
                    Err(error) => {
                        warn!("Error setting window icon: {error}");
                        return;
                    },
                };

                let xdg_toplevel_icon =
                    xdg_toplevel_icon_manager.create_icon(&self.queue_handle, GlobalData);

                toplevel_icon.add_buffer(&xdg_toplevel_icon);

                (Some(toplevel_icon), Some(xdg_toplevel_icon))
            },
            None => (None, None),
        };

        xdg_toplevel_icon_manager.set_icon(xdg_toplevel, xdg_toplevel_icon.as_ref());
        self.toplevel_icon = toplevel_icon;

        if let Some(xdg_toplevel_icon) = xdg_toplevel_icon {
            xdg_toplevel_icon.destroy();
        }
    }

    /// Mark the window as transparent.
    #[inline]
    pub fn set_transparent(&mut self, transparent: bool) {
        self.transparent = transparent;
        self.reload_transparency_hint();
    }

    /// Get the cached title.
    #[inline]
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn children(&self) -> &Vec<WindowId> {
        &self.children
    }

    pub fn parent(&self) -> Option<WindowId> {
        self.parent.as_ref().map(|parent| parent.id)
    }

    pub fn remove_child(&mut self, child: &WindowId) {
        self.children.retain(|w| w != child);
    }

    pub fn add_child(&mut self, child: WindowId) {
        self.children.push(child);
    }

    /// The first of the event loop's monitors the surface entered (`output::entered_monitors`):
    /// not an output another library on the same connection bound, such as an embedded browser's,
    /// which the surface enters too, nor one the compositor removed.
    pub fn current_monitor(&self) -> Option<CoreMonitorHandle> {
        let monitors = self.monitors.lock().unwrap();
        output::entered_monitors(self.window.wl_surface(), &monitors)
            .into_iter()
            .next()
            .map(output::MonitorHandle::new)
            .map(|monitor| CoreMonitorHandle(Arc::new(monitor)))
    }

    pub fn set_surface_resize_increments(&mut self, increments: Option<Size>) {
        let increments = increments.map(|size| size.to_logical(self.scale_factor()));
        self.set_resize_increments(increments);
    }

    pub fn surface_resize_increments(&self) -> Option<PhysicalSize<u32>> {
        self.resize_increments().map(|size| logical_to_physical_rounded(size, self.scale_factor()))
    }

    pub fn surface_size_physical(&self) -> PhysicalSize<u32> {
        logical_to_physical_rounded(self.surface_size(), self.scale_factor)
    }

    pub fn outer_size_physical(&self) -> PhysicalSize<u32> {
        logical_to_physical_rounded(self.outer_size(), self.scale_factor)
    }
}

impl Drop for WindowState {
    fn drop(&mut self) {
        if let Some(fs) = self.fractional_scale.take() {
            fs.destroy();
        }

        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }

        // NOTE: the wl_surface used by the window is being cleaned up when
        // dropping SCTK `Window`.
    }
}

fn resize_direction_to_xdg(direction: ResizeDirection) -> XdgResizeEdge {
    match direction {
        ResizeDirection::North => XdgResizeEdge::Top,
        ResizeDirection::West => XdgResizeEdge::Left,
        ResizeDirection::NorthWest => XdgResizeEdge::TopLeft,
        ResizeDirection::NorthEast => XdgResizeEdge::TopRight,
        ResizeDirection::East => XdgResizeEdge::Right,
        ResizeDirection::SouthWest => XdgResizeEdge::BottomLeft,
        ResizeDirection::SouthEast => XdgResizeEdge::BottomRight,
        ResizeDirection::South => XdgResizeEdge::Bottom,
    }
}

/// The frame config of a window with `theme`, or for no theme, with the desktop's color scheme in
/// `settings`.
#[cfg(feature = "sctk-adwaita")]
fn create_sctk_adwaita_config(
    theme: Option<Theme>,
    settings: &sctk_adwaita::DesktopSettings,
) -> sctk_adwaita::FrameConfig {
    let dark = match theme {
        Some(Theme::Light) => false,
        Some(Theme::Dark) => true,
        None => settings.prefer_dark(),
    };
    let config =
        if dark { sctk_adwaita::FrameConfig::dark() } else { sctk_adwaita::FrameConfig::light() };
    #[cfg(feature = "csd-adwaita-notitlebar")]
    let config = config.hide_titlebar(true);
    config
}
