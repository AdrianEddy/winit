use dpi::{PhysicalPosition, PhysicalSize};
use winit_core::error::RequestError;
use winit_core::window::WindowAttributes;
use winit_x11::{EventLoop, WindowAttributesX11};
use x11rb::protocol::xproto::ConnectionExt;

#[test]
#[ignore = "requires an isolated X server without a window manager"]
fn geometry_after_destroy() {
    let event_loop = EventLoop::new().unwrap();
    let (conn, _) = x11rb::connect(None).unwrap();

    for cached in [false, true] {
        // Its position is requested by the client window, whose frame is read for it.
        let platform = WindowAttributesX11::default().with_static_gravity(true);
        let attributes = WindowAttributes::default().with_platform_attributes(Box::new(platform));
        let window = event_loop.window_target().create_window(attributes).unwrap();
        let size = window.surface_size();
        assert!(size.width > 0 && size.height > 0);
        if cached {
            window.outer_position().unwrap();
            assert_eq!(window.outer_size(), size);
        }

        // Wait for the server to destroy the window without dispatching DestroyNotify.
        conn.destroy_window(window.id().into_raw() as u32).unwrap().check().unwrap();
        assert!(matches!(window.outer_position(), Err(RequestError::Os(_))));
        // The sizes are the last that winit knew, here those of the window's creation.
        assert_eq!(window.outer_size(), size);
        assert_eq!(window.surface_size(), size);
        // The requests that read the window first stop there.
        window.set_min_surface_size(Some(PhysicalSize::new(100, 100).into()));
        window.set_resizable(false);
        let _ = window.request_surface_size(PhysicalSize::new(300, 200).into());
        window.set_outer_position(PhysicalPosition::new(10, 10).into());
        assert!(matches!(window.set_cursor_hittest(true), Err(RequestError::Os(_))));
    }
}
