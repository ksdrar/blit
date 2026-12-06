use smithay_client_toolkit::{
    shell::WaylandSurface,
    shell::wlr_layer::{Anchor as SctkAnchor, KeyboardInteractivity as SctkKeyboard, Layer as SctkLayer, LayerSurface},
};

use crate::RunError;

use super::{Anchor, KeyboardInteractivity, Layer, Margin, size_error};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Request {
    SetSize(u32, u32),
    SetAnchor(Anchor),
    SetMargin(Margin),
    SetExclusiveZone(i32),
    SetLayer(Layer),
    SetKeyboardInteractivity(KeyboardInteractivity),
}

impl Request {
    fn apply(
        self,
        layer: &LayerSurface,
        anchor: &mut Anchor,
        requested: &mut (u32, u32),
        output: Option<&str>,
    ) -> Result<(), RunError> {
        match self {
            Self::SetSize(width, height) => {
                if let Some(message) = size_error((width, height), *anchor, output) {
                    return Err(RunError::InvalidLayerConfig(message));
                }
                layer.set_size(width, height);
                *requested = (width, height);
            }
            Self::SetAnchor(next) => {
                if let Some(message) = size_error(*requested, next, output) {
                    return Err(RunError::InvalidLayerConfig(message));
                }
                *anchor = next;
                layer.set_anchor(SctkAnchor::from_bits_truncate(next.bits()));
            }
            Self::SetMargin(margin) => layer.set_margin(margin.top, margin.right, margin.bottom, margin.left),
            Self::SetExclusiveZone(zone) => layer.set_exclusive_zone(zone),
            Self::SetLayer(layer_kind) => layer.set_layer(match layer_kind {
                Layer::Background => SctkLayer::Background,
                Layer::Bottom => SctkLayer::Bottom,
                Layer::Top => SctkLayer::Top,
                Layer::Overlay => SctkLayer::Overlay,
            }),
            Self::SetKeyboardInteractivity(keyboard) => layer.set_keyboard_interactivity(match keyboard {
                KeyboardInteractivity::None => SctkKeyboard::None,
                KeyboardInteractivity::OnDemand => SctkKeyboard::OnDemand,
                KeyboardInteractivity::Exclusive => SctkKeyboard::Exclusive,
            }),
        }
        Ok(())
    }
}

/// queues runtime changes to a layer surface
///
/// requests are applied by the driver on its next iteration
#[derive(Default)]
pub struct LayerControl {
    requests: Vec<Request>,
}

impl LayerControl {
    pub fn set_size(&mut self, width: u32, height: u32) {
        self.requests.push(Request::SetSize(width, height));
    }

    pub fn set_anchor(&mut self, anchor: Anchor) {
        self.requests.push(Request::SetAnchor(anchor));
    }

    pub fn set_margin(&mut self, margin: Margin) {
        self.requests.push(Request::SetMargin(margin));
    }

    pub fn set_exclusive_zone(&mut self, zone: i32) {
        self.requests.push(Request::SetExclusiveZone(zone));
    }

    pub fn set_layer(&mut self, layer: Layer) {
        self.requests.push(Request::SetLayer(layer));
    }

    pub fn set_keyboard_interactivity(&mut self, keyboard: KeyboardInteractivity) {
        self.requests.push(Request::SetKeyboardInteractivity(keyboard));
    }

    pub(super) fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }
}

/// applies queued requests and commits the surface once
pub(crate) fn drain(
    control: Option<&mut LayerControl>,
    layer: &LayerSurface,
    anchor: &mut Anchor,
    requested: &mut (u32, u32),
    output: Option<&str>,
) -> Result<(), RunError> {
    let Some(control) = control else {
        return Ok(());
    };
    let requests = control.take_requests();
    if requests.is_empty() {
        return Ok(());
    }
    for request in requests {
        request.apply(layer, anchor, requested, output)?;
    }
    layer.commit();
    Ok(())
}
