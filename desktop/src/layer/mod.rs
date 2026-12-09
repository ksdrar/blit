//! runs blit as a wayland layer shell surface
//!
//! only available with the `layer-shell` feature on linux, and only with the wgpu backend

use std::{ops::BitOr, time::Duration};

use smithay_client_toolkit::reexports::client::protocol::wl_output::Transform;

use crate::{Application, RunError};

mod control;
mod host;
mod input;
mod state;

pub use control::LayerControl;

pub(crate) trait LayerApp: Application<Graphics = crate::wgpu::Backend> {}
impl<A: Application<Graphics = crate::wgpu::Backend>> LayerApp for A {}

/// whether a selector describes a single default or named output
pub(super) fn single_selector(selector: &OutputSelector) -> bool {
    matches!(selector, OutputSelector::Default | OutputSelector::Name(_))
}

/// whether a selector describes multiple outputs
pub(super) fn multi_selector(selector: &OutputSelector) -> bool {
    matches!(selector, OutputSelector::Names(_) | OutputSelector::All)
}

/// a zero dimension requires both opposite anchors, otherwise the compositor rejects the surface
/// with a protocol error. Returns the reason instead of letting that happen.
pub(super) fn size_error(size: (u32, u32), anchor: Anchor, output: Option<&str>) -> Option<String> {
    let where_ = output.map_or_else(String::new, |name| format!(" on output {name}"));
    if size.0 == 0 && !anchor.contains(Anchor::LEFT | Anchor::RIGHT) {
        return Some(format!(
            "layer width is 0{where_} but both LEFT and RIGHT anchors are not set: \
             zwlr_layer_surface_v1 requires opposite anchors on an axis when its size is 0; \
             set an explicit width or anchor both LEFT and RIGHT"
        ));
    }
    if size.1 == 0 && !anchor.contains(Anchor::TOP | Anchor::BOTTOM) {
        return Some(format!(
            "layer height is 0{where_} but both TOP and BOTTOM anchors are not set: \
             zwlr_layer_surface_v1 requires opposite anchors on an axis when its size is 0; \
             set an explicit height or anchor both TOP and BOTTOM"
        ));
    }
    None
}

/// the startup variant of size_error, failing loudly on an invalid initial configuration
pub(super) fn validate_size(size: (u32, u32), anchor: Anchor, output: Option<&str>) {
    if let Some(message) = size_error(size, anchor, output) {
        panic!("{message}");
    }
}

/// the size of the current mode in device pixels; a 90 or 270 degree transform swaps the axes
fn pixel_size(mode: Option<(i32, i32)>, transform: Transform) -> (i32, i32) {
    let Some((width, height)) = mode else {
        return (0, 0);
    };
    match transform {
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 => (height, width),
        _ => (width, height),
    }
}

/// the logical size for an output whose compositor does not report one; `None` without a mode
fn logical_from_pixels(pixels: (i32, i32), scale: i32) -> Option<(i32, i32)> {
    if pixels.0 <= 0 || pixels.1 <= 0 {
        return None;
    }
    let scale = scale.max(1);
    Some((pixels.0 / scale, pixels.1 / scale))
}

/// the z depth of a layer surface
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layer {
    Background,
    Bottom,
    #[default]
    Top,
    Overlay,
}

/// edges a layer surface is anchored to
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Anchor(u32);

impl Anchor {
    pub const TOP: Self = Self(1);
    pub const BOTTOM: Self = Self(2);
    pub const LEFT: Self = Self(4);
    pub const RIGHT: Self = Self(8);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Anchor {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// distance from the anchored edges, in logical pixels
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Margin {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

/// a rectangle in surface-local coordinates, in logical pixels from the surface's top-left corner
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct InputRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl InputRect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self { x, y, width, height }
    }
}

/// the part of a layer surface that receives pointer and touch input
///
/// input outside the region is delivered to the surface below instead, so a layer can let
/// clicks pass through. keyboard focus is unaffected and still follows the surface's
/// keyboard interactivity. rectangles with a non-positive size are ignored, and the
/// compositor clips the rest to the surface
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InputRegion {
    /// the whole surface receives input; the compositor default
    #[default]
    All,
    /// no input anywhere: every click passes through to the surface below
    Empty,
    /// only the given rectangles receive input
    Rects(Vec<InputRect>),
}

impl InputRegion {
    /// a single rectangle that receives input
    pub fn rect(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self::Rects(vec![InputRect::new(x, y, width, height)])
    }
}

/// how the compositor may focus a layer surface
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardInteractivity {
    #[default]
    None,
    OnDemand,
    Exclusive,
}

/// which output a layer surface is placed on
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OutputSelector {
    #[default]
    Default,
    /// a single named output; the session errors if it is not connected when it starts
    Name(String),
    /// one layer surface on each named output, created as outputs appear
    Names(Vec<String>),
    /// one layer surface on every connected output
    All,
}

/// information about an output, passed to a multi-window context factory
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerOutput {
    pub name: Option<String>,
    pub description: String,
    /// the current mode in device pixels, with width and height swapped for a rotated output
    pub physical_size: (i32, i32),
    /// the compositor's logical size, or the pixel size divided by the scale when it isn't reported
    pub logical_size: Option<(i32, i32)>,
    pub scale: i32,
}

impl LayerOutput {
    pub(super) fn from_info(info: smithay_client_toolkit::output::OutputInfo) -> Self {
        let physical_size = pixel_size(
            info.modes.iter().find(|mode| mode.current).map(|mode| mode.dimensions),
            info.transform,
        );
        Self {
            name: info.name,
            description: info.description.unwrap_or_default(),
            physical_size,
            logical_size: info
                .logical_size
                .or_else(|| logical_from_pixels(physical_size, info.scale_factor)),
            scale: info.scale_factor,
        }
    }

