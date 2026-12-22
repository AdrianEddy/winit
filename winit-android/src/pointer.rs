//! Turns Android's motion events into winit's pointer events.
//!
//! Android reports fingers, mice, touchpads and pens through one kind of event. What a pointer is
//! gets decided when it comes down or hovers, and holds until it leaves: a finger that turns out to
//! be a palm changes its tool on the way.

use std::f64::consts::{FRAC_PI_2, TAU};
use std::time::{Duration, Instant};

use android_activity::input::{ButtonState, MotionAction, Source, ToolType};
use dpi::PhysicalPosition;
use winit_core::event::{
    ButtonSource, DeviceId, ElementState, EventTime, FingerId, Force, HistoricalMoveEvent,
    MouseButton, MouseScrollDelta, PointerKind, PointerSource, ScrollSource, TabletToolAngle,
    TabletToolButton, TabletToolData, TabletToolKind, TouchPhase, WindowEvent,
};

#[cfg(test)]
mod tests;

/// `MotionEvent.BUTTON_*`.
const PRIMARY: u32 = 1;
const SECONDARY: u32 = 1 << 1;
const TERTIARY: u32 = 1 << 2;
const BACK: u32 = 1 << 3;
const FORWARD: u32 = 1 << 4;
const STYLUS_PRIMARY: u32 = 1 << 5;
const STYLUS_SECONDARY: u32 = 1 << 6;

const MOUSE_BUTTONS: [(u32, MouseButton); 5] = [
    (PRIMARY, MouseButton::Left),
    (SECONDARY, MouseButton::Right),
    (TERTIARY, MouseButton::Middle),
    (BACK, MouseButton::Back),
    (FORWARD, MouseButton::Forward),
];

/// A pen's side buttons. Android also reports them as the mouse buttons they stood for before it
/// had constants of their own.
const TOOL_BUTTONS: [(u32, TabletToolButton); 2] = [
    (STYLUS_PRIMARY | SECONDARY, TabletToolButton::Barrel),
    (STYLUS_SECONDARY | TERTIARY, TabletToolButton::Other(1)),
];

/// How long a pointer's leaving is kept back. Android ends the hovering right before a press and
/// starts it again right after a lift, in events of their own that the application's threads may
/// hand over one by one.
const LEAVE_DELAY: Duration = Duration::from_millis(10);

/// What a motion event says about one of its pointers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sample {
    /// When the input happened. `None` where no input did: the window went.
    pub time: Option<EventTime>,
    pub device: i32,
    pub pointer: i32,
    pub source: Source,
    pub tool: ToolType,
    pub buttons: ButtonState,
    pub position: PhysicalPosition<f64>,
    pub pressure: f32,
    pub tilt: f32,
    pub orientation: f32,
    /// `AXIS_HSCROLL` and `AXIS_VSCROLL`.
    pub scroll: (f32, f32),
    /// `FLAG_CANCELED`: the pointer that goes up was a palm, or another touch not meant.
    pub canceled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Finger,
    Mouse,
    Tool(TabletToolKind),
    Unknown,
}

/// A pointer that has entered and not left.
#[derive(Clone, Copy, Debug)]
struct Tracked {
    device: i32,
    kind: Kind,
    /// Android's id of the pointer while it is down.
    contact: Option<i32>,
    primary: bool,
    /// The buttons reported as pressed. A pen's tip isn't one of them.
    held: u32,
    /// It came down with no button named, as an accessibility service clicks: the primary one.
    unnamed: bool,
    /// When it leaves, unless it is heard of before.
    leaving: Option<Instant>,
    /// What was heard of it last: where it is, and where it leaves.
    last: Sample,
}

#[derive(Debug, Default)]
pub(crate) struct Pointers {
    tracked: Vec<Tracked>,
    /// The latest time that was told of each device. What leaves later has no older one: the times
    /// of a device never decrease.
    told: Vec<(i32, EventTime)>,
}

type Emit<'a> = &'a mut dyn FnMut(WindowEvent);

/// The samples that Android batched into a move ahead of its own, oldest first.
type History<'a> = &'a mut dyn Iterator<Item = Sample>;

