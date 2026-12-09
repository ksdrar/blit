use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    shell::WaylandSurface,
    shell::wlr_layer::{Anchor as SctkAnchor, KeyboardInteractivity as SctkKeyboard, Layer as SctkLayer, LayerSurface},
};

use super::{
    Anchor, InputRect, InputRegion, KeyboardInteractivity, Layer, LayerOutput, LayerSettings, Margin,
    OutputLayerSettings, validate_size,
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

/// the rectangles that receive input, or None for the whole surface (a null region)
fn input_rects(region: &InputRegion) -> Option<Vec<InputRect>> {
    match region {
        InputRegion::All => None,
        InputRegion::Empty => Some(Vec::new()),
        InputRegion::Rects(rects) => Some(
            rects
                .iter()
                .filter(|rect| rect.width > 0 && rect.height > 0)
                .copied()
                .collect(),
        ),
    }
}

/// sends an input region to a layer surface; it takes effect on the surface's next commit
pub(crate) fn apply_input_region(compositor: &CompositorState, layer: &LayerSurface, region: &InputRegion) {
    let Some(rects) = input_rects(region) else {
        layer.set_input_region(None);
        return;
    };
    let region = Region::new(compositor).expect("failed to create a wl_region for the layer input region");
    for rect in rects {
        region.add(rect.x, rect.y, rect.width, rect.height);
    }
    layer.set_input_region(Some(region.wl_region()));
}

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

/// the mutable layer settings owned by a window
///
/// the layer surface may be detached while a window is hidden, so this is the source of truth
/// and is re-applied whenever a surface is created again.
#[derive(Clone, Debug)]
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
    pub(crate) fn with_output_settings(mut self, settings: OutputLayerSettings, output: Option<&str>) -> Self {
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

    /// applies every stored setting to a freshly created layer surface
    pub(crate) fn apply(&self, layer: &LayerSurface, compositor: &CompositorState) {
        layer.set_anchor(SctkAnchor::from_bits_truncate(self.anchor.bits()));
        layer.set_size(self.requested.0, self.requested.1);
        layer.set_margin(self.margin.top, self.margin.right, self.margin.bottom, self.margin.left);
        layer.set_exclusive_zone(self.exclusive_zone);
        layer.set_layer(sctk_layer(self.layer));
        layer.set_keyboard_interactivity(sctk_keyboard(self.keyboard));
        apply_input_region(compositor, layer, &self.input_region);
    }

    /// merges overrides into the stored state, validating the resulting size
    pub(crate) fn apply_overrides(&mut self, overrides: LayerOverrides, output: Option<&str>) {
        if let Some((width, height)) = overrides.size {
            validate_size((width, height), self.anchor, output);
            self.requested = (width, height);
        }
        if let Some(margin) = overrides.margin {
            self.margin = margin;
        }
        if let Some(region) = overrides.input_region {
            self.input_region = region;
        }
    }
}

impl Request {
    fn apply(
        self,
        state: &mut SurfaceState,
        layer: Option<&LayerSurface>,
        output: Option<&str>,
        compositor: Option<&CompositorState>,
    ) {
        match self {
            Self::SetSize(width, height) => {
                validate_size((width, height), state.anchor, output);
                state.requested = (width, height);
                if let Some(layer) = layer {
                    layer.set_size(width, height);
                }
            }
            Self::SetAnchor(next) => {
                validate_size(state.requested, next, output);
                state.anchor = next;
                if let Some(layer) = layer {
                    layer.set_anchor(SctkAnchor::from_bits_truncate(next.bits()));
                }
            }
            Self::SetMargin(margin) => {
                state.margin = margin;
                if let Some(layer) = layer {
                    layer.set_margin(margin.top, margin.right, margin.bottom, margin.left);
                }
            }
            Self::SetExclusiveZone(zone) => {
                state.exclusive_zone = zone;
                if let Some(layer) = layer {
                    layer.set_exclusive_zone(zone);
                }
            }
            Self::SetLayer(kind) => {
                state.layer = kind;
                if let Some(layer) = layer {
                    layer.set_layer(sctk_layer(kind));
                }
            }
            Self::SetKeyboardInteractivity(keyboard) => {
                state.keyboard = keyboard;
                if let Some(layer) = layer {
                    layer.set_keyboard_interactivity(sctk_keyboard(keyboard));
                }
            }
            Self::SetInputRegion(region) => {
                if let Some(layer) = layer {
                    let compositor = compositor.expect("a live layer surface needs a compositor for its input region");
                    apply_input_region(compositor, layer, &region);
                }
                state.input_region = region;
            }
        }
    }
}

/// size, margin and input region overrides applied when a hidden window is shown again
#[derive(Clone, Debug, Default)]
pub struct LayerOverrides {
    /// replaces the stored surface size; a zero axis keeps the compositor's value
    pub size: Option<(u32, u32)>,
    /// replaces the stored surface margin
    pub margin: Option<Margin>,
    /// replaces the stored input region
    pub input_region: Option<InputRegion>,
}

impl LayerOverrides {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }

    pub fn margin(mut self, margin: Margin) -> Self {
        self.margin = Some(margin);
        self
    }

    pub fn input_region(mut self, region: InputRegion) -> Self {
        self.input_region = Some(region);
        self
    }
}

