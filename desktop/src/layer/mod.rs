//! runs blit as a wayland layer shell surface
//!
//! only available with the `layer-shell` feature on linux, and only with the wgpu backend

use std::{ops::BitOr, time::Duration};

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
    pub physical_size: (i32, i32),
    pub logical_size: Option<(i32, i32)>,
    pub scale: i32,
}

impl LayerOutput {
    pub(super) fn from_info(info: smithay_client_toolkit::output::OutputInfo) -> Self {
        Self {
            name: info.name,
            description: info.description.unwrap_or_default(),
            physical_size: info.physical_size,
            logical_size: info.logical_size,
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

/// one window created by a multi-output context factory
///
/// a `None` size inherits `LayerMultiConfig::size`; use [`LayerWindow::size`] to override it
/// for a specific output
pub struct LayerWindow<C> {
    pub context: C,
    pub size: Option<(u32, u32)>,
}

impl<C> LayerWindow<C> {
    pub fn new(context: C) -> Self {
        Self { context, size: None }
    }

    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }
}

/// settings for a layer surface
pub struct LayerConfig<C> {
    pub context: C,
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

impl<C> LayerConfig<C> {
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
    /// called once per output, including outputs connected while running; may override the size
    pub make_context: F,
}

/// owns a running layer surface and drives one event loop iteration at a time
pub struct LayerSession<A: Application<Graphics = crate::wgpu::Backend>> {
    state: state::State<A>,
}

impl<A: Application<Graphics = crate::wgpu::Backend>> LayerSession<A> {
    /// connects to the compositor and creates the layer surface
    pub fn new(config: LayerConfig<A::Context>) -> Result<Self, RunError> {
        if !single_selector(&config.output) {
            return Err(RunError::Wayland(
                "run_layer needs Default or Name; use run_layer_multi for Names or All".into(),
            ));
        }
        let settings = config.settings();
        Ok(Self {
            state: state::State::new(settings, state::ContextSource::Single(Some(config.context)), false)?,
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
pub fn run_layer<A>(config: LayerConfig<A::Context>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
{
    let mut session = LayerSession::<A>::new(config)?;
    while session.pump(None)? {}
    Ok(())
}

/// runs one layer surface per selected output until the session ends
///
/// outputs may disconnect and reconnect; a surface is created again for each output that
/// comes back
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
    }

    #[test]
    #[should_panic(expected = "on output HDMI-A-1")]
    fn invalid_size_names_the_output() {
        validate_size((0, 32), Anchor::TOP | Anchor::LEFT, Some("HDMI-A-1"));
    }
}