impl Pointers {
    pub(crate) fn handle(
        &mut self,
        action: MotionAction,
        sample: &Sample,
        history: History<'_>,
        now: Instant,
        emit: Emit<'_>,
    ) {
        match action {
            MotionAction::Down => {
                // Android may drop the end of a gesture, when the application is switched say.
                self.cancel(sample, emit);
                self.down(true, sample, emit);
            },
            MotionAction::PointerDown => self.down(false, sample, emit),
            MotionAction::Move => {
                if let Some(index) = self.contact(sample) {
                    emit(moved(&self.tracked[index], sample, history));
                    self.set_buttons(index, sample.buttons.0, sample, emit);
                }
            },
            MotionAction::PointerUp => self.up(sample, now, emit),
            // The last pointer goes up, or the system takes them all.
            MotionAction::Up => {
                self.up(sample, now, emit);
                self.cancel(sample, emit);
            },
            MotionAction::Cancel => self.cancel(sample, emit),
            // While a pointer hovers Android tells of its buttons here alone.
            MotionAction::HoverEnter | MotionAction::HoverMove => {
                let kind = hovering_kind(sample);
                let known =
                    self.hovering(sample).is_some_and(|it| Some(self.tracked[it].kind) == kind);
                if let Some(index) = self.hover(sample, emit) {
                    // Entering says where the pointer is, and nothing of the samples before.
                    let mut history = history.peekable();
                    if known || history.peek().is_some() {
                        emit(moved(&self.tracked[index], sample, &mut history));
                    }
                    self.set_buttons(index, sample.buttons.0, sample, emit);
                }
            },
            MotionAction::HoverExit => {
                if let Some(index) = self.hovering(sample) {
                    self.tracked[index].leaving = Some(now + LEAVE_DELAY);
                    self.tracked[index].last = *sample;
                }
            },
            // Of two buttons that change at once each has an event, whose state has the other
            // half changed.
            MotionAction::ButtonPress | MotionAction::ButtonRelease => {
                if let Some(index) = self.contact(sample).or_else(|| self.hover(sample, emit)) {
                    let held = self.tracked[index].held;
                    let held = if action == MotionAction::ButtonPress {
                        held | sample.buttons.0
                    } else {
                        held & sample.buttons.0
                    };
                    self.set_buttons(index, held, sample, emit);
                }
            },
            MotionAction::Scroll => {
                let (horizontal, vertical) = sample.scroll;
                if sample.scroll != (0., 0.)
                    && self.contact(sample).or_else(|| self.hover(sample, emit)).is_some()
                {
                    emit(WindowEvent::MouseWheel {
                        device_id: device_id(sample),
                        event_time: sample.time,
                        // Android's horizontal axis moves the view, winit's the content.
                        delta: MouseScrollDelta::LineDelta(-horizontal, vertical),
                        phase: TouchPhase::Moved,
                        source: ScrollSource::Unknown,
                    });
                }
            },
            _ => {},
        }
        self.tell_time(sample.device, sample.time);
    }

