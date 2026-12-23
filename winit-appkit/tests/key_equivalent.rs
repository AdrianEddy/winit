//! A key press that stands for an item of the menu bar: the application keeps it, or the menu bar
//! has it, and never both. It is sent through `-[NSApplication sendEvent:]`, as the window server's
//! are.
//!
//! This has to run on the main thread, hence `harness = false`.

#[cfg(target_os = "macos")]
#[allow(
    clippy::disallowed_macros,
    reason = "a test binary without the test harness reports why it failed on stderr"
)]
fn main() {
    use std::cell::{Cell, RefCell};
    use std::mem;
    use std::time::{Duration, Instant};

    use dispatch2::{DispatchQueue, MainThreadBound};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSMenu, NSMenuItem,
        NSModalPanelRunLoopMode, NSTextView,
    };
    use objc2_core_foundation::{CFRunLoop, CFString};
    use objc2_foundation::{NSObject, NSPoint, NSString};
    use winit::application::ApplicationHandler;
    use winit::application::macos::ApplicationHandlerExtMacOS;
    use winit::event::{ElementState, KeyEvent, StartCause, WindowEvent};
    use winit::event_loop::run_on_demand::EventLoopExtRunOnDemand;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::keyboard::Key;
    use winit::window::{Window, WindowAttributes, WindowId};

    define_class!(
        /// The target of the menu bar's item.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Cell<u32>]
        struct Chosen;

        impl Chosen {
            #[unsafe(method(choose:))]
            fn choose(&self, _sender: Option<&AnyObject>) {
                self.ivars().set(self.ivars().get() + 1);
            }
        }
    );

    /// A menu bar whose one item is <kbd>Cmd+C</kbd>.
    fn install_menu(mtm: MainThreadMarker) -> Retained<Chosen> {
        let chosen = mtm.alloc::<Chosen>().set_ivars(Cell::new(0));
        let chosen: Retained<Chosen> = unsafe { msg_send![super(chosen), init] };
        let (bar, edit) = (NSMenu::new(mtm), NSMenu::new(mtm));
        let copy = NSMenuItem::new(mtm);
        copy.setTitle(&NSString::from_str("Copy"));
        copy.setKeyEquivalent(&NSString::from_str("c"));
        unsafe {
            copy.setTarget(Some(&chosen));
            copy.setAction(Some(sel!(choose:)));
        }
        edit.addItem(&copy);
        let top = NSMenuItem::new(mtm);
        top.setSubmenu(Some(&edit));
        bar.addItem(&top);
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&bar));
        chosen
    }

    /// Press and release <kbd>Cmd</kbd> with `letter`.
    fn press(mtm: MainThreadMarker, letter: &str, key_code: u16) {
        press_with(mtm, NSEventModifierFlags::Command, letter, key_code);
    }

    fn press_with(
        mtm: MainThreadMarker,
        modifiers: NSEventModifierFlags,
        letter: &str,
        key_code: u16,
    ) {
        let app = NSApplication::sharedApplication(mtm);
        let window = app.keyWindow().expect("the window has the keyboard");
        let letter = NSString::from_str(letter);
        for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
            let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                kind,
                NSPoint::ZERO,
                modifiers,
                0.0,
                window.windowNumber(),
                None,
                &letter,
                &letter,
                false,
                key_code,
            )
            .expect("a key event");
            app.sendEvent(&event);
        }
    }

    /// Take the event `number` from the queue, as the loop of a modal panel does.
    fn take_another_event(mtm: MainThreadMarker, number: isize) {
        let app = NSApplication::sharedApplication(mtm);
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::ZERO,
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            number,
            0,
        )
        .expect("an event");
        app.postEvent_atStart(&event, true);
        let mode = unsafe { NSModalPanelRunLoopMode };
        let taken = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::ApplicationDefined,
            None,
            mode,
            true,
        );
        assert!(taken.is_some());
    }

    /// What the application answers, and what it heard since the last look.
    #[derive(Default)]
    struct Seen {
        keeps: bool,
        /// It gives the keyboard away when it is asked.
        leaves: bool,
        /// It runs an event loop when it is asked.
        waits: bool,
        /// It is woken by its proxy in a run loop that takes no event.
        wakes: bool,
        woken: usize,
        command: bool,
        asked: Vec<Key>,
        pressed: Vec<Key>,
        released: Vec<Key>,
        done: bool,
    }

    thread_local! {
        static SEEN: RefCell<Seen> = RefCell::default();
    }

    /// Press <kbd>Cmd</kbd> with `letter` where the application answers `keeps`: what it was asked,
    /// the presses and the releases that it got, and how often the menu's item was chosen by then.
    fn outcome(
        chosen: &Chosen,
        keeps: bool,
        letter: &str,
        code: u16,
    ) -> (usize, usize, usize, u32) {
        SEEN.with_borrow_mut(|seen| seen.keeps = keeps);
        press(chosen.mtm(), letter, code);
        SEEN.with_borrow_mut(|seen| {
            let letter = Key::Character(letter.into());
            let [asked, pressed, released] =
                [&mut seen.asked, &mut seen.pressed, &mut seen.released].map(mem::take);
            assert!(asked.iter().chain(&pressed).chain(&released).all(|key| *key == letter));
            (asked.len(), pressed.len(), released.len(), chosen.ivars().get())
        })
    }

    #[derive(Default)]
    struct App {
        window: Option<Box<dyn Window>>,
        chosen: Option<Retained<Chosen>>,
    }

    impl ApplicationHandler for App {
        fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
            let mtm = MainThreadMarker::new().unwrap();
            self.window = Some(event_loop.create_window(WindowAttributes::default()).unwrap());
            self.chosen = Some(install_menu(mtm));
            // Let the window get the keyboard.
            let at = Instant::now() + Duration::from_millis(500);
            event_loop.set_control_flow(ControlFlow::WaitUntil(at));
        }

        fn new_events(&mut self, event_loop: &dyn ActiveEventLoop, cause: StartCause) {
            if !matches!(cause, StartCause::ResumeTimeReached { .. }) {
                return;
            }
            event_loop.set_control_flow(ControlFlow::Wait);
            let chosen = self.chosen.take().unwrap();
            // The application is handling this very event: it can't be asked.
            assert_eq!(outcome(&chosen, true, "c", 8), (0, 0, 0, 1), "while a handler runs");

            // AppKit's own turn, with no handler running.
            let chosen = MainThreadBound::new(chosen, MainThreadMarker::new().unwrap());
            DispatchQueue::main().exec_async(move || {
                let chosen = chosen.into_inner(MainThreadMarker::new().unwrap());
                // A press without <kbd>Cmd</kbd>, so that the next one has a modifier to tell.
                press_with(chosen.mtm(), NSEventModifierFlags::empty(), "j", 38);
                SEEN.with_borrow_mut(|seen| {
                    assert!(!mem::take(seen).command);
                });
                assert_eq!(outcome(&chosen, true, "c", 8), (1, 1, 1, 1), "a press that is kept");
                assert_eq!(outcome(&chosen, false, "c", 8), (1, 0, 1, 2), "a press for the menu");
                assert_eq!(outcome(&chosen, false, "k", 40), (1, 1, 1, 2), "a press for no item");

                // The keyboard goes elsewhere while the application is asked.
                let window = NSApplication::sharedApplication(chosen.mtm()).keyWindow().unwrap();
                let view = window.firstResponder();
                SEEN.with_borrow_mut(|seen| seen.leaves = true);
                assert_eq!(outcome(&chosen, true, "c", 8), (1, 0, 0, 2), "a press for nobody");
                SEEN.with_borrow_mut(|seen| seen.leaves = false);
                assert!(window.makeFirstResponder(view.as_deref()));

                // The application takes another event when it is asked.
                SEEN.with_borrow_mut(|seen| seen.waits = true);
                for keeps in [true, false] {
                    let outcome = outcome(&chosen, keeps, "c", 8);
                    assert_eq!(outcome, (1, 0, 1, 2), "a press that is over");
                }
                SEEN.with_borrow_mut(|seen| {
                    (seen.waits, seen.wakes, seen.woken) = (false, true, 0)
                });

                // A wake-up is told, and is no event: the press goes where the answer says.
                assert_eq!(outcome(&chosen, true, "c", 8), (1, 1, 1, 2), "a press that is kept");
                assert_eq!(outcome(&chosen, false, "c", 8), (1, 0, 1, 3), "a press for the menu");
                SEEN.with_borrow_mut(|seen| {
                    assert_eq!(seen.woken, 2);
                    seen.wakes = false;
                });

                // A view of another kind has the keyboard.
                let text = NSTextView::new(chosen.mtm());
                window.contentView().unwrap().addSubview(&text);
                assert!(window.makeFirstResponder(Some(&text)));
                assert_eq!(outcome(&chosen, true, "c", 8), (0, 0, 0, 4), "another view's press");
                SEEN.with_borrow_mut(|seen| seen.done = true);
            });
        }

        fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, event: WindowEvent) {
            SEEN.with_borrow_mut(|seen| match event {
                WindowEvent::ModifiersChanged(now) => seen.command = now.state().meta_key(),
                WindowEvent::KeyboardInput { event, .. } => match event.state {
                    ElementState::Pressed => seen.pressed.push(event.logical_key),
                    ElementState::Released => seen.released.push(event.logical_key),
                },
                _ => {},
            });
        }

        fn proxy_wake_up(&mut self, _: &dyn ActiveEventLoop) {
            SEEN.with_borrow_mut(|seen| seen.woken += 1);
        }

        fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
            if SEEN.with_borrow(|seen| seen.done) {
                event_loop.exit();
            }
        }

        fn macos_handler(&mut self) -> Option<&mut dyn ApplicationHandlerExtMacOS> {
            Some(self)
        }
    }

    impl ApplicationHandlerExtMacOS for App {
        fn key_equivalent(
            &mut self,
            event_loop: &dyn ActiveEventLoop,
            _: WindowId,
            event: &KeyEvent,
        ) -> bool {
            let (leaves, waits, wakes) = SEEN.with_borrow_mut(|seen| {
                assert!(seen.command, "the modifiers are told before the question");
                seen.asked.push(event.logical_key.clone());
                (seen.leaves, seen.waits, seen.wakes)
            });
            if waits {
                let number = SEEN.with_borrow(|seen| seen.keeps).into();
                take_another_event(MainThreadMarker::new().unwrap(), number);
            }
            if wakes {
                event_loop.create_proxy().wake_up();
                let mode = CFString::from_static_str("NSModalPanelRunLoopMode");
                CFRunLoop::run_in_mode(Some(&mode), 0.1, false);
            }
            if leaves {
                let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
                assert!(app.keyWindow().unwrap().makeFirstResponder(None));
            }
            SEEN.with_borrow(|seen| seen.keeps)
        }
    }

    // A window that never gets the keyboard would leave the loop waiting forever.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(10));
        eprintln!("the presses were not made");
        std::process::exit(1);
    });

    let mut event_loop = EventLoop::new().unwrap();
    event_loop.run_app_on_demand(&mut App::default()).unwrap();
    assert!(SEEN.with_borrow(|seen| seen.done));
}

#[cfg(not(target_os = "macos"))]
fn main() {}
