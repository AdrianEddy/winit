The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

The sections should follow the order `Added`, `Changed`, `Deprecated`,
`Removed`, and `Fixed`.

Platform specific changed should be added to the end of the section and grouped
by platform name. Common API additions should have `, implemented` at the end
for platforms where the API was initially implemented. See the following example
on how to add them:

```md
### Added

- Add `Window::turbo()`, implemented on X11, Wayland, and Web.
- On X11, add `Window::some_rare_api`.
- On X11, add `Window::even_more_rare_api`.
- On Wayland, add `Window::common_api`.
- On Windows, add `Window::some_rare_api`.
```

When the change requires non-trivial amount of work for users to comply
with it, the migration guide should be added below the entry, like:

```md
- Deprecate `Window` creation outside of `EventLoop::run`

  This was done to simply migration in the future. Consider the
  following code:

  // Code snippet.

  To migrate it we should do X, Y, and then Z, for example:

  // Code snippet.

```

The migration guide could reference other migration examples in the current
changelog entry.

### Changed

- Bump MSRV from `1.86` to `1.88`.

## Unreleased

### Added

- Add `WindowType::Dialog` and `WindowAttributes::with_modal()`, implemented on Wayland, Windows and macOS. On Wayland, a normal window with the same parent is created if the compositor lacks `xdg-dialog-v1`.
- On Web, add `WaitUntilStrategy::Timeout`, which waits with `setTimeout()` even where the
  Prioritized Task Scheduling API is available.
- On Wayland, add `ActiveEventLoopExtWayland::reload_decoration_settings` and
  `ActiveEventLoopExtWayland::set_decoration_settings_refresh`, for when the desktop settings that
  client-side decorations are drawn with are read again.
- On macOS, add `ApplicationHandlerExtMacOS::key_equivalent`, with which an application keeps a key
  press that would go to an item of its menu bar.
- Add `Window::set_focusable()` and `WindowAttributes::with_focusable()`, for a window that doesn't
  take the keyboard focus, implemented on Windows, macOS and X11.
- On Android, report mice, touchpads and pens: hovering, buttons, the wheel, and a pen's pressure,
  tilt and side buttons.

### Changed

- On Wayland, a window created with a parent window now calls `xdg_toplevel.set_parent` with that
  parent, and is closed together with its parent: it receives `WindowEvent::Destroyed` and no
  further events. The window stays visible until the application drops it, and so does its parent,
  which is only destroyed once all its child windows and popups have been dropped.
- On Wayland, creating a window whose parent is not a Wayland window, not a window created by the
  same event loop, or a popup now fails with `CreateWindowError::InvalidAttribute`. Previously,
  the parent was silently ignored.
- On Wayland, the desktop settings that client-side decorations are drawn with (color scheme, title
  bar font, button layout) are read on a thread of their own and shared by every window, instead of
  by helper processes on the event loop's thread for every window's frame. The first window with such
  decorations waits for them for at most 100 ms. `Window::set_theme(None)` on a window that follows
  the desktop already no longer reads the color scheme again;
  `ActiveEventLoopExtWayland::reload_decoration_settings` does.
- On Web, `ControlFlow::Poll` and an expired `ControlFlow::WaitUntil` that fall back from the
  Prioritized Task Scheduling API post a message on a `MessageChannel` instead of calling
  `setTimeout(…, 0)`, which browsers clamp to 4 ms when timers are nested.

### Fixed

- Fix `RgbaIcon::new` and `CustomCursorSource::from_rgba` rejecting every valid
  RGBA buffer.
