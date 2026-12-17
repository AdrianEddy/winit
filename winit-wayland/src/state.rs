use std::cell::RefCell;
use std::mem;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use foldhash::HashMap;
use sctk::compositor::{CompositorHandler, CompositorState, SurfaceData};
use sctk::data_device_manager::DataDeviceManagerState;
use sctk::output::{OutputData, OutputHandler, OutputState};
use sctk::primary_selection::PrimarySelectionManagerState;
use sctk::reexports::calloop::LoopHandle;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::globals::GlobalList;
use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};
use sctk::registry::{ProvidesRegistryState, RegistryState};
use sctk::seat::SeatState;
use sctk::seat::pointer::ThemedPointer;
use sctk::shell::WaylandSurface;
use sctk::shell::xdg::XdgShell;
use sctk::shell::xdg::dialog::DialogHandler;
use sctk::shell::xdg::popup::{Popup as XdgPopup, PopupConfigure, PopupHandler};
use sctk::shell::xdg::window::{Window, WindowConfigure, WindowHandler};
use sctk::shm::slot::SlotPool;
use sctk::shm::{Shm, ShmHandler};
use sctk::subcompositor::SubcompositorState;
use winit_common::timestamp_handler::TimeStampExtender;
use winit_core::error::OsError;
use winit_core::event::{Ime, WindowEvent};

use crate::WindowId;
use crate::data_transfer::DataTransferState;
use crate::event_loop::sink::EventSink;
use crate::output::{self, MonitorHandle};
use crate::seat::{
    PointerConstraintsState, PointerGesturesState, RelativePointerState, TextInputState,
    WinitPointerData, WinitPointerDataExt, WinitSeatState,
};
use crate::types::bgr_effects::BgrEffectManager;
use crate::types::wp_fractional_scaling::FractionalScalingManager;
use crate::types::wp_tablet_input_v2::TabletManager;
use crate::types::wp_viewporter::ViewporterState;
use crate::types::xdg_activation::XdgActivationState;
use crate::types::xdg_toplevel_icon_manager::XdgToplevelIconManagerState;
use crate::window::WindowState;
use crate::window::handles::WindowRequests;

/// Winit's Wayland state.
#[derive(Debug)]
pub struct WinitState {
    /// The WlRegistry.
    pub registry_state: RegistryState,

    /// The state of the WlOutput handling.
    pub output_state: OutputState,

    /// The compositor state which is used to create new windows and regions.
    pub compositor_state: Arc<CompositorState>,

    /// The state of the subcompositor.
    pub subcompositor_state: Option<Arc<SubcompositorState>>,

    /// The seat state responsible for all sorts of input.
    pub seat_state: SeatState,

    /// The shm for software buffers, such as cursors.
    pub shm: Shm,

    /// The XDG shell that is used for windows.
    pub xdg_shell: XdgShell,

    /// The currently present windows.
    pub windows: RefCell<HashMap<WindowId, Arc<Mutex<WindowState>>>>,

    /// The requests from the `Window` to EventLoop, such as close operations and redraw requests.
    pub window_requests: RefCell<HashMap<WindowId, Arc<WindowRequests>>>,

    /// The update for the `windows` coming from the compositor.
    pub window_compositor_updates: Vec<WindowCompositorUpdate>,

    /// Currently handled seats.
    pub seats: HashMap<ObjectId, WinitSeatState>,

    /// Currently present cursor surfaces.
    pub pointer_surfaces: HashMap<ObjectId, Arc<ThemedPointer<WinitPointerData>>>,

    /// The state of the text input on the client.
    pub text_input_state: Option<TextInputState>,

    /// Observed monitors.
    pub monitors: Arc<Mutex<Vec<MonitorHandle>>>,

    /// The number of changes to `monitors` so far: one for each output described for the first
    /// time, each later change to an output's description, and each output removed.
    pub monitors_generation: u64,

    /// The number of times so far a window's surface entered or left one of `monitors`.
    pub window_outputs_generation: u64,

    /// A window was marked for `Self::apply_scale_defaults` since its last run.
    scale_defaults_due: bool,

    /// Sink to accumulate window events from the compositor, which is latter dispatched in
    /// event loop run.
    pub events_sink: EventSink,

