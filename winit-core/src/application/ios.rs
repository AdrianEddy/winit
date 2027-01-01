use crate::application::ApplicationHandler;
use crate::event_loop::ActiveEventLoop;

/// Additional events on [`ApplicationHandler`] that are specific to iOS.
///
/// This can be registered with [`ApplicationHandler::ios_handler`].
///
/// They tell where the application's user interface is, whichever windows it has: they come also
/// while all of them are hidden. iOS lets an application use the GPU only between
/// [`will_enter_foreground()`] and [`did_enter_background()`]. Each event comes once for a change,
/// in the order of the methods below: one that leaves is no longer active before it is in the
/// background, and one that returns is in the foreground before it is active.
///
/// An application that uses the scene-based life cycle is in the foreground, or active, while one
/// of its scenes is. Scenes that the system connects for purposes of its own, such as another
/// display's, don't count. They do for [`resumed()`] and [`suspended()`], which UIKit reports for
/// the application with all its scenes, and for [`WindowEvent::Occluded`], which only windows get.
///
/// [`will_enter_foreground()`]: Self::will_enter_foreground
/// [`did_enter_background()`]: Self::did_enter_background
/// [`resumed()`]: ApplicationHandler::resumed
/// [`suspended()`]: ApplicationHandler::suspended
/// [`WindowEvent::Occluded`]: crate::event::WindowEvent::Occluded
pub trait ApplicationHandlerExtIOS: ApplicationHandler {
    /// The user interface is about to be shown.
    ///
    /// This comes at launch too, after [`can_create_surfaces()`], unless the system launched the
    /// application in the background.
    ///
    /// This corresponds to `sceneWillEnterForeground:`, or to `applicationWillEnterForeground:`
    /// without scenes.
    ///
    /// [`can_create_surfaces()`]: ApplicationHandler::can_create_surfaces
    #[doc(alias = "sceneWillEnterForeground:")]
    #[doc(alias = "applicationWillEnterForeground:")]
    fn will_enter_foreground(&mut self, event_loop: &dyn ActiveEventLoop) {
        let _ = event_loop;
    }

    /// The user interface responds to the user.
    ///
    /// This corresponds to `sceneDidBecomeActive:`, or to `applicationDidBecomeActive:` without
    /// scenes.
    #[doc(alias = "sceneDidBecomeActive:")]
    #[doc(alias = "applicationDidBecomeActive:")]
    fn did_become_active(&mut self, event_loop: &dyn ActiveEventLoop) {
        let _ = event_loop;
    }

    /// The user interface is about to stop responding to the user, though it may still be shown:
    /// behind a call or the control center, or on the way to the background.
    ///
    /// This corresponds to `sceneWillResignActive:`, or to `applicationWillResignActive:` without
    /// scenes.
    #[doc(alias = "sceneWillResignActive:")]
    #[doc(alias = "applicationWillResignActive:")]
    fn will_resign_active(&mut self, event_loop: &dyn ActiveEventLoop) {
        let _ = event_loop;
    }

    /// The user interface is no longer shown.
    ///
    /// The system may suspend the application once this returns, and end it later without another
    /// word.
    ///
    /// This corresponds to `sceneDidEnterBackground:`, or to `applicationDidEnterBackground:`
    /// without scenes.
    #[doc(alias = "sceneDidEnterBackground:")]
    #[doc(alias = "applicationDidEnterBackground:")]
    fn did_enter_background(&mut self, event_loop: &dyn ActiveEventLoop) {
        let _ = event_loop;
    }
}
