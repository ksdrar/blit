use blit::{
    ContactId, ContactSource, Context, InteractCx, Phase,
    input::{CursorIcon, MouseButton},
};

blit::builder! {
    /// clicks and press feedback
    #[derive(Clone, Copy, Debug)]
    pub struct Interact {
        new(),
        /// pointer cursor requested while hovered or holding a mouse press
        ///
        /// None emits no request, so a hovered ancestor can still request its own cursor;
        /// use `Some(CursorIcon::Default)` to force the default arrow
        #[into]
        cursor: Option<CursorIcon> = Some(CursorIcon::Pointer),
    }
}

/// the response of [`Interact`]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Response {
    pub active: bool,
    pub activated: bool,
    pub deactivated: bool,
    pub hovered: bool,
    pub clicked: bool,
    /// the contact for the active press or completed click
    pub contact: Option<ContactId>,
}

impl<C: Context> blit::Interact<C> for Interact {
    /// the press in progress
    type State = Option<ContactId>;
    type Response = Response;

    fn update(&self, press: &mut Option<ContactId>, cx: &mut InteractCx<'_, C::Scalar>) -> Self::Response {
        let was_active = press.is_some();
        let mut active = false;
        let mut clicked = false;
        let mut contact_id = None;
        let mut mouse_active = false;
        // claims last one update, so keep claiming while no capture takes it
        if let Some(id) = *press
            && let Some(contact) = cx.contacts().find(|contact| contact.id == id)
            && cx.claim(contact.id)
        {
            active = !matches!(contact.phase, Phase::Ended | Phase::Cancelled);
            clicked = contact.phase == Phase::Ended && contact.over;
            mouse_active = active && matches!(contact.source, ContactSource::Mouse(_));
            if active || clicked {
                contact_id = Some(contact.id);
            }
        }
        // one press at a time, deeper widgets claimed theirs first
        if !active {
            *press = None;
            if let Some(contact) = cx.contacts().find(|contact| {
                contact.phase == Phase::Started
                    && matches!(
                        contact.source,
                        ContactSource::Touch(_) | ContactSource::Mouse(MouseButton::Primary)
                    )
            }) && cx.claim(contact.id)
            {
                *press = Some(contact.id);
                active = true;
                mouse_active = matches!(contact.source, ContactSource::Mouse(_));
                contact_id = Some(contact.id);
            }
        }
        // a captured mouse press keeps its cursor even when the pointer leaves
        if let Some(cursor) = self.cursor
            && (cx.hovered() || mouse_active)
        {
            cx.cursor(cursor);
        }
        Response {
            active,
            activated: active && !was_active,
            deactivated: was_active && !active,
            hovered: cx.hovered(),
            clicked,
            contact: contact_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use blit::{
        Rect, Tree, Ui,
        input::{
            CursorIcon, Input,
            TouchPhase::{Down, Move},
        },
    };

    use crate::{
        interact,
        layout::rect,
        test::{TestContext, pointer, step},
    };

    #[test]
    fn hover_requests_pointer_cursor() {
        let mut tree = crate::test::tree();
        let mut press = |input| {
            step(&mut tree, input, |ui: Ui<'_, TestContext>| {
                let mut root = ui.layout(rect::new());
                root.child()
                    .item(Rect::new(0.0, 0.0, 50.0, 50.0))
                    .ui()
                    .interact(interact::press())
            });
            tree.cursor()
        };
        assert_eq!(press(Input::None), CursorIcon::Default);
        assert_eq!(press(pointer(None, Move, 10.0, 10.0)), CursorIcon::Pointer);
        assert_eq!(press(pointer(None, Move, 60.0, 60.0)), CursorIcon::Default);
        // a captured mouse press keeps the pointer while dragging outside
        assert_eq!(press(pointer(None, Down, 10.0, 10.0)), CursorIcon::Pointer);
        assert_eq!(press(pointer(None, Move, 60.0, 60.0)), CursorIcon::Pointer);
    }

    #[test]
    fn opts_out_without_blocking_an_ancestor() {
        let mut tree = crate::test::tree();
        let build = |ui: Ui<'_, TestContext>| {
            let mut root = ui.layout(rect::new());
            let mut parent = root.child().item(Rect::new(0.0, 0.0, 100.0, 100.0)).ui();
            parent.interact(interact::press());
            parent
                .layout(rect::new())
                .child()
                .item(Rect::new(0.0, 0.0, 50.0, 50.0))
                .ui()
                .interact(interact::press().cursor(None));
        };
        step(&mut tree, Input::None, build);
        step(&mut tree, pointer(None, Move, 10.0, 10.0), build);
        // None emits no request, so the hovered parent's pointer still applies
        assert_eq!(tree.cursor(), CursorIcon::Pointer);
    }

    #[test]
    fn cursor_requests_follow_the_builder() {
        let mut tree = crate::test::tree();
        // interactions run with the previous build's config, so each config gets a second frame
        let cursor = |tree: &mut Tree<TestContext>, interaction| {
            for input in [pointer(None, Move, 10.0, 10.0), Input::None] {
                step(tree, input, move |ui: Ui<'_, TestContext>| {
                    let mut root = ui.layout(rect::new());
                    root.child()
                        .item(Rect::new(0.0, 0.0, 50.0, 50.0))
                        .ui()
                        .interact(interaction)
                });
            }
            tree.cursor()
        };
        // opted out, explicit override, and the default
        assert_eq!(cursor(&mut tree, interact::press().cursor(None)), CursorIcon::Default);
        assert_eq!(
            cursor(&mut tree, interact::press().cursor(CursorIcon::Text)),
            CursorIcon::Text
        );
        assert_eq!(cursor(&mut tree, interact::press()), CursorIcon::Pointer);
    }
}