    /// Xdg activation.
    pub xdg_activation: Option<XdgActivationState>,

    /// Xdg toplevel icon manager
    pub xdg_toplevel_icon_manager: Option<XdgToplevelIconManagerState>,

    /// The pool where images are allocated (used for window icons and custom cursors)
    pub image_pool: Arc<Mutex<SlotPool>>,

    /// Relative pointer.
    pub relative_pointer: Option<RelativePointerState>,

    /// Tablet manager.
    pub tablet_state: Option<TabletManager>,

    /// Pointer constraints to handle pointer locking and confining.
    pub pointer_constraints: Option<Arc<PointerConstraintsState>>,

    /// Pointer gestures to handle pinch, rotate, and pan
    pub pointer_gestures: Option<PointerGesturesState>,

    /// Viewporter state on the given window.
    pub viewporter_state: Option<ViewporterState>,

    /// Data device manager state on the given window.
    pub data_device_manager_state: Option<DataDeviceManagerState>,

    /// Primary selection manager state.
    pub primary_selection_manager_state: Option<PrimarySelectionManagerState>,

    /// Fractional scaling manager.
    pub fractional_scaling_manager: Option<FractionalScalingManager>,

    /// Blur manager.
    pub blur_manager: Option<BgrEffectManager>,

    /// Drag-and-drop and clipboard state.
    pub data_transfer_state: DataTransferState,

    /// Loop handle to re-register event sources, such as keyboard repeat.
    pub loop_handle: LoopHandle<'static, Self>,

    /// Whether we have dispatched events to the user thus we want to
    /// send `AboutToWait` and normally wakeup the user.
    pub dispatched_events: bool,

    /// Whether the user initiated a wake up.
    pub proxy_wake_up: bool,

    pub(crate) timestamp_extender: TimeStampExtender,

    /// The windows destroyed outside of the event loop iteration.
    /// The event loop must still send `WindowEvent::Destroyed` for them.
    pub destroyed_windows_outside_event_loop: Vec<WindowId>,

    /// The desktop settings client-side decorations are drawn with, when the compositor allows
    /// client-side decorations (it has a subcompositor).
    #[cfg(feature = "sctk-adwaita")]
    pub(crate) decoration_settings: Option<Arc<crate::window::csd_settings::DecorationSettings>>,

    /// The timer of the scheduled retry of the decoration settings.
    #[cfg(feature = "sctk-adwaita")]
    decoration_retry: Option<sctk::reexports::calloop::RegistrationToken>,
}