    pub(super) fn fallback() -> Self {
        Self {
            name: None,
            description: String::new(),
            physical_size: (0, 0),
            logical_size: None,
            scale: 1,
        }
    }
}

/// layer settings for one output
///
/// a `Some` field replaces the matching value from [`LayerConfig`] or [`LayerMultiConfig`];
/// `LayerSettingsOverrides::default()` changes nothing
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayerSettingsOverrides {
    pub size: Option<(u32, u32)>,
    pub margin: Option<Margin>,
    pub anchor: Option<Anchor>,
    pub layer: Option<Layer>,
    pub exclusive_zone: Option<i32>,
    pub keyboard: Option<KeyboardInteractivity>,
    pub input_region: Option<InputRegion>,
}

impl LayerSettingsOverrides {
    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }

    pub fn margin(mut self, margin: Margin) -> Self {
        self.margin = Some(margin);
        self
    }

    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = Some(anchor);
        self
    }

    pub fn layer(mut self, layer: Layer) -> Self {
        self.layer = Some(layer);
        self
    }

    pub fn exclusive_zone(mut self, zone: i32) -> Self {
        self.exclusive_zone = Some(zone);
        self
    }

    pub fn keyboard(mut self, keyboard: KeyboardInteractivity) -> Self {
        self.keyboard = Some(keyboard);
        self
    }

    pub fn input_region(mut self, region: InputRegion) -> Self {
        self.input_region = Some(region);
        self
    }
}

/// settings for a single layer surface
///
/// `make_context` creates the application context. `output_settings` receives the output the
/// surface is placed on and returns the settings for it, applied before the first `build`. A
/// reconnected output reuses the recycled context and keeps the layer settings its surface had
/// when it closed.
///
/// With [`OutputSelector::Default`] the output is not known when the surface is created, so the
/// surface starts as a 1x1 placeholder in the top-left corner. Blank frames are presented until
/// the compositor reports the output, then `output_settings` runs and the final size is applied.
/// The application's first `build` runs after that, so `LayerControl::output` is set by then.
pub struct LayerConfig<F, S> {
    pub make_context: F,
    pub output_settings: S,
    pub namespace: String,
    pub layer: Layer,
    pub anchor: Anchor,
    /// 0 on an axis lets the compositor decide, which requires both opposite anchors on that axis;
    /// a zero size without them panics with the reason instead of causing a protocol error
    pub size: (u32, u32),
    pub exclusive_zone: i32,
    pub margin: Margin,
    pub keyboard: KeyboardInteractivity,
    /// the part of the surface that receives pointer and touch input; use InputRegion::All
    /// for the whole surface
    pub input_region: InputRegion,
    pub output: OutputSelector,
}

/// settings shared by every window in a layer session
#[derive(Clone)]
pub(crate) struct LayerSettings {
    pub namespace: String,
    pub layer: Layer,
    pub anchor: Anchor,
    pub size: (u32, u32),
    pub exclusive_zone: i32,
    pub margin: Margin,
    pub keyboard: KeyboardInteractivity,
    pub input_region: InputRegion,
    pub output: OutputSelector,
}

impl<F, S> LayerConfig<F, S> {
    fn settings(&self) -> LayerSettings {
        LayerSettings {
            namespace: self.namespace.clone(),
            layer: self.layer,
            anchor: self.anchor,
            size: self.size,
            exclusive_zone: self.exclusive_zone,
            margin: self.margin,
            keyboard: self.keyboard,
            input_region: self.input_region.clone(),
            output: self.output.clone(),
        }
    }
}

impl<F, S> LayerMultiConfig<F, S> {
    fn to_settings(&self) -> LayerSettings {
        LayerSettings {
            namespace: self.namespace.clone(),
            layer: self.layer,
            anchor: self.anchor,
            size: self.size,
            exclusive_zone: self.exclusive_zone,
            margin: self.margin,
            keyboard: self.keyboard,
            input_region: self.input_region.clone(),
            output: self.output.clone(),
        }
    }
}

