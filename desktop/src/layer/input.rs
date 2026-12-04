use blit::{
    LogicalPoint,
    input::{Input, Key, KeyInput, Modifiers, MouseButton, ScrollPhase, TouchPhase},
};
use smithay_client_toolkit::reexports::client::{
    Connection, QueueHandle,
    protocol::{wl_keyboard, wl_pointer, wl_surface, wl_touch},
};
use smithay_client_toolkit::{
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers},
        pointer::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, PointerEventKind, PointerHandler},
        touch::TouchHandler,
    },
    shell::WaylandSurface,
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
    pub(super) fn key_input(&mut self, event: &KeyEvent, repeat: bool, pressed: bool) {
        if !self.keyboard_focus {
            return;
        }
        let Some(core) = &mut self.core else {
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
        self.touch_position = Some(position);
        let ui_scale = self.core.as_ref().map_or(1.0, Core::ui_scale);
        if let Some(core) = &mut self.core {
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
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.keyboard_focus = surface == self.layer.wl_surface();
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.keyboard_focus = false;
        if let Some(core) = &mut self.core {
            core.cancel_inputs();
            core.request_redraw();
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_input(&event, false, true);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_input(&event, true, true);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_input(&event, false, false);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _: u32,
    ) {
        if let Some(core) = &mut self.core {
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
        let started_axis = !self.axis_active;
        let ui_scale = self.core.as_ref().map_or(1.0, Core::ui_scale);
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            let position = logical(event.position, ui_scale);
            self.pointer_position = Some(event.position);
            match &event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(pointer) = &self.pointer {
                        let _ = pointer.set_cursor(conn, smithay_client_toolkit::seat::pointer::CursorIcon::Default);
                    }
                    if let Some(core) = &mut self.core {
                        core.push_input(Input::MouseMove {
                            position,
                            modifiers: core.modifiers(),
                        });
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if let Some(core) = &mut self.core {
                        core.push_input(Input::MouseMove {
                            position,
                            modifiers: core.modifiers(),
                        });
                    }
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_position = None;
                    self.axis_active = false;
                    if let Some(core) = &mut self.core {
                        core.push_input(Input::MouseLeave);
                    }
                }
                PointerEventKind::Press { button: code, .. } => {
                    if let Some(core) = &mut self.core {
                        core.push_input(Input::MouseDown {
                            position,
                            button: button(*code),
                            modifiers: core.modifiers(),
                        });
                    }
                }
                PointerEventKind::Release { button: code, .. } => {
                    if let Some(core) = &mut self.core {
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
                    let phase = if horizontal.stop || vertical.stop {
                        self.axis_active = false;
                        ScrollPhase::Ended
                    } else if started_axis {
                        self.axis_active = true;
                        ScrollPhase::Started
                    } else {
                        ScrollPhase::Moved
                    };
                    if let Some(core) = &mut self.core {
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
            if let Some(core) = &mut self.core {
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
        if &surface != self.layer.wl_surface() {
            return;
        }
        self.move_touch(id, position, TouchPhase::Down);
    }

    fn up(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32, id: i32) {
        let position = self.touch_position.unwrap_or_default();
        self.move_touch(id, position, TouchPhase::Up);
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
        if let Some(core) = &mut self.core {
            core.cancel_inputs();
            core.request_redraw();
        }
    }
}