impl WinitState {
    pub fn new(
        globals: &GlobalList,
        queue_handle: &QueueHandle<Self>,
        loop_handle: LoopHandle<'static, WinitState>,
    ) -> Result<Self, OsError> {
        let registry_state = RegistryState::new(globals);
        let compositor_state =
            CompositorState::bind(globals, queue_handle).map_err(|err| os_error!(err))?;
        let subcompositor_state = match SubcompositorState::bind(
            compositor_state.wl_compositor().clone(),
            globals,
            queue_handle,
        ) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!("Subcompositor protocol not available, ignoring CSD: {e:?}");
                None
            },
        };

        let output_state = OutputState::new(globals, queue_handle);
        // Only the outputs described already: a version-1 output, which has no `done`. Every other
        // output joins at its first `done` (`new_output`), as one bound later does.
        let monitors = output_state
            .outputs()
            .filter(|output| output_state.info(output).is_some())
            .map(MonitorHandle::new)
            .collect();

        let seat_state = SeatState::new(globals, queue_handle);
        let text_input_state = TextInputState::new(globals, queue_handle).ok();

        let mut seats = HashMap::default();
        for seat in seat_state.seats() {
            let seat_data = WinitSeatState::new(&seat, text_input_state.as_ref(), queue_handle);
            seats.insert(seat.id(), seat_data);
        }

        let (viewporter_state, fractional_scaling_manager) =
            if let Ok(fsm) = FractionalScalingManager::new(globals, queue_handle) {
                (ViewporterState::new(globals, queue_handle).ok(), Some(fsm))
            } else {
                (None, None)
            };

        let data_device_manager_state = match DataDeviceManagerState::bind(globals, queue_handle) {
            Ok(state) => Some(state),
            Err(e) => {
                tracing::warn!(
                    "Data device manager not available, clipboard and drag-and-drop disabled: \
                     {e:?}"
                );
                None
            },
        };

        let primary_selection_manager_state =
            PrimarySelectionManagerState::bind(globals, queue_handle).ok();

        let shm = Shm::bind(globals, queue_handle).map_err(|err| os_error!(err))?;
        let image_pool = Arc::new(Mutex::new(SlotPool::new(2, &shm).unwrap()));

        // Frames are possible whenever there is a subcompositor. Where the compositor offers no
        // server-side decorations, a decorated window has one, and the settings are read now, away
        // from this thread, so that no frame waits for helper processes; else the first frame that
        // is shown has them read.
        #[cfg(feature = "sctk-adwaita")]
        let decoration_settings = match subcompositor_state {
            Some(_) => {
                let (sender, receiver) = sctk::reexports::calloop::channel::channel();
                loop_handle
                    .insert_source(receiver, |event, _, state: &mut WinitState| {
                        if let sctk::reexports::calloop::channel::Event::Msg(_) = event {
                            state.decoration_settings_changed();
                        }
                    })
                    .map_err(|err| os_error!(err.error))?;
                let sender = Mutex::new(sender);
                let settings =
                    crate::window::csd_settings::DecorationSettings::new(Box::new(move |notice| {
                        sender.lock().unwrap_or_else(|err| err.into_inner()).send(notice).is_ok()
                    }));
                let server_side = globals.contents().with_list(|globals| {
                    globals.iter().any(|global| global.interface == "zxdg_decoration_manager_v1")
                });
                if !server_side {
                    settings.request(crate::window::csd_settings::ReadKind::Full);
                }
                Some(settings)
            },
            None => None,
        };

        Ok(Self {
            registry_state,
            compositor_state: Arc::new(compositor_state),
            subcompositor_state: subcompositor_state.map(Arc::new),
            output_state,
            seat_state,
            shm,

            xdg_shell: XdgShell::bind(globals, queue_handle).map_err(|err| os_error!(err))?,
            xdg_activation: XdgActivationState::bind(globals, queue_handle).ok(),
            xdg_toplevel_icon_manager: XdgToplevelIconManagerState::bind(globals, queue_handle)
                .ok(),

            image_pool,

            windows: Default::default(),
            window_requests: Default::default(),
            window_compositor_updates: Vec::new(),
            viewporter_state,
            data_device_manager_state,
            primary_selection_manager_state,
            fractional_scaling_manager,
            blur_manager: BgrEffectManager::new(globals, queue_handle).ok(),

            data_transfer_state: Default::default(),

            seats,
            text_input_state,

            relative_pointer: RelativePointerState::new(globals, queue_handle).ok(),
            tablet_state: TabletManager::new(globals, queue_handle).ok(),
            pointer_constraints: PointerConstraintsState::new(globals, queue_handle)
                .map(Arc::new)
                .ok(),
            pointer_surfaces: Default::default(),
            pointer_gestures: PointerGesturesState::new(globals, queue_handle).ok(),

            monitors: Arc::new(Mutex::new(monitors)),
            monitors_generation: 0,
            window_outputs_generation: 0,
            scale_defaults_due: false,
            events_sink: EventSink::new(),
            loop_handle,
            // Make it true by default.
            dispatched_events: true,
            proxy_wake_up: false,
            timestamp_extender: TimeStampExtender::default(),
            destroyed_windows_outside_event_loop: Vec::new(),

            #[cfg(feature = "sctk-adwaita")]
            decoration_settings,
            #[cfg(feature = "sctk-adwaita")]
            decoration_retry: None,
        })
    }

    /// A reading of the decoration settings was published, or a read failed: give every window's
    /// frame the current reading, and schedule the retry of the settings still owed.
    #[cfg(feature = "sctk-adwaita")]
    fn decoration_settings_changed(&mut self) {
        let Some(settings) = self.decoration_settings.clone() else { return };
        for window in self.windows.get_mut().values() {
            window.lock().unwrap().apply_decoration_settings();
        }
        match settings.schedule_retry() {
            crate::window::csd_settings::Retry::Arm(pause) => {
                if let Some(token) = self.decoration_retry.take() {
                    self.loop_handle.remove(token);
                }
                let timer = sctk::reexports::calloop::timer::Timer::from_duration(pause);
                let inserted =
                    self.loop_handle.insert_source(timer, |_, _, state: &mut WinitState| {
                        state.decoration_retry = None;
                        if let Some(settings) = &state.decoration_settings {
                            settings.retry_due();
                        }
                        sctk::reexports::calloop::timer::TimeoutAction::Drop
                    });
                match inserted {
                    Ok(token) => self.decoration_retry = Some(token),
                    Err(err) => {
                        // Left to the other triggers: retrying at once could spin on a read that
                        // keeps failing.
                        tracing::warn!(
                            "could not schedule a retry of the decoration settings: {err}"
                        );
                        settings.retry_cancelled();
                    },
                }
            },
            crate::window::csd_settings::Retry::Cancel => {
                if let Some(token) = self.decoration_retry.take() {
                    self.loop_handle.remove(token);
                }
            },
            crate::window::csd_settings::Retry::Keep => {},
        }
        // The frames redraw in the loop's per-window refresh, which an idle loop runs only for an
        // iteration that dispatched something.
        self.dispatched_events = true;
    }

    /// Remove all windows when they are requested to close
    /// This can be used when not in sync with the eventloop a cleanup
    /// shall be done
    pub(crate) fn execute_close_window(&mut self) {
        for id in self
            .window_requests
            .get_mut()
            .iter()
            .filter_map(|p| if p.1.closed.load(Ordering::Relaxed) { Some(*p.0) } else { None })
            .collect::<Vec<_>>()
        {
            let mut out = Vec::new();
            if self.find_windows_to_close(&id, &mut out) {
                for window_id in out.into_iter().rev() {
                    self.destroyed_windows_outside_event_loop.push(window_id);
                    self.remove_window(&window_id);
                }
            }
        }
    }

    /// Drop the window from the window requests and the window list
    /// If no user application holds a pointer to the window the window will be closed
    pub(crate) fn remove_window(&mut self, w: &WindowId) {
        let parent = self.windows.get_mut().get_mut(w).unwrap().lock().unwrap().parent();

        if let Some(p) = parent.and_then(|p| self.windows.get_mut().get_mut(&p)) {
            p.lock().unwrap().remove_child(w)
        }

        let window_requests = self.window_requests.get_mut();
        window_requests.get(w).unwrap().take_closed();
        mem::drop(window_requests.remove(w));
        mem::drop(self.windows.get_mut().remove(w));
        // Creating a popup during an application callback can enqueue its
        // initial configure after this iteration has taken pending updates.
        // Remove updates for the destroyed window so the next iteration
        // cannot process them against the state we just removed.
        self.window_compositor_updates.retain(|update| update.window_id != *w);
    }

    /// Recursive closing all windows from the child to the parent
    pub(crate) fn find_windows_to_close(
        &mut self,
        window_id: &WindowId,
        out: &mut Vec<WindowId>,
    ) -> bool {
        if !self
            .window_requests
            .get_mut()
            .get(window_id)
            .is_some_and(|w| w.closed.load(Ordering::Relaxed))
        {
            return false;
        }

        out.push(*window_id);
        fn window_to_close(window_id: &WindowId, out: &mut Vec<WindowId>, state: &mut WinitState) {
            // We don't need to check here if it should be closed, because if the parent should
            // be closed all children must be closed as well
            let Some(window_state) = state.windows.get_mut().get(window_id) else {
                return;
            };
            let children = window_state.lock().unwrap().children().clone();
            // First all children and then all subchildren
            out.extend(&children);
            for child in children.clone() {
                window_to_close(&child, out, state);
            }
        }
        window_to_close(window_id, out, self);

        true
    }

    /// Pushes the `Ime::Enabled` of every window whose opening is owed and whose text inputs are
    /// all ready (`ImeWindow::take_opening`), into the compositor's sink: behind every event
    /// already received from the compositor.
    pub fn open_ime_windows(&mut self) {
        for (window_id, window) in self.windows.get_mut().iter() {
            if window.lock().unwrap().take_ime_opening() {
                self.events_sink.push_window_event(WindowEvent::Ime(Ime::Enabled), *window_id);
            }
        }
    }

    pub fn scale_factor_changed(
        &mut self,
        surface: &WlSurface,
        scale_factor: f64,
        is_legacy: bool,
    ) {
        // Check if the cursor surface.
        let window_id = super::make_wid(surface);

        if let Some(window) = self.windows.get_mut().get(&window_id) {
            // Don't update the scaling factor, when legacy method is used.
            if is_legacy && self.fractional_scaling_manager.is_some() {
                return;
            }

            let mut window = window.lock().unwrap();
            window.mark_scale_reported();
            // A report of the scale the window already has changes nothing: the surface took the
            // window's scale when it was set, the placeholder at creation included.
            if window.scale_factor() == scale_factor {
                return;
            }
            // Update the scale factor right away.
            window.set_scale_factor(scale_factor);
            drop(window);

            // The scale factor change is for the window.
            let pos = if let Some(pos) = self
                .window_compositor_updates
                .iter()
                .position(|update| update.window_id == window_id)
            {
                pos
            } else {
                self.window_compositor_updates.push(WindowCompositorUpdate::new(window_id));
                self.window_compositor_updates.len() - 1
            };
            self.window_compositor_updates[pos].scale_changed = true;
        } else if let Some(pointer) = self.pointer_surfaces.get(&surface.id()) {
            // Get the window, where the pointer resides right now.
            let focused_window = match pointer.pointer().winit_data().data().focused_window() {
                Some(focused_window) => focused_window,
                None => return,
            };

            if let Some(window_state) = self.windows.get_mut().get(&focused_window) {
                window_state.lock().unwrap().reload_cursor_style()
            }
        }
    }

    /// Count a change to `monitors`, once the list holds it, and have the event loop run
    /// `about_to_wait` for it: the application may read the new list there.
    fn monitors_changed(&mut self) {
        self.monitors_generation += 1;
        self.dispatched_events = true;
        // An output listed, re-described or removed can change the oldest monitor a window's
        // surface is on, or that monitor's scale.
        for window in self.windows.get_mut().values() {
            window.lock().unwrap().mark_scale_default_due();
        }
        self.scale_defaults_due = true;
    }

    /// A surface entered or left `output`: if the surface is a window's and the output one of the
    /// monitors, count it, and have the protocol's default scale judged again for the window at
    /// the turn's end (`Self::apply_scale_defaults`).
    fn window_surface_on_monitors_changed(&mut self, surface: &WlSurface, output: &WlOutput) {
        if !output::is_monitor(output, &self.monitors.lock().unwrap()) {
            return;
        }
        let Some(window) = self.windows.get_mut().get(&super::make_wid(surface)) else { return };
        window.lock().unwrap().mark_scale_default_due();
        self.scale_defaults_due = true;
        self.window_outputs_changed();
    }

    /// Give each window whose monitors changed since the last call, and whose scale the
    /// compositor has not given, the protocol's default scale where it applies
    /// (`scale_default_applies`), judged against the oldest monitor its surface is on now.
    ///
    /// The event loop calls this once a turn, before it delivers the turn's compositor updates: a
    /// report read in the same turn as the enters wins, with no default delivered before it, and
    /// a window that entered several monitors is judged once, by the one it entered first. A turn
    /// that marked no window returns at once.
    pub fn apply_scale_defaults(&mut self) {
        if !std::mem::take(&mut self.scale_defaults_due) {
            return;
        }
        let monitors = self.monitors.lock().unwrap().clone();
        let fractional_scaling = self.fractional_scaling_manager.is_some();
        let defaulted: Vec<WlSurface> = self
            .windows
            .get_mut()
            .values()
            .filter_map(|window| {
                let mut window = window.lock().unwrap();
                if !window.take_scale_default_due() {
                    return None;
                }
                let surface = window.window.wl_surface().clone();
                let oldest_monitor_scale = output::entered_monitors(&surface, &monitors)
                    .first()
                    .and_then(|output| output.data::<OutputData>().map(OutputData::scale_factor));
                scale_default_applies(
                    fractional_scaling,
                    surface.version(),
                    window.scale_reported(),
                    window.scale_factor(),
                    oldest_monitor_scale,
                )
                .then_some(surface)
            })
            .collect();
        for surface in defaulted {
            self.scale_factor_changed(&surface, 1.0, false);
        }
    }

    /// Count a window's surface entering or leaving a monitor, and have the event loop run
    /// `about_to_wait` for it: the application may read the window's current monitor there.
    fn window_outputs_changed(&mut self) {
        self.window_outputs_generation += 1;
        self.dispatched_events = true;
    }

    /// Count, for every window whose surface is on `output`, the monitor it gains or loses as
    /// `output` is listed or removed: the compositor's `enter` and `leave` count only while the
    /// output is listed (`Self::window_surface_on_monitors_changed`), so a surface that entered
    /// the output before it was listed gains it as a monitor at the listing, and one still on it
    /// loses it at the removal. Called once the monitors guard is dropped.
    fn window_outputs_changed_for(&mut self, output: &WlOutput) {
        let surfaces_on_it = self
            .windows
            .get_mut()
            .values()
            .filter(|window| {
                let surface = window.lock().unwrap().window.wl_surface().clone();
                surface
                    .data::<SurfaceData<()>>()
                    .is_some_and(|data| data.outputs().any(|entered| entered == *output))
            })
            .count();
        for _ in 0..surfaces_on_it {
            self.window_outputs_changed();
        }
    }

    /// `output`'s description is done: sctk's `new_output` the first time, its `update_output`
    /// after, and also the first time where the output's `xdg_output` description is done before
    /// its `wl_output` one. List the output as a monitor, or replace its listed entry, the same
    /// proxy's. A surface may have entered the output before it was listed: count that enter at
    /// the listing.
    fn output_described(&mut self, output: WlOutput) {
        let listed_now = {
            let mut monitors = self.monitors.lock().unwrap();
            let monitor = MonitorHandle::new(output.clone());
            if let Some(pos) = monitors.iter().position(|listed| listed.proxy == output) {
                monitors[pos] = monitor;
                false
            } else {
                monitors.push(monitor);
                true
            }
        };
        self.monitors_changed();
        if listed_now {
            self.window_outputs_changed_for(&output);
        }
    }

    pub fn queue_close(updates: &mut Vec<WindowCompositorUpdate>, window_id: WindowId) {
        let pos = if let Some(pos) = updates.iter().position(|update| update.window_id == window_id)
        {
            pos
        } else {
            updates.push(WindowCompositorUpdate::new(window_id));
            updates.len() - 1
        };

        updates[pos].close_window = true;
    }

    /// Handle an `xdg_toplevel` configure event, shared by `Window` and `Dialog`
    fn configure_xdg_toplevel(&mut self, window_id: WindowId, configure: WindowConfigure) {
        let Some(window) = self.windows.get_mut().get_mut(&window_id) else {
            tracing::debug!("got configure for dead window {window_id:?}, ignoring it");
            return;
        };
        let index = if let Some(index) =
            self.window_compositor_updates.iter().position(|update| update.window_id == window_id)
        {
            index
        } else {
            self.window_compositor_updates.push(WindowCompositorUpdate::new(window_id));
            self.window_compositor_updates.len() - 1
        };

        // Populate the configure to the window.
        self.window_compositor_updates[index].resized |= window
            .lock()
            .unwrap()
            .configure_xdg_toplevel(configure, &self.shm, &self.subcompositor_state);
        self.window_compositor_updates[index].configured = true;

        // NOTE: configure demands wl_surface::commit, however winit doesn't commit on behalf of
        // the users, since it can break a lot of things, thus it'll ask users to redraw instead.
        self.window_requests
            .get_mut()
            .get(&window_id)
            .unwrap()
            .redraw_requested
            .store(true, Ordering::Relaxed);

        // Manually mark that we've got an event, since configure may not generate a resize.
        self.dispatched_events = true;
    }
}

