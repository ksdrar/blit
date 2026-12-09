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

pub use control::{LayerControl, LayerOverrides};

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

/// one window created by a context factory
///
/// a `None` size or margin inherits the corresponding field of [`LayerConfig`] or
/// [`LayerMultiConfig`]; use [`LayerWindow::size`] and [`LayerWindow::margin`] to override
/// them for a specific output
pub struct LayerWindow<C> {
    pub context: C,
    pub size: Option<(u32, u32)>,
    pub margin: Option<Margin>,
}

impl<C> LayerWindow<C> {
    pub fn new(context: C) -> Self {
        Self {
            context,
            size: None,
            margin: None,
        }
    }

    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }

    pub fn margin(mut self, margin: Margin) -> Self {
        self.margin = Some(margin);
        self
    }
}

/// settings for a single layer surface
///
/// `make_context` is called once with the output before the surface is created. It returns a
/// [`LayerWindow`], so the context, size and margin can be chosen per output. Unlike
/// [`LayerMultiConfig::make_context`] it is `FnOnce`, because a single-window session creates
/// one window. A reconnected output reuses the recycled context and keeps the layer settings its
/// surface had when it closed.
///
/// For [`OutputSelector::Default`] the compositor only reports the chosen output after the
/// surface is mapped, so the factory receives a fallback. The last known output is not kept:
/// use [`LayerControl::output`] from the application's build to read the final output.
pub struct LayerConfig<F> {
    pub make_context: F,
    pub namespace: String,
    pub layer: Layer,
    pub anchor: Anchor,
    /// 0 on an axis lets the compositor decide, which requires both opposite anchors on that axis;
    /// a zero size without them panics with the reason instead of causing a protocol error
    pub size: (u32, u32),
    pub exclusive_zone: i32,
    pub margin: Margin,
    pub keyboard: KeyboardInteractivity,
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
    pub output: OutputSelector,
}

impl<F> LayerConfig<F> {
    fn settings(&self) -> LayerSettings {
        LayerSettings {
            namespace: self.namespace.clone(),
            layer: self.layer,
            anchor: self.anchor,
            size: self.size,
            exclusive_zone: self.exclusive_zone,
            margin: self.margin,
            keyboard: self.keyboard,
            output: self.output.clone(),
        }
    }
}

impl<F> LayerMultiConfig<F> {
    fn to_settings(&self) -> LayerSettings {
        LayerSettings {
            namespace: self.namespace.clone(),
            layer: self.layer,
            anchor: self.anchor,
            size: self.size,
            exclusive_zone: self.exclusive_zone,
            margin: self.margin,
            keyboard: self.keyboard,
            output: self.output.clone(),
        }
    }
}

/// settings for one or more layer surfaces, with a context created per output
pub struct LayerMultiConfig<F> {
    pub namespace: String,
    pub layer: Layer,
    pub anchor: Anchor,
    /// 0 on an axis requires both opposite anchors; see [`LayerConfig::size`]
    pub size: (u32, u32),
    pub exclusive_zone: i32,
    pub margin: Margin,
    pub keyboard: KeyboardInteractivity,
    pub output: OutputSelector,
    /// called once per output, including outputs connected while running and reconnected outputs;
    /// may override the size
    pub make_context: F,
}

/// owns a running layer surface and drives one event loop iteration at a time
pub struct LayerSession<A: Application<Graphics = crate::wgpu::Backend>> {
    state: state::State<A>,
}

impl<A: Application<Graphics = crate::wgpu::Backend>> LayerSession<A> {
    /// connects to the compositor and creates the layer surface
    pub fn new<F>(config: LayerConfig<F>) -> Result<Self, RunError>
    where
        F: FnOnce(&LayerOutput) -> LayerWindow<A::Context> + 'static,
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
                state::ContextSource::Single(None),
                false,
                Some(Box::new(config.make_context)),
            )?,
        })
    }

    /// creates one layer surface per selected output
    pub fn new_multi<F>(config: LayerMultiConfig<F>) -> Result<Self, RunError>
    where
        F: FnMut(&LayerOutput) -> LayerWindow<A::Context> + 'static,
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
                state::ContextSource::Multi(Box::new(config.make_context)),
                true,
                None,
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
pub fn run_layer<A, F>(config: LayerConfig<F>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
    F: FnOnce(&LayerOutput) -> LayerWindow<A::Context> + 'static,
{
    let mut session = LayerSession::<A>::new(config)?;
    while session.pump(None)? {}
    Ok(())
}

/// runs one layer surface per selected output until the session ends
///
/// outputs may disconnect and reconnect; a surface is created again for each output that
/// comes back, with the layer settings it had when it closed. `make_context` runs again and its
/// size and margin overrides are applied on top of those settings
pub fn run_layer_multi<A, F>(config: LayerMultiConfig<F>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
    F: FnMut(&LayerOutput) -> LayerWindow<A::Context> + 'static,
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
    fn layer_window_size_override() {
        let window = super::LayerWindow::new(()).size(2560, 40);
        assert_eq!(window.size, Some((2560, 40)));
        assert_eq!(super::LayerWindow::new(()).size, None);
        let margin = super::Margin {
            top: 1,
            right: 2,
            bottom: 3,
            left: 4,
        };
        let window = super::LayerWindow::new(()).margin(margin);
        assert_eq!(window.margin, Some(margin));
        assert_eq!(super::LayerWindow::new(()).margin, None);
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
