use blit::{
    LogicalPoint,
    input::{Input, Key, KeyInput, Modifiers, MouseButton, ScrollPhase, TouchPhase},
};
use smithay_client_toolkit::reexports::client::{
    Connection, Proxy, QueueHandle,
    protocol::{wl_keyboard, wl_pointer, wl_surface, wl_touch},
};
use smithay_client_toolkit::seat::{
    keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers},
    pointer::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, PointerEventKind, PointerHandler},
    touch::TouchHandler,
};

use super::{LayerApp, state::Inner};
use crate::core::Core;

fn logical(position: (f64, f64), ui_scale: f32) -> LogicalPoint {
    LogicalPoint {
        x: position.0 as f32 / ui_scale,
        y: position.1 as f32 / ui_scale,
    }
}

fn button(code: u32) -> MouseButton {
    match code {
        BTN_LEFT => MouseButton::Primary,
        BTN_RIGHT => MouseButton::Secondary,
        BTN_MIDDLE => MouseButton::Middle,
        BTN_SIDE => MouseButton::Back,
        BTN_EXTRA => MouseButton::Forward,
        other => MouseButton::Other(u16::try_from(other).unwrap_or(u16::MAX)),
    }
}

fn scroll_phase(stop: bool, active: &mut bool) -> ScrollPhase {
    if stop {
        *active = false;
        ScrollPhase::Ended
    } else if *active {
        ScrollPhase::Moved
    } else {
        *active = true;
        ScrollPhase::Started
    }
}

fn key(keysym: Keysym) -> Option<Key> {
    match keysym {
        Keysym::space => Some(Key::Character(' ')),
        Keysym::BackSpace => Some(Key::Backspace),
        Keysym::Delete => Some(Key::Delete),
        Keysym::Left => Some(Key::ArrowLeft),
        Keysym::Right => Some(Key::ArrowRight),
        Keysym::Up => Some(Key::ArrowUp),
        Keysym::Down => Some(Key::ArrowDown),
        Keysym::Return | Keysym::KP_Enter => Some(Key::Enter),
        Keysym::Tab | Keysym::ISO_Left_Tab => Some(Key::Tab),
        Keysym::Escape => Some(Key::Escape),
        Keysym::Home => Some(Key::Home),
        Keysym::End => Some(Key::End),
        Keysym::Page_Up => Some(Key::PageUp),
        Keysym::Page_Down => Some(Key::PageDown),
        Keysym::Insert => Some(Key::Insert),
        _ if (Keysym::F1.raw()..=Keysym::F12.raw()).contains(&keysym.raw()) => {
            Some(Key::Function((keysym.raw() - Keysym::F1.raw() + 1) as u8))
        }
        _ => keysym.key_char().map(Key::Character),
    }
}

impl<A: LayerApp> Inner<A> {
    fn focused_slot(&self, keyboard: &wl_keyboard::WlKeyboard) -> Option<usize> {
        self.keyboard_slots.get(&keyboard.id()).copied().flatten()
    }

    pub(super) fn key_input(
        &mut self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: &KeyEvent,
        repeat: bool,
        pressed: bool,
    ) {
        let Some(slot) = self.focused_slot(keyboard) else {
            return;
        };
        let Some(core) = self.windows[slot].as_mut().and_then(|window| window.core.as_mut()) else {
            return;
        };
        let modifiers = core.modifiers();
        let mapped = key(event.keysym);
        if let Some(mapped) = mapped {
            core.handle_scale_shortcut(&mapped, modifiers, pressed);
            core.push_input(Input::Key(KeyInput {
                key: mapped,
                modifiers,
                pressed,
                repeat,
            }));
        }
        if pressed
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.super_key()
            && let Some(text) = &event.utf8
            && !text.chars().any(char::is_control)
        {
            core.push_text(text);
        }
        core.request_redraw();
    }

    fn move_touch(&mut self, id: i32, position: (f64, f64), phase: TouchPhase) {
        self.touch_positions.insert(id, position);
        let Some(slot) = self.touch_slots.get(&id).copied() else {
            return;
        };
        let Some(window) = self.windows[slot].as_mut() else {
            return;
        };
        let ui_scale = window.core.as_ref().map_or(1.0, Core::ui_scale);
        if let Some(core) = &mut window.core {
            core.push_input(Input::Touch {
                id: id as u64,
                position: logical(position, ui_scale),
                phase,
            });
            core.request_redraw();
        }
    }
}

impl<A: LayerApp> KeyboardHandler for Inner<A> {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        let slot = self.surface_slots.get(&surface.id()).copied();
        self.keyboard_slots.insert(keyboard.id(), slot);
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        let previous = self.keyboard_slots.insert(keyboard.id(), None).flatten();
        if let Some(slot) = previous
            && let Some(core) = self.windows[slot].as_mut().and_then(|window| window.core.as_mut())
        {
            core.cancel_inputs();
            core.request_redraw();
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_input(keyboard, &event, false, true);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_input(keyboard, &event, true, true);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_input(keyboard, &event, false, false);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _: u32,
    ) {
        let Some(slot) = self.focused_slot(keyboard) else {
            return;
        };
        if let Some(core) = self.windows[slot].as_mut().and_then(|window| window.core.as_mut()) {
            core.set_modifiers(Modifiers::new(
                modifiers.shift,
                modifiers.ctrl,
                modifiers.alt,
                modifiers.logo,
            ));
        }
    }
}