/// settings for one or more layer surfaces, with a context created per output
pub struct LayerMultiConfig<F, S> {
    pub namespace: String,
    pub layer: Layer,
    pub anchor: Anchor,
    /// 0 on an axis requires both opposite anchors; see [`LayerConfig::size`]
    pub size: (u32, u32),
    pub exclusive_zone: i32,
    pub margin: Margin,
    pub keyboard: KeyboardInteractivity,
    /// the part of each surface that receives pointer and touch input; use InputRegion::All
    /// for the whole surface
    pub input_region: InputRegion,
    pub output: OutputSelector,
    /// creates the context for each output, including outputs connected while running and
    /// reconnected outputs
    pub make_context: F,
    /// returns the settings for each output's layer, applied before the output's first `build`
    pub output_settings: S,
}

/// owns a running layer surface and drives one event loop iteration at a time
pub struct LayerSession<A: Application<Graphics = crate::wgpu::Backend>> {
    state: state::State<A>,
}

impl<A: Application<Graphics = crate::wgpu::Backend>> LayerSession<A> {
    /// connects to the compositor and creates the layer surface
    pub fn new<F, S>(config: LayerConfig<F, S>) -> Result<Self, RunError>
    where
        F: FnOnce() -> A::Context + 'static,
        S: FnOnce(&LayerOutput) -> LayerSettingsOverrides + 'static,
    {
        if !single_selector(&config.output) {
            return Err(RunError::Wayland(
                "run_layer needs Default or Name; use run_layer_multi for Names or All".into(),
            ));
        }
        let settings = config.settings();
        Ok(Self {
            state: state::State::new(
                settings,
                state::ContextSource::Single {
                    make_context: Some(Box::new(config.make_context)),
                    output_settings: Some(Box::new(config.output_settings)),
                },
                false,
            )?,
        })
    }

    /// creates one layer surface per selected output
    pub fn new_multi<F, S>(config: LayerMultiConfig<F, S>) -> Result<Self, RunError>
    where
        F: FnMut(&LayerOutput) -> A::Context + 'static,
        S: FnMut(&LayerOutput) -> LayerSettingsOverrides + 'static,
    {
        if !multi_selector(&config.output) {
            return Err(RunError::Wayland(
                "run_layer_multi needs Names or All; use run_layer for Default or Name".into(),
            ));
        }
        let settings = config.to_settings();
        Ok(Self {
            state: state::State::new(
                settings,
                state::ContextSource::Multi {
                    make_context: Box::new(config.make_context),
                    output_settings: Box::new(config.output_settings),
                },
                true,
            )?,
        })
    }

    /// waits for and handles one event loop iteration
    ///
    /// waits at most `timeout`, or until the next app deadline if that is sooner; `None`
    /// waits indefinitely. returns false when the application exits
    pub fn pump(&mut self, timeout: Option<Duration>) -> Result<bool, RunError> {
        self.state.pump(timeout)
    }
}