impl ShmHandler for WinitState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl WindowHandler for WinitState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        let window_id = super::make_wid(window.wl_surface());
        if !self.windows.get_mut().contains_key(&window_id) {
            tracing::debug!("got close request for dead window {window_id:?}, ignoring it");
            return;
        }
        Self::queue_close(&mut self.window_compositor_updates, window_id);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let window_id = super::make_wid(window.wl_surface());
        self.configure_xdg_toplevel(window_id, configure);
    }
}

impl PopupHandler for WinitState {
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        popup: &XdgPopup,
        configure: PopupConfigure,
    ) {
        let window_id = super::make_wid(popup.wl_surface());
        let Some(window) = self.windows.get_mut().get_mut(&window_id) else {
            tracing::debug!("got configure for dead window {window_id:?}, ignoring it");
            return;
        };

        let index = if let Some(index) =
            self.window_compositor_updates.iter().position(|update| update.window_id == window_id)
        {
            index
        } else {
            self.window_compositor_updates.push(WindowCompositorUpdate::new(window_id));
            self.window_compositor_updates.len() - 1
        };

        self.window_compositor_updates[index].resized |=
            window.lock().unwrap().configure_popup(configure);

        // NOTE: configure demands wl_surface::commit, however winit doesn't commit on behalf of the
        // users, since it can break a lot of things, thus it'll ask users to redraw instead
        self.window_requests
            .get_mut()
            .get(&window_id)
            .unwrap()
            .redraw_requested
            .store(true, Ordering::Relaxed);

        // Manually mark that we've got an event, since configure may not generate a resize.
        self.dispatched_events = true;
    }

    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &XdgPopup) {
        let window_id = super::make_wid(popup.wl_surface());
        if !self.windows.get_mut().contains_key(&window_id) {
            tracing::debug!("got popup_done for dead popup {window_id:?}, ignoring it");
            return;
        }
        if let Some(window_requests) = self.window_requests.get_mut().get(&window_id) {
            window_requests.closed.store(true, Ordering::Relaxed);
        }
        Self::queue_close(&mut self.window_compositor_updates, window_id);
    }
}