pub(crate) type ShowWith = Box<dyn FnOnce(&LayerOutput) -> LayerOverrides>;

/// a pending visibility change
pub(crate) enum Visibility {
    Hide,
    Show(Option<ShowWith>),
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

    /// shows the layer window with size or margin overrides
    ///
    /// `show_with` receives the output the window is shown on when it is known; for
    /// [`OutputSelector::Default`](super::OutputSelector::Default) the compositor's choice is
    /// only reported after the surface is mapped, so the last known output is not kept and a
    /// fallback may be passed. The overrides are written into the window's stored layer state
    /// and persist until changed. Does nothing when the window is already visible.
    pub fn show_with<F>(&mut self, overrides: F)
    where
        F: FnOnce(&LayerOutput) -> LayerOverrides + 'static,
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

    /// the scale the surface renders at: the fractional scale once the compositor has sent one,
    /// otherwise the integer output scale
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

/// applies queued requests and commits the surface once
pub(crate) fn drain(
    control: Option<&mut LayerControl>,
    layer: Option<&LayerSurface>,
    state: &mut SurfaceState,
    output: Option<&LayerOutput>,
    scale: f32,
    compositor: Option<&CompositorState>,
) -> Option<Visibility> {
    let control = control?;
    if control.output.as_ref() != output {
        control.output = output.cloned();
    }
    control.scale = scale;
    let output_name = output.and_then(|output| output.name.as_deref());
    let (requests, visibility) = control.take();
    let had_requests = !requests.is_empty();
    for request in requests {
        request.apply(state, layer, output_name, compositor);
    }
    if had_requests && let Some(layer) = layer {
        layer.commit();
    }
    visibility
}

#[cfg(test)]
mod tests {
    use super::{LayerControl, LayerOverrides, SurfaceState, Visibility, drain, input_rects};
    use crate::layer::{
        Anchor, InputRect, InputRegion, KeyboardInteractivity, Layer, LayerOutput, Margin, OutputLayerSettings,
    };

    fn state() -> SurfaceState {
        SurfaceState {
            anchor: Anchor::TOP | Anchor::LEFT,
            requested: (100, 20),
            margin: Margin::default(),
            exclusive_zone: 20,
            layer: Layer::Top,
            keyboard: KeyboardInteractivity::None,
            input_region: InputRegion::All,
            visible: true,
        }
    }

    fn output() -> LayerOutput {
        LayerOutput {
            name: Some("eDP-1".into()),
            description: String::new(),
            physical_size: (1920, 1080),
            logical_size: Some((1920, 1080)),
            scale: 1,
        }
    }

    #[test]
    fn overrides_update_and_persist_in_the_surface_state() {
        let mut state = state();
        let margin = Margin {
            top: 1,
            right: 2,
            bottom: 3,
            left: 4,
        };
        state.apply_overrides(LayerOverrides::new().size(200, 30).margin(margin), None);
        assert_eq!(state.requested, (200, 30));
        assert_eq!(state.margin, margin);

        // a later override only changes what it names
        state.apply_overrides(LayerOverrides::new().size(50, 5), None);
        assert_eq!(state.requested, (50, 5));
        assert_eq!(state.margin, margin);
    }

    #[test]
    #[should_panic(expected = "both LEFT and RIGHT anchors are not set")]
    fn overrides_panic_on_an_invalid_size_for_the_anchor() {
        let mut state = state();
        state.apply_overrides(LayerOverrides::new().size(0, 10), None);
    }