- On macOS, fix text selected from the Character Viewer not producing an IME commit.
- On macOS, fix a panic ("tried to handle event while another event is
  currently being handled") when a nested run loop runs inside an event
  handler, such as a modal `NSAlert` or `NSOpenPanel` or a drag-tracking
  session, and the event loop proxy is woken or an event is queued meanwhile.
  Such calls are now delivered once the outer handler returns.
- On Wayland, fix text not being copied to some application due to missing some mime types.
- On Wayland, a maximized or tiled window keeps the size that the compositor gave it when its
  client-side decorations are shown or hidden: the surface is resized, with a
  `WindowEvent::SurfaceResized`. It kept its size before, and the window broke the configured one.
- On Wayland, fix `Window::current_monitor` panicking when another library on the
  same connection, such as an embedded browser, binds `wl_output`s of its own.
- On Wayland, give a window that was tiled to a half or a quarter of the screen its own size back when
  it floats again.
- On Wayland, fix `Window::set_theme` and `Window::set_decorations` called from another thread not
  redrawing the client-side decorations of a window whose event loop is idle.
- On Windows, fix incorrect detection of the system theme.
- On Windows, keep the extended styles that the application set on the window itself, such as
  `WS_EX_TOOLWINDOW` or `WS_EX_LAYERED` with an alpha. Showing the window, or any other change of
  its style by winit, took them away.
- On Windows, fix `Window::surface_position` always returning `(0, 0)`: it is now the offset of the
  client area in the window.
- On Windows, create a window given a position on the monitor that holds it, at that monitor's DPI,
  instead of on the default monitor and moving it there: on a monitor of another DPI, the move
  rescaled the window, so a physical surface size came back multiplied by the ratio of the DPIs.
- On macOS, convert a physical position and surface size given at window creation with the scale
  factor of the screen the position is on, not the main screen's.
- On Windows, entering fullscreen, through `Window::set_fullscreen` or at creation, no longer
  activates a hidden window, which its show activates, nor a window created with
  `WindowAttributes::with_active(false)`, and leaving fullscreen no longer shows a hidden window.
- On Android, exit the event loop when the `Activity` is destroyed, and allow a new one once it has been dropped.
- On Android with `GameActivity`, fix the force of a touch, which was always 0, and a panic at the
  ninth finger.
- On Android, a touch's force no longer goes above 1.
- On Android 13 and later, fix a touch that the system takes for a palm ending as a release. It now
  leaves without one, as other canceled touches do.
- On Android, fix the last finger lifted being reported as the primary pointer when it wasn't.
- On Android, fix fingers staying down for good when the system dropped the end of their gesture:
  they leave when the next one starts, or when the window goes.
- On Android, fix `EventLoopProxy::wake_up` failing to wake the event loop
  while the application is paused or before its first `onResume`.
- On Android, send `WindowEvent::ModifiersChanged`: a hardware keyboard's Shift, Ctrl, Alt and Meta
  were never told. Right Alt is AltGr where the layout has characters under it.
- On Android, name a key that is pressed with Ctrl, Alt or Meta by the keyboard's layout instead of
  a US one, without text, and `KeyEvent::key_without_modifiers` without Shift too.
- On Android, report Tab and Enter as named keys, and the keypad without Num Lock as the arrows, Home,
  End and so on.
- On Android, set `is_synthetic` for the release of a key that the system takes back, as the window loses
  the focus or the keyboard is removed.
- On Windows, keep the theme given to `Window::set_theme` when a system setting changes.
- On X11, `Window::set_theme(None)` takes the theme hint away instead of asking for the dark one.
- On Windows, fix a panic in `MonitorHandle::name` when the monitor has been unplugged or switched off,
  and in `Window::set_fullscreen` when it has or when it refuses the video mode. A borderless
  fullscreen on a monitor that is gone takes the one that the window is on, and after an exclusive
  one that failed the window is what it was before, and `Window::fullscreen` says so.
- On macOS, fix a panic when a display is unplugged or goes to sleep while the monitors are listed or
  `MonitorHandle::current_video_mode` is read, while a window moves with no screen connected, and in
  `Window::set_fullscreen` and `WindowExtMacOS::set_simple_fullscreen`. A borderless fullscreen on a
  monitor that is gone takes the one that the window is on, and an exclusive one that fails leaves the
  window and the display as they were; it left the display captured where it lacked the video mode.
- On macOS, `MonitorHandle::name`, `position` and `current_video_mode` are `None` for a monitor that is
  gone. They were the main display's.