impl DialogHandler for WinitState {
    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        dialog: &sctk::shell::xdg::dialog::Dialog,
        configure: sctk::shell::xdg::window::WindowConfigure,
        _serial: u32,
    ) {
        let window_id = super::make_wid(dialog.wl_surface());
        self.configure_xdg_toplevel(window_id, configure);
    }
    fn request_close(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &sctk::shell::xdg::dialog::Dialog,
    ) {
        let window_id = super::make_wid(window.wl_surface());
        if !self.windows.get_mut().contains_key(&window_id) {
            tracing::debug!("got close request for dead dialog {window_id:?}, ignoring it");
            return;
        }
        Self::queue_close(&mut self.window_compositor_updates, window_id);
    }
}

impl OutputHandler for WinitState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.output_described(output);
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, updated: WlOutput) {
        self.output_described(updated);
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, removed: WlOutput) {
        let was_listed = {
            let mut monitors = self.monitors.lock().unwrap();
            let pos = monitors.iter().position(|monitor| monitor.proxy == removed);
            if let Some(pos) = pos {
                monitors.remove(pos);
            }
            pos.is_some()
        };
        // An output never listed was no monitor: the lists and every window's default stand.
        if was_listed {
            self.monitors_changed();
            // Each window's surface that was on the output leaves it with the output. The
            // compositor may still send `wl_surface.leave`, but once the output is released the
            // leave carries none of its data and is not counted, and the surface keeps the output
            // in its list until then: count the leave here. `monitors_changed` above has every
            // window's default judged again.
            self.window_outputs_changed_for(&removed);
        }
    }
}

