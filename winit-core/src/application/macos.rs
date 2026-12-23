use crate::application::ApplicationHandler;
use crate::event::KeyEvent;
use crate::event_loop::ActiveEventLoop;
use crate::window::WindowId;

/// Additional events on [`ApplicationHandler`] that are specific to macOS.
///
/// This can be registered with [`ApplicationHandler::macos_handler`].
pub trait ApplicationHandlerExtMacOS: ApplicationHandler {
    /// The system interpreted a keypress as a standard key binding command.
    ///
    /// Examples include inserting tabs and newlines, or moving the insertion point, see
    /// [`NSStandardKeyBindingResponding`] for the full list of key bindings. They are often text
    /// editing related.
    ///
    /// This corresponds to the [`doCommandBySelector:`] method on `NSTextInputClient`.
    ///
    /// The `action` parameter contains the string representation of the selector. Examples include
    /// `"insertBacktab:"`, `"indent:"` and `"noop:"`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// impl ApplicationHandlerExtMacOS for App {
    ///     fn standard_key_binding(
    ///         &mut self,
    ///         event_loop: &dyn ActiveEventLoop,
    ///         window_id: WindowId,
    ///         action: &str,
    ///     ) {
    ///         match action {
    ///             "moveBackward:" => self.cursor.position -= 1,
    ///             "moveForward:" => self.cursor.position += 1,
    ///             _ => {} // Ignore other actions
    ///         }
    ///     }
    /// }
    /// ```
    ///
    /// [`NSStandardKeyBindingResponding`]: https://developer.apple.com/documentation/appkit/nsstandardkeybindingresponding?language=objc
    /// [`doCommandBySelector:`]: https://developer.apple.com/documentation/appkit/nstextinputclient/1438256-docommandbyselector?language=objc
    #[doc(alias = "doCommandBySelector:")]
    fn standard_key_binding(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        action: &str,
    ) {
        let _ = event_loop;
        let _ = window_id;
        let _ = action;
    }

    /// A key was pressed that may stand for an item of the menu bar, and the window is asked first.
    ///
    /// AppKit offers such a press to the views of the key window before it offers it to the menu
    /// bar. Return `true` to keep it: the menu bar doesn't get it, and it is handled like any other
    /// press right after this call, which sends a [`WindowEvent::KeyboardInput`] unless an input
    /// method takes it. An application whose text field has the focus keeps <kbd>Cmd+C</kbd> this
    /// way, though its menu bar has a "Copy" item with that key.
    ///
    /// Answer without an event loop of your own, such as a modal panel's: once it has taken another
    /// event, nobody gets the press. Nor does anybody get one that is kept by a window that doesn't
    /// have the keyboard any more.
    ///
    /// With `false`, the default, the menu bar comes first, and a press that stands for none of its
    /// items is handled like any other.
    ///
    /// A key that is held is asked about again for every repeat ([`KeyEvent::repeat`]).
    ///
    /// AppKit needs the answer at once. So this isn't called, and the menu bar comes first, while
    /// the application is handling another event.
    ///
    /// This corresponds to the [`performKeyEquivalent:`] method on `NSView`.
    ///
    /// [`WindowEvent::KeyboardInput`]: crate::event::WindowEvent::KeyboardInput
    /// [`performKeyEquivalent:`]: https://developer.apple.com/documentation/appkit/nsview/performkeyequivalent(with:)?language=objc
    #[doc(alias = "performKeyEquivalent:")]
    fn key_equivalent(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        event: &KeyEvent,
    ) -> bool {
        let _ = event_loop;
        let _ = window_id;
        let _ = event;
        false
    }
}
