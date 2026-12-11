use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor as SctkAnchor, KeyboardInteractivity as SctkKeyboard, Layer as SctkLayer, LayerSurface},
    },
};

use super::{
    Anchor, InputRegion, KeyboardInteractivity, Layer, LayerOutput, LayerSettings, LayerSettingsOverrides, Margin,
    validate_size,
};

pub(super) fn sctk_layer(layer: Layer) -> SctkLayer {
    match layer {
        Layer::Background => SctkLayer::Background,
        Layer::Bottom => SctkLayer::Bottom,
        Layer::Top => SctkLayer::Top,
        Layer::Overlay => SctkLayer::Overlay,
    }
}

fn sctk_keyboard(keyboard: KeyboardInteractivity) -> SctkKeyboard {
    match keyboard {
        KeyboardInteractivity::None => SctkKeyboard::None,
        KeyboardInteractivity::OnDemand => SctkKeyboard::OnDemand,
        KeyboardInteractivity::Exclusive => SctkKeyboard::Exclusive,
    }
}

/// sends an input region to a layer surface; it takes effect on the surface's next commit
pub(crate) fn apply_input_region(compositor: &CompositorState, layer: &LayerSurface, region: &InputRegion) {
    // None for the whole surface (a null region)
    let rects = match region {
        InputRegion::All => None,
        InputRegion::Empty => Some(Vec::new()),
        InputRegion::Rects(rects) => Some(
            rects
                .iter()
                .filter(|rect| rect.width > 0 && rect.height > 0)
                .copied()
                .collect(),
        ),
    };
    let Some(rects) = rects else {
        layer.set_input_region(None);
        return;
    };
    let region = Region::new(compositor).expect("failed to create a wl_region for the layer input region");
    for rect in rects {
        region.add(rect.x, rect.y, rect.width, rect.height);
    }
    layer.set_input_region(Some(region.wl_region()));
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Debug)]
pub(crate) enum Request {
    SetSize(u32, u32),
    SetAnchor(Anchor),
    SetMargin(Margin),
    SetExclusiveZone(i32),
    SetLayer(Layer),
    SetKeyboardInteractivity(KeyboardInteractivity),
    SetInputRegion(InputRegion),
}

impl Request {
    /// applies the request to the given state, validating size/anchor pairs, and to the
    /// layer surface when it is live; returns whether the state changed. drain applies each
    /// request to both the runtime state (storage) and the effective state (live), so a
    /// runtime request wins over output overrides until the next output refresh recomputes
    /// the effective state from runtime plus overrides
    fn apply(
        &self,
        state: &mut SurfaceState,
        live: Option<(&LayerSurface, &CompositorState)>,
        output: Option<&str>,
    ) -> bool {
        fn set<T: PartialEq>(slot: &mut T, value: T) -> bool {
            if *slot == value {
                false
            } else {
                *slot = value;
                true
            }
        }
        match self {
            Self::SetSize(width, height) => {
                validate_size((*width, *height), state.anchor, output);
                let changed = set(&mut state.requested, (*width, *height));
                if changed && let Some((layer, _)) = live {
                    layer.set_size(*width, *height);
                }
                changed
            }
            Self::SetAnchor(anchor) => {
                validate_size(state.requested, *anchor, output);
                let changed = set(&mut state.anchor, *anchor);
                if changed && let Some((layer, _)) = live {
                    layer.set_anchor(SctkAnchor::from_bits_truncate(anchor.bits()));
                }
                changed
            }
            Self::SetMargin(margin) => {
                let changed = set(&mut state.margin, *margin);
                if changed && let Some((layer, _)) = live {
                    layer.set_margin(margin.top, margin.right, margin.bottom, margin.left);
                }
                changed
            }
            Self::SetExclusiveZone(zone) => {
                let changed = set(&mut state.exclusive_zone, *zone);
                if changed && let Some((layer, _)) = live {
                    layer.set_exclusive_zone(*zone);
                }
                changed
            }
            Self::SetLayer(layer_kind) => {
                let changed = set(&mut state.layer, *layer_kind);
                if changed && let Some((layer, _)) = live {
                    layer.set_layer(sctk_layer(*layer_kind));
                }
                changed
            }
            Self::SetKeyboardInteractivity(keyboard) => {
                let changed = set(&mut state.keyboard, *keyboard);
                if changed && let Some((layer, _)) = live {
                    layer.set_keyboard_interactivity(sctk_keyboard(*keyboard));
                }
                changed
            }
            Self::SetInputRegion(region) => {
                let changed = set(&mut state.input_region, region.clone());
                if changed && let Some((layer, compositor)) = live {
                    apply_input_region(compositor, layer, region);
                }
                changed
            }
        }
    }
}