/// Whether a window takes the scale the protocol prefers before any report, 1, given the integer
/// scale of the oldest monitor its surface is on, `oldest_monitor_scale` (`None` on none).
///
/// A compositor that has reported no scale for the surface prefers 1: on a `wl_surface` of version
/// 6, "Before receiving this event the preferred buffer scale for this surface is 1"
/// (`preferred_buffer_scale`), and `wp_fractional_scale_v1` states no other initial value. The
/// window keeps the scale it took at creation while the oldest monitor its surface entered has
/// that scale, as a toolkit that scales an unreported surface by its oldest entered screen does.
/// Below version 6 without fractional scaling, sctk has reported the entered outputs' scale before
/// the surface's enter.
///
/// A scale with a fraction never came from an output: a window or popup takes it from its parent,
/// whose compositor reported it. That compositor reports, so its report for this surface is the
/// one to wait for, and comparing a fraction with an integer output scale would apply 1 before it.
fn scale_default_applies(
    fractional_scaling: bool,
    surface_version: u32,
    scale_reported: bool,
    window_scale: f64,
    oldest_monitor_scale: Option<i32>,
) -> bool {
    if !fractional_scaling && surface_version < 6 {
        return false;
    }
    let Some(oldest_monitor_scale) = oldest_monitor_scale else { return false };
    !scale_reported && window_scale.fract() == 0.0 && f64::from(oldest_monitor_scale) != window_scale
}

