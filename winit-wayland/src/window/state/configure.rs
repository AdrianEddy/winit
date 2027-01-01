use std::num::NonZeroU32;
use std::sync::Arc;

use dpi::LogicalSize;
use sctk::reexports::csd_frame::{DecorationsFrame, WindowState as XdgWindowState};
#[cfg(feature = "sctk-adwaita")]
use sctk::shell::WaylandSurface;
use sctk::shell::xdg::popup::{ConfigureKind, PopupConfigure};
use sctk::shell::xdg::window::{DecorationMode, WindowConfigure};
use sctk::shm::Shm;
use sctk::subcompositor::SubcompositorState;
use tracing::warn;

#[cfg(feature = "sctk-adwaita")]
use super::create_sctk_adwaita_config;
use super::{
    MAX_WINDOW_SIZE, MIN_WINDOW_SIZE, WindowState, WindowType, WinitFrame, given_surface_size,
};

impl WindowState {
    pub fn configure_popup(&mut self, mut configure: PopupConfigure) -> bool {
        // NOTE: when using fractional scaling or wl_compositor@v6 the scaling
        // should be delivered before the first configure, thus apply it to
        // properly scale the physical sizes provided by the users.
        if let Some(initial_size) = self.initial_size.take() {
            self.size = given_surface_size(initial_size, self.scale_factor);
        }

        // The popup was constrained to a different size by the compositor
        let constrained = self.size.width != configure.width as u32
            || self.size.height != configure.height as u32;
        let new_size =
            LogicalSize { width: configure.width as u32, height: configure.height as u32 };

        // NOTE: Set the configure before doing a resize, since we query it during it.
        if let WindowType::Popup { last_configure, parent_origin, .. } = &mut self.window {
            let kind = configure.kind.clone();
            // Consider the frame
            configure.position.0 += parent_origin.x;
            configure.position.1 += parent_origin.y;
            *last_configure = Some(configure);

            // Always resize on the initial configure to properly initialize the viewport
            // destination and window geometry. This is required for fractional scaling
            // to work correctly: without calling resize(), viewport.set_destination()
            // is never called, and the compositor would interpret the buffer size as
            // logical pixels, making the popup appear at the wrong size. Also resize
            // when the compositor constrained us to a different size than requested.
            if matches!(kind, ConfigureKind::Initial) || constrained {
                self.resize(new_size);
                true
            } else {
                false
            }
        } else {
            tracing::error!(
                "configure_popup called for window type unequal of popup. This should never \
                 happen, because we start configuring with a popup"
            );
            false
        }
    }

    /// Creates (or drops) the CSD frame per `configure`'s decoration mode, and computes the
    /// surface size to apply, accounting for borders, configure bounds, and resize increments.
    ///
    /// Used by [`Self::configure_xdg_toplevel`] to configure the `xdg_toplevel`-based `Window`
    /// and `Dialog` surfaces from the same [`WindowConfigure`] event shape.
    fn configure_frame_and_size(
        &mut self,
        configure: &WindowConfigure,
        shm: &Shm,
        subcompositor: &Option<Arc<SubcompositorState>>,
    ) -> LogicalSize<u32> {
        // NOTE: when using fractional scaling or wl_compositor@v6 the scaling
        // should be delivered before the first configure, thus apply it to
        // properly scale the physical sizes provided by the users.
        if let Some(initial_size) = self.initial_size.take() {
            self.size = given_surface_size(initial_size, self.scale_factor);
            self.stateless_size = self.size;
            self.reapply_initial_surface_size_limits();
        }

        if let Some(subcompositor) = subcompositor.as_ref().filter(|_| {
            configure.decoration_mode == DecorationMode::Client
                && self.frame.is_none()
                && !self.csd_fails
        }) {
            // The frame is made from the decoration settings read already, starting no process. A
            // hidden one has none read and waits for none: `set_decorate` asks when it is shown.
            #[cfg(feature = "sctk-adwaita")]
            let (generation, settings) = match &self.decoration_settings {
                Some(settings) if self.decorate => settings.for_frame(),
                Some(settings) => settings.current(),
                None => Default::default(),
            };
            #[cfg(feature = "sctk-adwaita")]
            let frame = WinitFrame::with_settings(
                &self.window,
                shm,
                self.compositor.clone(),
                subcompositor.clone(),
                self.queue_handle.clone(),
                create_sctk_adwaita_config(self.theme, &settings),
                &settings,
            );
            #[cfg(not(feature = "sctk-adwaita"))]
            let frame = WinitFrame::new(
                &self.window,
                shm,
                subcompositor.clone(),
                self.queue_handle.clone(),
            );
            match frame {
                Ok(mut frame) => {
                    frame.set_title(&self.title);
                    frame.set_scaling_factor(self.scale_factor);
                    // Hide the frame if we were asked to not decorate.
                    frame.set_hidden(!self.decorate);
                    self.frame = Some(frame);
                    #[cfg(feature = "sctk-adwaita")]
                    {
                        self.decoration_generation = generation;
                        tracing::debug!(
                            window = ?crate::make_wid(self.window.wl_surface()),
                            generation,
                            settings = ?settings,
                            explicit_theme = ?self.theme,
                            "decoration frame created"
                        );
                        if self.decorate
                            && let Some(settings) = &self.decoration_settings
                        {
                            settings.frame_created();
                        }
                    }
                },
                Err(err) => {
                    warn!("Failed to create client side decorations frame: {err}");
                    self.csd_fails = true;
                },
            }
        } else if configure.decoration_mode == DecorationMode::Server {
            // Drop the frame for server side decorations to save resources.
            self.frame = None;
        }

        let stateless = Self::is_stateless(configure);

        if let Some(frame) = self.frame.as_mut() {
            // Configure the window states.
            frame.update_state(configure.state);
        }

        let own_size = if stateless { self.stateless_size } else { self.size };
        let mut new_size = self.surface_size_in(configure, own_size);
        let constrain = configure.new_size.0.is_none() || configure.new_size.1.is_none();

        // Apply configure bounds only where the compositor let the user decide what size to pick.
        let bounds = self.surface_size_bounds(configure);
        if configure.new_size.0.is_none() {
            new_size.width =
                bounds.0.map_or(new_size.width, |bound| new_size.width.min(bound.get()));
        }
        if configure.new_size.1.is_none() {
            new_size.height =
                bounds.1.map_or(new_size.height, |bound| new_size.height.min(bound.get()));
        }

        // Apply size increments.
        //
        // We conditionally apply increments to avoid conflicts with the compositor's layout rules:
        // 1. If the window is floating (constrain == true), we snap to increments to ensure the
        //    app's grid alignment.
        // 2. If the user is interactively resizing (is_resizing), we snap the size to provide
        //    feedback.
        //
        // However, we MUST NOT snap if the compositor enforces a specific size (constrain == false,
        // or states like Maximized/Tiled). Snapping in these cases (e.g. corner tiling) would
        // shrink the window below the allocated area, creating visible gaps between valid
        // windows or screen edges. Nor do we where the user cannot resize the window: it has the
        // size the application gave it.
        let was_resizing = matches!(
            &self.window,
            WindowType::Window { last_configure: Some(last), .. }
            | WindowType::Dialog { last_configure: Some(last), .. }
                if last.is_resizing()
        );
        if (constrain || configure.is_resizing() || was_resizing)
            && stateless
            && self.resizable
            && let Some(increments) = self.resize_increments
        {
            // We use min size as a base size for the increments, similar to how X11 does it.
            //
            // This ensures that we can always reach the min size and the increments are
            // calculated from it.
            let snap = |size: u32, min: u32, increment: u32, floor: u32| {
                let min = min.min(MAX_WINDOW_SIZE);
                let steps = size.saturating_sub(min) / increment;
                let floor_steps = floor.saturating_sub(min).div_ceil(increment);
                min + steps.max(floor_steps) * increment
            };
            let min = self.min_surface_size;
            let (width, height) = (
                snap(new_size.width, min.width, increments.width, MIN_WINDOW_SIZE.width),
                snap(new_size.height, min.height, increments.height, MIN_WINDOW_SIZE.height),
            );

            new_size = (width, height).into();
        }

        new_size
    }