impl<A: LayerApp> PointerHandler for Inner<A> {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[smithay_client_toolkit::seat::pointer::PointerEvent],
    ) {
        for event in events {
            let Some(slot) = self.surface_slots.get(&event.surface.id()).copied() else {
                continue;
            };
            let Some(window) = self.windows[slot].as_mut() else {
                continue;
            };
            let ui_scale = window.core.as_ref().map_or(1.0, Core::ui_scale);
            let position = logical(event.position, ui_scale);
            self.pointer_position = Some(event.position);
            match &event.kind {
                PointerEventKind::Enter { .. } => {
                    self.pointer_slot = Some(slot);
                    if let Some(pointer) = &self.pointer {
                        let _ = pointer.set_cursor(conn, smithay_client_toolkit::seat::pointer::CursorIcon::Default);
                    }
                    if let Some(core) = &mut window.core {
                        core.push_input(Input::MouseMove {
                            position,
                            modifiers: core.modifiers(),
                        });
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if let Some(core) = &mut window.core {
                        core.push_input(Input::MouseMove {
                            position,
                            modifiers: core.modifiers(),
                        });
                    }
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_position = None;
                    if self.pointer_slot == Some(slot) {
                        self.pointer_slot = None;
                    }
                    window.axis_active = false;
                    if let Some(core) = &mut window.core {
                        core.push_input(Input::MouseLeave);
                    }
                }
                PointerEventKind::Press { button: code, .. } => {
                    if let Some(core) = &mut window.core {
                        core.push_input(Input::MouseDown {
                            position,
                            button: button(*code),
                            modifiers: core.modifiers(),
                        });
                    }
                }
                PointerEventKind::Release { button: code, .. } => {
                    if let Some(core) = &mut window.core {
                        core.push_input(Input::MouseUp {
                            position,
                            button: button(*code),
                            modifiers: core.modifiers(),
                            leave: false,
                        });
                    }
                }
                PointerEventKind::Axis {
                    horizontal, vertical, ..
                } => {
                    // winit negates the wayland axis and blit negates winit's delta, so the
                    // resulting sign is the wayland one: positive is down and right
                    let steps = |axis: &smithay_client_toolkit::seat::pointer::AxisScroll| {
                        if axis.value120 != 0 {
                            axis.value120 as f32 / 120.0 * 40.0
                        } else if axis.discrete != 0 {
                            axis.discrete as f32 * 40.0
                        } else {
                            axis.absolute as f32 / ui_scale
                        }
                    };
                    let continuous = horizontal.value120 == 0
                        && horizontal.discrete == 0
                        && vertical.value120 == 0
                        && vertical.discrete == 0;
                    let phase = scroll_phase(horizontal.stop || vertical.stop, &mut window.axis_active);
                    if let Some(core) = &mut window.core {
                        core.push_input(Input::Scroll {
                            position,
                            delta: LogicalPoint::new(steps(horizontal), steps(vertical)),
                            modifiers: core.modifiers(),
                            continuous,
                            phase,
                        });
                    }
                }
            }
            if let Some(core) = &mut window.core {
                core.request_redraw();
            }
        }
    }
}

impl<A: LayerApp> TouchHandler for Inner<A> {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        surface: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(slot) = self.surface_slots.get(&surface.id()).copied() else {
            return;
        };
        self.touch_slots.insert(id, slot);
        self.move_touch(id, position, TouchPhase::Down);
    }

    fn up(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32, id: i32) {
        let position = self.touch_positions.get(&id).copied().unwrap_or_default();
        self.move_touch(id, position, TouchPhase::Up);
        self.touch_slots.remove(&id);
        self.touch_positions.remove(&id);
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        self.move_touch(id, position, TouchPhase::Move);
    }

    fn shape(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64, _: f64) {}

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64) {}

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        for slot in self.touch_slots.values().copied() {
            if let Some(core) = self.windows[slot].as_mut().and_then(|window| window.core.as_mut()) {
                core.cancel_inputs();
                core.request_redraw();
            }
        }
        self.touch_slots.clear();
        self.touch_positions.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::scroll_phase;
    use blit::input::ScrollPhase;

    #[test]
    fn scroll_phase_starts_moves_and_ends() {
        let mut active = false;
        assert_eq!(scroll_phase(false, &mut active), ScrollPhase::Started);
        assert_eq!(scroll_phase(false, &mut active), ScrollPhase::Moved);
        assert_eq!(scroll_phase(true, &mut active), ScrollPhase::Ended);
        assert_eq!(scroll_phase(false, &mut active), ScrollPhase::Started);
    }

    #[test]
    fn stop_without_a_start_does_not_activate() {
        let mut active = false;
        assert_eq!(scroll_phase(true, &mut active), ScrollPhase::Ended);
        assert!(!active);
    }
}