impl CompositorHandler for WinitState {
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wayland_client::protocol::wl_output::Transform,
    ) {
        // TODO(kchibisov) we need to expose it somehow in winit.
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        output: &WlOutput,
    ) {
        self.window_surface_on_monitors_changed(surface, output);
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        output: &WlOutput,
    ) {
        self.window_surface_on_monitors_changed(surface, output);
    }

    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        scale_factor: i32,
    ) {
        self.scale_factor_changed(surface, scale_factor as f64, true)
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        let window_id = super::make_wid(surface);
        let window = match self.windows.get_mut().get(&window_id) {
            Some(window) => window,
            None => return,
        };

        // In case we have a redraw requested we must indicate the wake up.
        if self
            .window_requests
            .get_mut()
            .get(&window_id)
            .unwrap()
            .redraw_requested
            .load(Ordering::Relaxed)
        {
            self.dispatched_events = true;
        }

        window.lock().unwrap().frame_callback_received();
    }
}

impl ProvidesRegistryState for WinitState {
    sctk::registry_handlers![OutputState, SeatState];

    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
}

// The window update coming from the compositor.
#[derive(Debug, Clone, Copy)]
pub struct WindowCompositorUpdate {
    /// The id of the window this updates belongs to.
    pub window_id: WindowId,