/// runs a layer surface until the application quits
///
/// with `OutputSelector::Default` a compositor close also ends the session; a named output
/// stays alive and its surface is recreated when the output reconnects
pub fn run_layer<A, F, S>(config: LayerConfig<F, S>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
    F: FnOnce() -> A::Context + 'static,
    S: FnOnce(&LayerOutput) -> LayerSettingsOverrides + 'static,
{
    let mut session = LayerSession::<A>::new(config)?;
    while session.pump(None)? {}
    Ok(())
}

/// runs one layer surface per selected output until the session ends
///
/// outputs may disconnect and reconnect; a surface is created again for each output that
/// comes back, with the layer settings it had when it closed. `output_settings` runs again and
/// its `Some` fields are applied on top of those settings
pub fn run_layer_multi<A, F, S>(config: LayerMultiConfig<F, S>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
    F: FnMut(&LayerOutput) -> A::Context + 'static,
    S: FnMut(&LayerOutput) -> LayerSettingsOverrides + 'static,
{
    let mut session = LayerSession::<A>::new_multi(config)?;
    while session.pump(None)? {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Anchor, OutputSelector, multi_selector, single_selector, size_error, validate_size};

    #[test]
    fn selectors_route_to_the_right_entry_point() {
        assert!(single_selector(&OutputSelector::Default));
        assert!(single_selector(&OutputSelector::Name("HDMI-A-1".into())));
        assert!(!single_selector(&OutputSelector::All));
        assert!(multi_selector(&OutputSelector::All));
        assert!(multi_selector(&OutputSelector::Names(vec!["eDP-1".into()])));
        assert!(!multi_selector(&OutputSelector::Name("HDMI-A-1".into())));
    }

    #[test]
    fn size_error_reports_invalid_anchor_size_pairs() {
        assert!(size_error((0, 32), Anchor::TOP | Anchor::LEFT, None).is_some());
        assert!(size_error((0, 32), Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, None).is_none());
        assert!(size_error((420, 0), Anchor::TOP | Anchor::BOTTOM, None).is_none());
        assert!(size_error((420, 0), Anchor::TOP, None).is_some());
        assert!(size_error((420, 160), Anchor::empty(), None).is_none());
        assert!(
            size_error(
                (0, 0),
                Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT,
                None
            )
            .is_none()
        );
    }

    #[test]
    fn zero_size_with_opposite_anchors_is_valid() {
        validate_size((0, 32), Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, None);
        validate_size(
            (0, 0),
            Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT,
            None,
        );
        validate_size((420, 160), Anchor::empty(), None);
    }

    #[test]
    #[should_panic(expected = "both LEFT and RIGHT anchors are not set")]
    fn zero_width_without_both_horizontal_anchors_panics() {
        validate_size((0, 32), Anchor::TOP | Anchor::LEFT, None);
    }

    #[test]
    #[should_panic(expected = "both TOP and BOTTOM anchors are not set")]
    fn zero_height_without_both_vertical_anchors_panics() {
        validate_size((420, 0), Anchor::TOP | Anchor::LEFT, None);
    }

    #[test]
    fn layer_settings_overrides_default_changes_nothing() {
        let settings = super::LayerSettingsOverrides::default();
        assert_eq!(settings.size, None);
        assert_eq!(settings.margin, None);
        assert_eq!(settings.anchor, None);
        assert_eq!(settings.layer, None);
        assert_eq!(settings.exclusive_zone, None);
        assert_eq!(settings.keyboard, None);
        assert_eq!(settings.input_region, None);
        let sized = super::LayerSettingsOverrides {
            size: Some((2560, 40)),
            ..Default::default()
        };
        assert_eq!(sized.size, Some((2560, 40)));
        assert_eq!(sized.anchor, None);
    }

    #[test]
    fn layer_settings_overrides_builders_set_only_their_field() {
        let margin = super::Margin {
            top: 1,
            right: 2,
            bottom: 3,
            left: 4,
        };
        let settings = super::LayerSettingsOverrides::default()
            .size(2560, 40)
            .margin(margin)
            .anchor(super::Anchor::TOP | super::Anchor::LEFT)
            .layer(super::Layer::Overlay)
            .exclusive_zone(12)
            .keyboard(super::KeyboardInteractivity::Exclusive)
            .input_region(super::InputRegion::Empty);
        assert_eq!(settings.size, Some((2560, 40)));
        assert_eq!(settings.margin, Some(margin));
        assert_eq!(settings.anchor, Some(super::Anchor::TOP | super::Anchor::LEFT));
        assert_eq!(settings.layer, Some(super::Layer::Overlay));
        assert_eq!(settings.exclusive_zone, Some(12));
        assert_eq!(settings.keyboard, Some(super::KeyboardInteractivity::Exclusive));
        assert_eq!(settings.input_region, Some(super::InputRegion::Empty));
    }

    #[test]
    fn input_region_rect_helper_builds_one_rectangle() {
        assert_eq!(
            super::InputRegion::rect(10, 20, 300, 40),
            super::InputRegion::Rects(vec![super::InputRect::new(10, 20, 300, 40)])
        );
        assert_eq!(super::InputRegion::default(), super::InputRegion::All);
    }

    #[test]
    fn pixel_size_swaps_axes_for_a_rotated_output() {
        use smithay_client_toolkit::reexports::client::protocol::wl_output::Transform;
        assert_eq!(super::pixel_size(Some((1920, 1080)), Transform::Normal), (1920, 1080));
        assert_eq!(super::pixel_size(Some((1920, 1080)), Transform::_90), (1080, 1920));
        assert_eq!(
            super::pixel_size(Some((1920, 1080)), Transform::Flipped270),
            (1080, 1920)
        );
        assert_eq!(super::pixel_size(Some((1920, 1080)), Transform::_180), (1920, 1080));
        assert_eq!(super::pixel_size(None, Transform::Normal), (0, 0));
    }

    #[test]
    fn logical_size_falls_back_to_pixels_divided_by_scale() {
        assert_eq!(super::logical_from_pixels((3840, 2160), 2), Some((1920, 1080)));
        assert_eq!(super::logical_from_pixels((1920, 1080), 0), Some((1920, 1080)));
        assert_eq!(super::logical_from_pixels((0, 0), 1), None);
    }

    #[test]
    #[should_panic(expected = "on output HDMI-A-1")]
    fn invalid_size_names_the_output() {
        validate_size((0, 32), Anchor::TOP | Anchor::LEFT, Some("HDMI-A-1"));
    }
}
