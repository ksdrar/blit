use blit::{
    Axis, CaptureCx, ContactId, ContactSource, Context, InteractCx, Phase, Point, Scalar, builder, input::CursorIcon,
};

use super::Trigger;

builder! {
    /// follows one contact once it moves past its slop
    ///
    /// with an `axis`, starts only when movement is mostly along it
    #[derive(Clone, Copy, Debug)]
    pub struct Interact {
        new(),
        #[into]
        axis: Option<Axis> = None,
        trigger: Trigger = Trigger::PRIMARY,
        /// pointer cursor requested while hovered over the widget
        ///
        /// None emits no request, so a hovered ancestor can still request its own cursor;
        /// use `Some(CursorIcon::Default)` to force the default arrow
        #[into]
        cursor: Option<CursorIcon> = Some(CursorIcon::Grab),
        /// pointer cursor requested while a mouse button is held or dragging
        ///
        /// None emits no request for the held gesture
        #[into]
        active_cursor: Option<CursorIcon> = Some(CursorIcon::Grabbing),
        /// starts the drag as the press lands, without waiting for movement or letting the widgets inside see it
        on_press: bool = false,
    }
}

/// the response of [`Interact`]
///
/// `activated` implies `active` unless `deactivated`, and `released` implies `deactivated`
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Response<T> {
    /// a contact is being dragged
    pub active: bool,
    pub activated: bool,
    pub deactivated: bool,
    /// the drag ended by letting go rather than by cancellation or its widget disappearing
    pub released: bool,
    pub position: Point<T>,
    /// movement since the previous update, or since the press when activated
    pub delta: Point<T>,
    /// the contact for the active or released drag
    pub contact: Option<ContactId>,
}

impl<C: Context> blit::Interact<C> for Interact {
    /// whether a drag was active on the previous update
    type State = bool;
    type Response = Response<C::Scalar>;

    fn capture(&self, active: &mut bool, cx: &mut CaptureCx<'_, C::Scalar>) {
        if *active || cx.contacts().any(|contact| contact.owned) {
            return;
        }
        let slop = cx.slop();
        for contact in cx.contacts() {
            if !self.trigger.matches(contact.source) {
                continue;
            }
            let slop = match contact.source {
                ContactSource::Touch(_) => slop.touch,
                ContactSource::Mouse(_) => slop.mouse,
            }
            .to_f32();
            let x = (contact.position.x - contact.origin.x).to_f32();
            let y = (contact.position.y - contact.origin.y).to_f32();
            let distance = x * x + y * y;
            let moved = if x.abs() > y.abs() {
                Axis::Horizontal
            } else {
                Axis::Vertical
            };
            // capture the first contact as it lands or past its slop along the axis if there is one
            let starts = match contact.phase {
                Phase::Started => self.on_press,
                Phase::Changed | Phase::Ended => {
                    distance != 0.0 && distance >= slop * slop && self.axis.is_none_or(|axis| axis == moved)
                }
                Phase::Held | Phase::Cancelled => false,
            };
            if starts {
                cx.capture(contact.id);
                break;
            }
        }
    }

    fn update(&self, active: &mut bool, cx: &mut InteractCx<'_, C::Scalar>) -> Self::Response {
        let was_active = *active;
        let Some(contact) = cx.contacts().find(|contact| contact.owned) else {
            *active = false;
            let mouse_holding = self.mouse_holding(cx);
            self.request_cursor(cx, mouse_holding);
            // a contact this widget lost ends the drag without a release
            return Response {
                deactivated: was_active,
                ..Response::default()
            };
        };
        // a release past the threshold starts and ends in one update
        *active = !matches!(contact.phase, Phase::Ended | Phase::Cancelled);
        let released = contact.phase == Phase::Ended;
        let mouse_holding = matches!(contact.source, ContactSource::Mouse(_))
            && !matches!(contact.phase, Phase::Ended | Phase::Cancelled);
        self.request_cursor(cx, mouse_holding);
        Response {
            active: *active,
            activated: !was_active,
            deactivated: !*active,
            released,
            position: contact.position,
            delta: if was_active {
                contact.delta
            } else {
                Point::new(
                    contact.position.x - contact.origin.x,
                    contact.position.y - contact.origin.y,
                )
            },
            contact: (*active || released).then_some(contact.id),
        }
    }
}