    /// New window size.
    pub resized: bool,

    /// New scale factor.
    pub scale_changed: bool,

    /// A configure arrived, which may change the window's state.
    pub configured: bool,

    /// Close the window.
    pub close_window: bool,
}

impl WindowCompositorUpdate {
    fn new(window_id: WindowId) -> Self {
        Self {
            window_id,
            resized: false,
            scale_changed: false,
            configured: false,
            close_window: false,
        }
    }
}

sctk::delegate_dispatch2!(WinitState);
sctk::delegate_registry!(WinitState);

#[cfg(test)]
mod tests {
    use super::scale_default_applies;

    /// Below version 6 without fractional scaling the entered outputs' scale is reported by sctk,
    /// so there is no default to apply.
    #[test]
    fn the_default_needs_version_6_or_fractional_scaling() {
        assert!(!scale_default_applies(false, 5, false, 2.0, Some(1)));
        assert!(scale_default_applies(false, 6, false, 2.0, Some(1)));
        assert!(scale_default_applies(true, 5, false, 2.0, Some(1)));
    }

    /// An unreported window takes 1 only where the oldest monitor its surface is on has another
    /// scale, and never once reported.
    #[test]
    fn the_default_applies_only_to_an_unreported_scale_the_oldest_monitor_has_not() {
        assert!(scale_default_applies(true, 6, false, 2.0, Some(1)));
        assert!(!scale_default_applies(true, 6, false, 2.0, Some(2)), "the monitor's own scale");
        assert!(!scale_default_applies(true, 6, true, 2.0, Some(1)), "a reported scale");
        assert!(scale_default_applies(true, 6, false, 1.0, Some(2)));
    }

    /// On no monitor (before the first enter, or after the surface left every monitor) there is
    /// nothing to judge the placeholder against: it stays.
    #[test]
    fn on_no_monitor_the_placeholder_stays() {
        assert!(!scale_default_applies(true, 6, false, 2.0, None));
        assert!(!scale_default_applies(true, 6, false, 1.0, None));
    }

    /// A popup or child window at its parent's fractional scale waits for its own report: the
    /// fraction never equals a monitor's integer scale, and 1 there would be a step 1.5 → 1 → 1.5.
    #[test]
    fn a_fractional_scale_from_a_parent_waits_for_the_report() {
        assert!(!scale_default_applies(true, 6, false, 1.5, Some(2)));
        assert!(!scale_default_applies(true, 6, false, 1.5, Some(1)));
        assert!(!scale_default_applies(true, 6, false, 1.25, Some(1)));
    }
}
