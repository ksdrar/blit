use alloc::string::String;

pub use cursor_icon::CursorIcon;

use crate::Point;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Input<T> {
    #[default]
    None,
    MouseDown {
        position: Point<T>,
        button: MouseButton,
        modifiers: Modifiers,
    },
    MouseUp {
        position: Point<T>,
        button: MouseButton,
        modifiers: Modifiers,
        leave: bool,
    },
    MouseMove {
        position: Point<T>,
        modifiers: Modifiers,
    },
    MouseLeave,
    Touch {
        id: u64,
        position: Point<T>,
        phase: TouchPhase,
    },
    /// cancels all mouse and touch sequences and clears the stored modifier state
    ///
    /// backends emit this on focus loss or occlusion instead of ModifiersChanged(NONE);
    /// apps tracking modifier-driven state should treat Cancel as clearing modifiers
    Cancel,
    Scroll {
        position: Point<T>,
        delta: Point<f32>,
        modifiers: Modifiers,
        continuous: bool,
        phase: ScrollPhase,
    },
    Text(String),
    Paste(String),
    Key(KeyInput),
    /// the effective keyboard modifier set changed
    ///
    /// emitted once per actual change through normal input frames; modifier-only keys do
    /// not emit Key or Text. this event is observable through Ui::input/InteractCx::input
    /// and is not forwarded or claimable through KeyboardEvent. KeyInput::modifiers still
    /// reports the current modifier set at key-event time
    ModifiersChanged(Modifiers),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    /// aborts this contact and any gesture that depends on it
    Cancel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollPhase {
    Started,
    #[default]
    Moved,
    Ended,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyInput {
    pub key: Key,
    pub modifiers: Modifiers,
    pub pressed: bool,
    pub repeat: bool,
}

impl KeyInput {
    pub const fn new(key: Key) -> Self {
        Self {
            key,
            modifiers: Modifiers::NONE,
            pressed: true,
            repeat: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Character(char),
    Backspace,
    Delete,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Enter,
    Tab,
    Escape,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Function(u8),
}

crate::flags! {
    pub Modifiers(u8) {
        SHIFT = 1 << 0,
        CONTROL = 1 << 1,
        ALT = 1 << 2,
        SUPER = 1 << 3,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseButton {
    #[default]
    Primary,
    Secondary,
    Middle,
    Back,
    Forward,
    Other(u16),
}