pub(crate) type ShowWith = Box<dyn FnOnce(&LayerOutput) -> LayerSettingsOverrides>;

/// a pending visibility change
pub(crate) enum Visibility {
    Hide,
    Show(Option<ShowWith>),
}

/// the mutable layer settings owned by a window
///
/// the layer surface may be detached while a window is hidden, so this is the source of truth
/// and is re-applied whenever a surface is created again.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SurfaceState {
    pub anchor: Anchor,
    pub requested: (u32, u32),
    pub margin: Margin,
    pub exclusive_zone: i32,
    pub layer: Layer,
    pub keyboard: KeyboardInteractivity,
    pub input_region: InputRegion,
    pub visible: bool,
}

impl SurfaceState {
    pub(crate) fn new(settings: &LayerSettings) -> Self {
        Self {
            anchor: settings.anchor,
            requested: settings.size,
            margin: settings.margin,
            exclusive_zone: settings.exclusive_zone,
            layer: settings.layer,
            keyboard: settings.keyboard,
            input_region: settings.input_region.clone(),
            visible: true,
        }
    }

    /// the 1x1 top-left surface a `Default` layer starts with until its output is known
    pub(crate) fn placeholder() -> Self {
        Self {
            anchor: Anchor::TOP | Anchor::LEFT,
            requested: (1, 1),
            margin: Margin::default(),
            exclusive_zone: 0,
            layer: Layer::Background,
            keyboard: KeyboardInteractivity::None,
            // not clickable while the surface is only waiting for its output
            input_region: InputRegion::Empty,
            visible: true,
        }
    }

    /// applies an output's settings over this state, validating the result for the output
    pub(crate) fn with_output_settings(mut self, settings: LayerSettingsOverrides, output: Option<&str>) -> Self {
        if let Some(size) = settings.size {
            self.requested = size;
        }
        if let Some(margin) = settings.margin {
            self.margin = margin;
        }
        if let Some(anchor) = settings.anchor {
            self.anchor = anchor;
        }
        if let Some(layer) = settings.layer {
            self.layer = layer;
        }
        if let Some(zone) = settings.exclusive_zone {
            self.exclusive_zone = zone;
        }
        if let Some(keyboard) = settings.keyboard {
            self.keyboard = keyboard;
        }
        if let Some(region) = settings.input_region {
            self.input_region = region;
        }
        validate_size(self.requested, self.anchor, output);
        self
    }

    pub(crate) fn apply(&self, layer: &LayerSurface, compositor: &CompositorState) {
        layer.set_anchor(SctkAnchor::from_bits_truncate(self.anchor.bits()));
        layer.set_size(self.requested.0, self.requested.1);
        layer.set_margin(self.margin.top, self.margin.right, self.margin.bottom, self.margin.left);
        layer.set_exclusive_zone(self.exclusive_zone);
        layer.set_layer(sctk_layer(self.layer));
        layer.set_keyboard_interactivity(sctk_keyboard(self.keyboard));
        apply_input_region(compositor, layer, &self.input_region);
    }
}