    /// The surface size in a window of the size that `configure` asks for: what the client side
    /// decorations leave of it, if they are shown. A dimension that it leaves to the client is that
    /// of `own_size`.
    pub(super) fn surface_size_in(
        &self,
        configure: &WindowConfigure,
        own_size: LogicalSize<u32>,
    ) -> LogicalSize<u32> {
        let (width, height) = configure.new_size;
        let given = (width.unwrap_or(NonZeroU32::MIN), height.unwrap_or(NonZeroU32::MIN));
        let (inner_width, inner_height) = match self.frame.as_ref() {
            Some(frame) => frame.subtract_borders(given.0, given.1),
            None => (Some(given.0), Some(given.1)),
        };
        LogicalSize::new(
            width.map_or(own_size.width, |_| inner_width.map_or(1, NonZeroU32::get)),
            height.map_or(own_size.height, |_| inner_height.map_or(1, NonZeroU32::get)),
        )
    }

    /// Update the last-received configure and resize if necessary.
    ///
    /// Used for both `Window` and `Dialog`, since both are backed by an `xdg_toplevel` and
    /// receive the same [`WindowConfigure`] event shape (unlike `Popup`, handled by
    /// [`Self::configure_popup`]).
    pub fn configure_xdg_toplevel(
        &mut self,
        configure: WindowConfigure,
        shm: &Shm,
        subcompositor: &Option<Arc<SubcompositorState>>,
    ) -> bool {
        let new_size = self.configure_frame_and_size(&configure, shm, subcompositor);

        let new_state = configure.state;
        let last_configure = match &mut self.window {
            WindowType::Window { last_configure, .. }
            | WindowType::Dialog { last_configure, .. } => last_configure,
            WindowType::Popup { .. } => {
                tracing::error!(
                    "configure_xdg_toplevel called for a `Popup`. This should never happen, \
                     because popups are configured through `configure_popup`"
                );
                return false;
            },
        };

        let old_state = last_configure.as_ref().map(|configure| configure.state);
        let decoration_mode_changed = last_configure
            .as_ref()
            .is_some_and(|last| last.decoration_mode != configure.decoration_mode);

        let state_change_requires_resize = old_state
            .map(|old_state| {
                !old_state
                    .symmetric_difference(new_state)
                    .difference(XdgWindowState::ACTIVATED | XdgWindowState::SUSPENDED)
                    .is_empty()
            })
            // NOTE: `None` is present for the initial configure, thus we must always resize.
            .unwrap_or(true);

        // NOTE: Set the configure before doing a resize, since we query it during it.
        *last_configure = Some(configure);

        if state_change_requires_resize
            || new_size != self.surface_size()
            || decoration_mode_changed
        {
            self.resize(new_size);
            true
        } else {
            false
        }
    }
}