impl Interact {
    fn accepts_mouse(&self) -> bool {
        self.trigger
            .intersects(Trigger::LEFT | Trigger::RIGHT | Trigger::MIDDLE)
    }

    fn mouse_holding<T: Scalar>(&self, cx: &InteractCx<'_, T>) -> bool {
        self.accepts_mouse()
            && cx.contacts().any(|contact| {
                matches!(contact.source, ContactSource::Mouse(_))
                    && !matches!(contact.phase, Phase::Ended | Phase::Cancelled)
            })
    }

    fn request_cursor<T: Scalar>(&self, cx: &mut InteractCx<'_, T>, mouse_holding: bool) {
        let cursor = if mouse_holding {
            self.active_cursor
        } else if cx.hovered() && self.accepts_mouse() {
            self.cursor
        } else {
            None
        };
        if let Some(cursor) = cursor {
            cx.cursor(cursor);
        }
    }
}

#[cfg(test)]
mod tests {
    use blit::{
        Rect, Ui,
        input::{
            CursorIcon, Input,
            TouchPhase::{Down, Move, Up},
        },
    };

    use crate::{
        interact,
        layout::rect,
        test::{TestContext, pointer, step},
    };

    #[test]
    fn drag_requests_grab_and_grabbing_cursors() {
        let mut tree = crate::test::tree();
        let mut next = |input| {
            step(&mut tree, input, |ui: Ui<'_, TestContext>| {
                let mut root = ui.layout(rect::new());
                root.child()
                    .item(Rect::new(0.0, 0.0, 50.0, 50.0))
                    .ui()
                    .interact(interact::drag());
            });
            tree.cursor()
        };
        assert_eq!(next(Input::None), CursorIcon::Default);
        assert_eq!(next(pointer(None, Move, 10.0, 10.0)), CursorIcon::Grab);
        assert_eq!(next(pointer(None, Move, 60.0, 60.0)), CursorIcon::Default);
        assert_eq!(next(pointer(None, Down, 10.0, 10.0)), CursorIcon::Grabbing);
        assert_eq!(next(pointer(None, Move, 10.0, 10.0)), CursorIcon::Grabbing);
        assert_eq!(next(pointer(None, Move, 30.0, 10.0)), CursorIcon::Grabbing);
        // a captured mouse drag keeps its cursor even when the pointer leaves
        assert_eq!(next(pointer(None, Move, 60.0, 60.0)), CursorIcon::Grabbing);
        assert_eq!(next(pointer(None, Up, 60.0, 60.0)), CursorIcon::Default);
        // releasing inside returns to the hover cursor
        assert_eq!(next(pointer(None, Move, 10.0, 10.0)), CursorIcon::Grab);
        assert_eq!(next(pointer(None, Down, 10.0, 10.0)), CursorIcon::Grabbing);
        assert_eq!(next(pointer(None, Up, 10.0, 10.0)), CursorIcon::Grab);
    }

    #[test]
    fn drag_cursor_can_be_disabled_or_touch_only() {
        let mut tree = crate::test::tree();
        let mut next = |input| {
            step(&mut tree, input, |ui: Ui<'_, TestContext>| {
                let mut root = ui.layout(rect::new());
                root.child()
                    .item(Rect::new(0.0, 0.0, 50.0, 50.0))
                    .ui()
                    .interact(interact::drag().cursor(None).active_cursor(None));
            });
            tree.cursor()
        };
        assert_eq!(next(Input::None), CursorIcon::Default);
        assert_eq!(next(pointer(None, Move, 10.0, 10.0)), CursorIcon::Default);

        let mut tree = crate::test::tree();
        let mut next = |input| {
            step(&mut tree, input, |ui: Ui<'_, TestContext>| {
                let mut root = ui.layout(rect::new());
                root.child()
                    .item(Rect::new(0.0, 0.0, 50.0, 50.0))
                    .ui()
                    .interact(interact::drag().trigger(interact::Trigger::TOUCH));
            });
            tree.cursor()
        };
        assert_eq!(next(Input::None), CursorIcon::Default);
        assert_eq!(next(pointer(None, Move, 10.0, 10.0)), CursorIcon::Default);
    }
}