    #[test]
    fn output_settings_override_only_the_fields_they_set() {
        let base = state();
        let margin = Margin {
            top: 3,
            right: 0,
            bottom: 0,
            left: 0,
        };
        let applied = base.with_output_settings(
            OutputLayerSettings {
                size: Some((640, 20)),
                margin: Some(margin),
                ..Default::default()
            },
            None,
        );
        assert_eq!(applied.requested, (640, 20));
        assert_eq!(applied.margin, margin);
        assert_eq!(applied.anchor, Anchor::TOP | Anchor::LEFT);
        assert_eq!(applied.exclusive_zone, 20);
        assert_eq!(applied.layer, Layer::Top);
    }

    #[test]
    #[should_panic(expected = "both LEFT and RIGHT anchors are not set")]
    fn output_settings_panic_on_an_invalid_size() {
        state().with_output_settings(
            OutputLayerSettings {
                size: Some((0, 10)),
                ..Default::default()
            },
            None,
        );
    }

    #[test]
    fn the_last_visibility_request_wins() {
        let mut control = LayerControl::default();
        control.hide();
        control.show();
        let (_, visibility) = control.take();
        assert!(matches!(visibility, Some(Visibility::Show(None))));

        control.show();
        control.hide();
        let (_, visibility) = control.take();
        assert!(matches!(visibility, Some(Visibility::Hide)));
        assert!(control.take().1.is_none());
    }

    #[test]
    fn drain_records_the_current_output() {
        let mut control = LayerControl::default();
        let mut state = state();
        let output = output();
        let visibility = drain(Some(&mut control), None, &mut state, Some(&output), 1.5, None);
        assert!(visibility.is_none());
        assert_eq!(control.output(), Some(&output));
        assert_eq!(control.scale(), 1.5);
        drain(Some(&mut control), None, &mut state, None, 2.0, None);
        assert!(control.output().is_none());
        assert_eq!(control.scale(), 2.0);
    }

    #[test]
    fn input_region_converts_to_rectangles() {
        assert_eq!(input_rects(&InputRegion::All), None);
        assert_eq!(input_rects(&InputRegion::Empty), Some(Vec::new()));
        assert_eq!(
            input_rects(&InputRegion::Rects(vec![
                InputRect::new(0, 0, 100, 20),
                InputRect::new(5, 5, 0, 10),
                InputRect::new(-10, 0, 50, 10),
            ])),
            Some(vec![InputRect::new(0, 0, 100, 20), InputRect::new(-10, 0, 50, 10)])
        );
    }

    #[test]
    fn output_settings_override_the_input_region_only_when_set() {
        let base = state();
        let region = InputRegion::rect(0, 0, 200, 30);
        let applied = base.with_output_settings(
            OutputLayerSettings {
                input_region: Some(region.clone()),
                ..Default::default()
            },
            None,
        );
        assert_eq!(applied.input_region, region);
        let untouched = state().with_output_settings(OutputLayerSettings::default(), None);
        assert_eq!(untouched.input_region, InputRegion::All);
    }

    #[test]
    fn drain_stores_an_input_region_without_a_live_surface() {
        let mut control = LayerControl::default();
        let mut state = state();
        control.set_input_region(InputRegion::Empty);
        drain(Some(&mut control), None, &mut state, None, 1.0, None);
        assert_eq!(state.input_region, InputRegion::Empty);
    }

    #[test]
    fn overrides_update_the_input_region() {
        let mut state = state();
        state.apply_overrides(LayerOverrides::new().input_region(InputRegion::Empty), None);
        assert_eq!(state.input_region, InputRegion::Empty);
        state.apply_overrides(LayerOverrides::new().size(50, 5), None);
        assert_eq!(state.input_region, InputRegion::Empty);
    }

    #[test]
    fn scale_is_one_before_the_first_drain() {
        assert_eq!(LayerControl::default().scale(), 1.0);
    }

    #[test]
    fn show_with_keeps_the_closure_until_it_is_taken() {
        let mut control = LayerControl::default();
        control.show_with(|output| {
            assert_eq!(output.name.as_deref(), Some("eDP-1"));
            LayerOverrides::new().size(320, 40)
        });
        let (_, visibility) = control.take();
        let Some(Visibility::Show(Some(show))) = visibility else {
            panic!("expected show_with");
        };
        let overrides = show(&output());
        assert_eq!(overrides.size, Some((320, 40)));
    }
}
