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
    /// stores the request in the given state, without validating or sending anything live;
    /// drain validates the final effective size/anchor pair once before applying live
    fn store(&self, state: &mut SurfaceState) -> bool {
        fn set<T: PartialEq>(slot: &mut T, value: T) -> bool {
            if *slot == value {
                false
            } else {
                *slot = value;
                true
            }
        }
        match self {
            Self::SetSize(width, height) => set(&mut state.requested, (*width, *height)),
            Self::SetAnchor(anchor) => set(&mut state.anchor, *anchor),
            Self::SetMargin(margin) => set(&mut state.margin, *margin),
            Self::SetExclusiveZone(zone) => set(&mut state.exclusive_zone, *zone),
            Self::SetLayer(layer_kind) => set(&mut state.layer, *layer_kind),
            Self::SetKeyboardInteractivity(keyboard) => set(&mut state.keyboard, *keyboard),
            Self::SetInputRegion(region) => set(&mut state.input_region, region.clone()),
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
/// requests are applied by the driver on its next iteration, as one batch: only the final
/// size/anchor pair is validated, and an invalid pair panics when the batch is applied,
/// since the compositor would reject the surface anyway. Visibility is a single slot: a
/// later hide()/show()/show_with() overwrites an earlier pending one, dropping a queued
/// show_with closure uncalled, and visibility actions run after the batch's requests,
/// which are applied (and committed) first even if the batch then hides the window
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
    /// sets the requested size in logical pixels; 0 on an axis lets the compositor decide
    /// and requires both opposite anchors on that axis. Panics when applied if the resulting
    /// size/anchor pair is invalid (see the type docs).
    pub fn set_size(&mut self, width: u32, height: u32) {
        self.requests.push(Request::SetSize(width, height));
    }

    /// sets which edges the surface is anchored to. Panics when applied if it invalidates
    /// the current size (see set_size).
    pub fn set_anchor(&mut self, anchor: Anchor) {
        self.requests.push(Request::SetAnchor(anchor));
    }

    pub fn set_margin(&mut self, margin: Margin) {
        self.requests.push(Request::SetMargin(margin));
    }

    /// sets the exclusive zone in logical pixels: compositor-side space reserved for this
    /// surface. Values are passed through unchanged, so protocol meanings such as -1 keep
    /// their effect.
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

    /// hides the layer window, releasing its surface and exclusive zone. Overwrites a
    /// pending show/show_with, dropping its closure uncalled.
    pub fn hide(&mut self) {
        self.visibility = Some(Visibility::Hide);
    }

    /// shows the layer window again
    ///
    /// Does nothing when the window is already visible. Overwrites a pending show_with
    /// (its closure is dropped uncalled) or hide.
    pub fn show(&mut self) {
        self.visibility = Some(Visibility::Show(None));
    }

    /// shows the layer window with layer settings overrides
    ///
    /// `show_with` receives the output the window is shown on when it is known; for
    /// [`OutputSelector::Default`](super::OutputSelector::Default) the compositor's choice is
    /// only reported after the surface is mapped, so the last known output is not kept and a
    /// fallback may be passed. The overrides are stored as runtime requests and applied
    /// over the output's settings; a later output refresh recomputes the effective settings
    /// and output_settings wins for the fields it sets. Does nothing when the window is
    /// already visible.
    pub fn show_with<F>(&mut self, overrides: F)
    where
        F: FnOnce(&LayerOutput) -> LayerSettingsOverrides + 'static,
    {
        self.visibility = Some(Visibility::Show(Some(Box::new(overrides))));
    }

    /// the output the layer window is on, when known; `None` while hidden, and for
    /// `OutputSelector::Default` until the surface has been mapped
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

    pub(crate) fn pending_hide(&self) -> bool {
        matches!(self.visibility, Some(Visibility::Hide))
    }

    pub(crate) fn take(&mut self) -> (Vec<Request>, Option<Visibility>) {
        (std::mem::take(&mut self.requests), self.visibility.take())
    }
}

/// applies queued runtime requests to both the runtime state (storage, for later recompute
/// from runtime plus output overrides) and the effective state (live), records the current
/// output/scale, validates the final pair once (the effective pair when live, the runtime
/// pair when only recording), and commits the surface once if the effective state
/// changed. Requests are stored without validation or live application first, so an
/// invalid intermediate pair in a batch (e.g. set_size before set_anchor) does not panic;
/// the final pair is checked before anything is sent live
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
    if requests.is_empty() {
        return visibility;
    }
    let mut changed = false;
    for request in &requests {
        request.store(runtime);
        changed |= request.store(effective);
    }
    // only the pair that will actually be sent live is checked here (the effective pair
    // when live); when merely recording (hidden or gated), the runtime pair is checked
    // instead and the merged pair is re-validated when it is applied
    if live.is_some() {
        validate_size(effective.requested, effective.anchor, output_name);
    } else {
        validate_size(runtime.requested, runtime.anchor, output_name);
    }
    if changed && let Some((layer, compositor)) = live {
        effective.apply(layer, compositor);
        layer.commit();
    }
    visibility
}