/// queues runtime changes to a layer surface
///
/// requests are applied by the driver on its next iteration. an invalid size or anchor panics
/// when it is applied, since the compositor would reject the surface anyway
///
/// Not `Send`: it may hold a [`show_with`](Self::show_with) closure that is not `Send`, and it
/// is only reachable from the application on the event-loop thread.
pub struct LayerControl {
    requests: Vec<Request>,
    visibility: Option<Visibility>,
    output: Option<LayerOutput>,
    scale: f32,
}

impl Default for LayerControl {
    fn default() -> Self {
        Self {
            requests: Vec::new(),
            visibility: None,
            output: None,
            scale: 1.0,
        }
    }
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

    /// sets the part of the surface that receives pointer and touch input
    ///
    /// input outside the region passes to the surface below. while the window is hidden the
    /// region is stored and applied when it is shown again
    pub fn set_input_region(&mut self, region: InputRegion) {
        self.requests.push(Request::SetInputRegion(region));
    }

    /// hides or shows the layer window
    pub fn set_visible(&mut self, visible: bool) {
        if visible {
            self.show();
        } else {
            self.hide();
        }
    }

    /// hides the layer window, releasing its surface and exclusive zone
    pub fn hide(&mut self) {
        self.visibility = Some(Visibility::Hide);
    }

    /// shows the layer window again
    ///
    /// does nothing when the window is already visible
    pub fn show(&mut self) {
        self.visibility = Some(Visibility::Show(None));
    }

    /// shows the layer window with layer settings overrides
    ///
    /// `show_with` receives the output the window is shown on when it is known; for
    /// [`OutputSelector::Default`](super::OutputSelector::Default) the compositor's choice is
    /// only reported after the surface is mapped, so the last known output is not kept and a
    /// fallback may be passed. The overrides are written into the window's stored layer state
    /// and persist until changed. Does nothing when the window is already visible.
    pub fn show_with<F>(&mut self, overrides: F)
    where
        F: FnOnce(&LayerOutput) -> LayerSettingsOverrides + 'static,
    {
        self.visibility = Some(Visibility::Show(Some(Box::new(overrides))));
    }

    /// the output the layer window is on, when known
    ///
    /// the driver keeps this current as the compositor assigns outputs. For
    /// [`OutputSelector::Default`](super::OutputSelector::Default) it is the compositor's
    /// current default output once the surface has been mapped.
    pub fn output(&self) -> Option<&LayerOutput> {
        self.output.as_ref()
    }

    /// the scale the surface renders at: the fractional scale once the compositor has sent one
    /// and a viewport maps the buffer, otherwise the integer output scale (1.0 when the
    /// surface cannot set a buffer scale and has no viewport)
    ///
    /// the driver keeps this current, so it may change between frames when the compositor
    /// reports a new preferred scale
    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub(crate) fn take(&mut self) -> (Vec<Request>, Option<Visibility>) {
        (std::mem::take(&mut self.requests), self.visibility.take())
    }
}

/// applies queued runtime requests to both the runtime state (storage, for later recompute
/// from runtime plus output overrides) and the effective state (live), records the current
/// output/scale, and commits the surface once if the effective state changed
pub(crate) fn drain(
    control: Option<&mut LayerControl>,
    runtime: &mut SurfaceState,
    effective: &mut SurfaceState,
    live: Option<(&LayerSurface, &CompositorState)>,
    output: Option<&LayerOutput>,
    scale: f32,
) -> Option<Visibility> {
    let control = control?;
    if control.output.as_ref() != output {
        control.output = output.cloned();
    }
    control.scale = scale;
    let output_name = output.and_then(|output| output.name.as_deref());
    let (requests, visibility) = control.take();
    let mut changed = false;
    for request in &requests {
        request.apply(runtime, None, output_name);
        changed |= request.apply(effective, live, output_name);
    }
    if changed && let Some((layer, _)) = live {
        layer.commit();
    }
    visibility
}