    /// When the next pointer leaves if it isn't heard of before.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.tracked.iter().filter_map(|it| it.leaving).min()
    }

    /// Lets the pointers leave whose time has come.
    pub(crate) fn leave_overdue(&mut self, now: Instant, emit: Emit<'_>) {
        while let Some(index) =
            self.tracked.iter().position(|it| it.leaving.is_some_and(|at| at <= now))
        {
            self.hover_out(index, emit);
        }
    }

    /// An event of `device` was told with `time`, a key's too.
    pub(crate) fn tell_time(&mut self, device: i32, time: Option<EventTime>) {
        let Some(time) = time else { return };
        match self.told.iter_mut().find(|(told, _)| *told == device) {
            Some((_, latest)) => *latest = time.max(*latest),
            None => self.told.push((device, time)),
        }
    }

    /// The window is gone, and with it every pointer. What goes on is told to another window, as
    /// the events of a pointer that isn't known.
    pub(crate) fn leave_all(&mut self, emit: Emit<'_>) {
        while let Some(first) = self.tracked.first_mut() {
            first.last.time = None;
            let down = first.contact.is_some();
            if down {
                self.leave(0, emit);
            } else {
                self.hover_out(0, emit);
            }
        }
    }

    /// Lets every pointer of the sample's device leave that is still down, without a release.
    fn cancel(&mut self, sample: &Sample, emit: Emit<'_>) {
        while let Some(index) =
            self.tracked.iter().position(|it| it.device == sample.device && it.contact.is_some())
        {
            self.tracked[index].last.time = sample.time;
            self.leave(index, emit);
            self.tell_time(sample.device, sample.time);
        }
    }

    /// A hovering pointer leaves, its buttons released.
    fn hover_out(&mut self, index: usize, emit: Emit<'_>) {
        let mut last = self.tracked[index].last;
        if let Some((_, told)) = self.told.iter().find(|(device, _)| *device == last.device) {
            last.time = last.time.map(|time| time.max(*told));
        }
        self.set_buttons(index, 0, &last, emit);
        self.leave(index, emit);
    }

    fn down(&mut self, primary: bool, sample: &Sample, emit: Emit<'_>) {
        let Some(kind) = contact_kind(sample) else { return };
        let index = match self.hovering(sample).filter(|&index| self.tracked[index].kind == kind) {
            Some(index) => index,
            None => self.enter(kind, Some(sample.pointer), primary, sample, emit),
        };
        let tracked = &mut self.tracked[index];
        tracked.contact = Some(sample.pointer);
        tracked.leaving = None;
        if kind == Kind::Mouse {
            tracked.unnamed = sample.buttons.0 == 0;
        } else {
            tracked.primary = primary;
            emit(tip(tracked, ElementState::Pressed, sample));
        }
        self.set_buttons(index, sample.buttons.0, sample, emit);
    }

    fn up(&mut self, sample: &Sample, now: Instant, emit: Emit<'_>) {
        let Some(index) = self.contact(sample) else { return };
        let kind = self.tracked[index].kind;
        self.tracked[index].last = *sample;
        if sample.canceled {
            self.leave(index, emit);
            return;
        }
        if kind != Kind::Mouse {
            emit(tip(&self.tracked[index], ElementState::Released, sample));
        }
        if matches!(kind, Kind::Finger | Kind::Unknown) {
            self.leave(index, emit);
            return;
        }
        let tracked = &mut self.tracked[index];
        tracked.unnamed = false;
        tracked.contact = None;
        // It hovers again at once. Not over another window, nor a pen that can't.
        tracked.leaving = Some(now + LEAVE_DELAY);
        self.set_buttons(index, sample.buttons.0, sample, emit);
    }

    /// The pointer that is down under the sample's id.
    fn contact(&self, sample: &Sample) -> Option<usize> {
        self.tracked
            .iter()
            .position(|it| it.device == sample.device && it.contact == Some(sample.pointer))
    }

    /// The one pointer of the sample's device that isn't down.
    fn hovering(&self, sample: &Sample) -> Option<usize> {
        self.tracked.iter().position(|it| it.device == sample.device && it.contact.is_none())
    }

    /// The hovering pointer a sample is about, entered now if it hadn't. It stays.
    fn hover(&mut self, sample: &Sample, emit: Emit<'_>) -> Option<usize> {
        let kind = hovering_kind(sample)?;
        match self.hovering(sample).filter(|&index| self.tracked[index].kind == kind) {
            Some(index) => {
                self.tracked[index].leaving = None;
                self.tracked[index].last = *sample;
                Some(index)
            },
            None => Some(self.enter(kind, None, true, sample, emit)),
        }
    }

    fn enter(
        &mut self,
        kind: Kind,
        contact: Option<i32>,
        primary: bool,
        sample: &Sample,
        emit: Emit<'_>,
    ) -> usize {
        // A device hovers one pointer at a time: a pen turned over is an eraser.
        if let Some(index) = self.hovering(sample) {
            self.hover_out(index, emit);
        }
        let entered = Tracked {
            device: sample.device,
            kind,
            contact,
            primary,
            held: 0,
            unnamed: false,
            leaving: None,
            last: *sample,
        };
        emit(WindowEvent::PointerEntered {
            device_id: device_id(sample),
            event_time: sample.time,
            position: sample.position,
            primary,
            kind: source(&entered, sample).into(),
        });
        self.tracked.push(entered);
        self.tracked.len() - 1
    }

    /// Without a release before it, this tells that the system took the pointer away.
    fn leave(&mut self, index: usize, emit: Emit<'_>) {
        let left = self.tracked.remove(index);
        emit(WindowEvent::PointerLeft {
            device_id: device_id(&left.last),
            event_time: left.last.time,
            position: Some(left.last.position),
            primary: left.primary,
            kind: PointerKind::from(source(&left, &left.last)),
        });
    }

    /// Reports every button that `held` changes.
    fn set_buttons(&mut self, index: usize, held: u32, sample: &Sample, emit: Emit<'_>) {
        let tracked = &mut self.tracked[index];
        let held = if tracked.unnamed { held | PRIMARY } else { held };
        let before = std::mem::replace(&mut tracked.held, held);
        tracked.last = *sample;
        let tracked = *tracked;
        let mut report = |bits: u32, source: &dyn Fn() -> ButtonSource| {
            let state = match (before & bits != 0, held & bits != 0) {
                (false, true) => ElementState::Pressed,
                (true, false) => ElementState::Released,
                _ => return,
            };
            emit(button(&tracked, state, source(), sample));
        };
        match tracked.kind {
            Kind::Mouse => {
                for (bits, button) in MOUSE_BUTTONS {
                    report(bits, &|| ButtonSource::Mouse(button));
                }
            },
            Kind::Tool(kind) => {
                for (bits, button) in TOOL_BUTTONS {
                    report(bits, &|| ButtonSource::TabletTool { kind, button, data: data(sample) });
                }
            },
            Kind::Finger | Kind::Unknown => {},
        }
    }
}

/// What comes down. A palm is no pointer.
fn contact_kind(sample: &Sample) -> Option<Kind> {
    match sample.tool {
        // A touchpad clicks as a mouse with a button held. Scrolling and pinching on it is reported
        // as fingers that touch the window under the cursor.
        ToolType::Finger if sample.source == Source::Mouse && sample.buttons.0 != 0 => {
            Some(Kind::Mouse)
        },
        ToolType::Finger => Some(Kind::Finger),
        _ => hovering_kind(sample),
    }
}

/// What moves, scrolls or presses a button without being down.
fn hovering_kind(sample: &Sample) -> Option<Kind> {
    match sample.tool {
        ToolType::Mouse => Some(Kind::Mouse),
        ToolType::Finger if sample.source == Source::Mouse => Some(Kind::Mouse),
        ToolType::Stylus => Some(Kind::Tool(TabletToolKind::Pen)),
        ToolType::Eraser => Some(Kind::Tool(TabletToolKind::Eraser)),
        // A finger hovers for a screen reader, which answers it itself.
        ToolType::Finger | ToolType::Palm => None,
        _ => Some(Kind::Unknown),
    }
}

fn device_id(sample: &Sample) -> Option<DeviceId> {
    Some(DeviceId::from_raw(sample.device as i64))
}

fn moved(tracked: &Tracked, sample: &Sample, history: History<'_>) -> WindowEvent {
    WindowEvent::PointerMoved {
        device_id: device_id(sample),
        event_time: sample.time,
        position: sample.position,
        primary: tracked.primary,
        source: source(tracked, sample),
        history: history
            .filter_map(|past| {
                Some(HistoricalMoveEvent::new(past.time?, past.position, source(tracked, &past)))
            })
            .collect(),
    }
}

/// A finger or a pen's tip that touches the screen or lifts.
fn tip(tracked: &Tracked, state: ElementState, sample: &Sample) -> WindowEvent {
    let source = match source(tracked, sample) {
        PointerSource::Touch { finger_id, force } => ButtonSource::Touch { finger_id, force },
        PointerSource::TabletTool { kind, data } => {
            ButtonSource::TabletTool { kind, button: TabletToolButton::Contact, data }
        },
        _ => ButtonSource::Unknown(0),
    };
    button(tracked, state, source, sample)
}

fn button(
    tracked: &Tracked,
    state: ElementState,
    button: ButtonSource,
    sample: &Sample,
) -> WindowEvent {
    WindowEvent::PointerButton {
        device_id: device_id(sample),
        event_time: sample.time,
        state,
        position: sample.position,
        primary: tracked.primary,
        button,
        is_macos_activation_click: false,
    }
}

fn source(tracked: &Tracked, sample: &Sample) -> PointerSource {
    match tracked.kind {
        Kind::Finger => PointerSource::Touch {
            finger_id: FingerId::from_raw(tracked.contact.unwrap_or(sample.pointer) as usize),
            force: Some(force(sample)),
        },
        Kind::Mouse => PointerSource::Mouse,
        Kind::Tool(kind) => PointerSource::TabletTool { kind, data: data(sample) },
        Kind::Unknown => PointerSource::Unknown,
    }
}

/// Android's pressure is 1 at a normal touch and may go above.
fn force(sample: &Sample) -> Force {
    Force::Normalized(sample.pressure.clamp(0., 1.) as f64)
}

fn data(sample: &Sample) -> TabletToolData {
    TabletToolData {
        force: Some(force(sample)),
        tangential_force: None,
        twist: None,
        tilt: None,
        angle: Some(angle(sample.tilt as f64, sample.orientation as f64)),
    }
}

/// Android's tilt is 0 for an upright pen and π/2 for a flat one. Its orientation is where the tip
/// points, clockwise from the top of the screen. An azimuth is where the other end is, clockwise
/// from the right.
fn angle(tilt: f64, orientation: f64) -> TabletToolAngle {
    let azimuth = if tilt == 0. { 0. } else { (orientation + FRAC_PI_2).rem_euclid(TAU) };
    TabletToolAngle { altitude: (FRAC_PI_2 - tilt).clamp(0., FRAC_PI_2), azimuth }
}
