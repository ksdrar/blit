//! runs blit as a wayland layer surface
//!
//! only available with the `layer-shell` feature on linux, and only with the wgpu backend. it
//! needs a compositor supporting `zwlr_layer_shell_v1` (sway, hyprland, labwc, river, KDE; not
//! GNOME/Mutter). `KeyboardInteractivity::None` receives no keyboard events; use `OnDemand` for a
//! launcher or `Exclusive` for an overlay.
//!
//! `run_layer_multi` creates one layer surface per selected output, with an independent
//! application and context for each. use `OutputSelector::All` for every connected monitor or
//! `OutputSelector::Names` for a subset; outputs connected while running are added automatically.
//! `make_context` receives the `LayerOutput`, the input proxy and the task scope, and returns the
//! application and its context. `output_settings` receives the same output and returns
//! `LayerSettingsOverrides`; its `Some` fields override the size, margin, anchor, layer, exclusive
//! zone, keyboard interactivity or input region for that monitor.
//!
//! a layer can let clicks pass through with `InputRegion::Empty`, or restrict input to rectangles
//! with `InputRegion::Rects`, set in the config, per output through `output_settings`, or at
//! runtime through `LayerControl::set_input_region`. the input region only affects pointer and
//! touch input; keyboard focus still follows the surface's keyboard interactivity.
//!
//! a layer window can be hidden and shown at runtime through the `LayerControl` in its context
//! (`context.layer()`). showing a `Default` window lets the compositor choose its current default
//! output again. `LayerControl::show_with` receives that output's `LayerOutput` and returns
//! `LayerSettingsOverrides` to override its layer settings before the window is drawn again.

use std::{ops::BitOr, time::Duration};

use smithay_client_toolkit::reexports::client::protocol::wl_output::Transform;

use crate::{Application, EventLoopProxy, RunError, TaskScope};

mod control;
mod host;
mod input;
mod state;

pub use control::LayerControl;

pub(crate) trait LayerApp: Application<Graphics = crate::wgpu::Backend> {}
impl<A: Application<Graphics = crate::wgpu::Backend>> LayerApp for A {}

/// a zero dimension requires both opposite anchors, otherwise the compositor rejects the surface
/// with a protocol error, so an invalid pair panics here instead
pub(super) fn validate_size(size: (u32, u32), anchor: Anchor, output: Option<&str>) {
    let where_ = output.map_or_else(String::new, |name| format!(" on output {name}"));
    if size.0 == 0 && !anchor.contains(Anchor::LEFT | Anchor::RIGHT) {
        panic!(
            "layer width is 0{where_} but both LEFT and RIGHT anchors are not set: \
             zwlr_layer_surface_v1 requires opposite anchors on an axis when its size is 0; \
             set an explicit width or anchor both LEFT and RIGHT"
        );
    }
    if size.1 == 0 && !anchor.contains(Anchor::TOP | Anchor::BOTTOM) {
        panic!(
            "layer height is 0{where_} but both TOP and BOTTOM anchors are not set: \
             zwlr_layer_surface_v1 requires opposite anchors on an axis when its size is 0; \
             set an explicit height or anchor both TOP and BOTTOM"
        );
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
#[derive(Clone, Debug, PartialEq)]
pub struct LayerOutput {
    pub name: Option<String>,
    pub description: String,
    /// the current mode in device pixels, with width and height swapped for a rotated output
    pub physical_size: (i32, i32),
    /// the compositor's logical size, or the pixel size divided by the scale when it isn't reported
    pub logical_size: Option<(i32, i32)>,
    pub scale: i32,
    /// the surface's preferred fractional scale (e.g. 1.25) when the compositor reports one
    /// for the window on this output, otherwise `None`; kept current as it changes
    pub fractional_scale: Option<f32>,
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
            // the fractional scale is per-surface, not part of the output info; the driver
            // fills it in from the surface's preferred-scale events
            fractional_scale: None,
        }
    }

    pub(super) fn fallback() -> Self {
        Self {
            name: None,
            description: String::new(),
            physical_size: (0, 0),
            logical_size: None,
            scale: 1,
            fractional_scale: None,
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
    pub(crate) fn has_overrides(&self) -> bool {
        self.size.is_some()
            || self.margin.is_some()
            || self.anchor.is_some()
            || self.layer.is_some()
            || self.exclusive_zone.is_some()
            || self.keyboard.is_some()
            || self.input_region.is_some()
    }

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

impl LayerSettings {
    fn new(
        namespace: String,
        layer: Layer,
        anchor: Anchor,
        size: (u32, u32),
        exclusive_zone: i32,
        margin: Margin,
        keyboard: KeyboardInteractivity,
        input_region: InputRegion,
        output: OutputSelector,
    ) -> Self {
        Self {
            namespace,
            layer,
            anchor,
            size,
            exclusive_zone,
            margin,
            keyboard,
            input_region,
            output,
        }
    }
}

/// settings for a single layer surface
///
/// `make_context` receives the input proxy and task scope and returns the application and its
/// context, like the `init` closure of the window driver. `output_settings` receives the output
/// the surface is placed on and returns the settings for it, applied before the first `build`.
/// a reconnected output reuses the recycled app, context and executor and keeps the layer
/// settings its surface had when it closed.
///
/// when the output's mode, scale or transform changes, or the compositor reports a new
/// fractional scale for the surface, `output_settings` runs again with the updated
/// [`LayerOutput`] and its `Some` fields are applied on top of the current settings, so
/// runtime changes made through `LayerControl` to those fields are overridden. it is not
/// re-run before the first configure.
///
/// with [`OutputSelector::Default`] the output is not known when the surface is created, so the
/// surface starts as a 1x1 placeholder in the top-left corner. blank frames are presented until
/// the compositor reports the output, then `output_settings` runs and the final size is applied.
/// the application's first `build` runs after that, so `LayerControl::output` is set by then.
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

impl<F, S> LayerConfig<F, S> {
    fn settings(&self) -> LayerSettings {
        LayerSettings::new(
            self.namespace.clone(),
            self.layer,
            self.anchor,
            self.size,
            self.exclusive_zone,
            self.margin,
            self.keyboard,
            self.input_region.clone(),
            self.output.clone(),
        )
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
    /// creates the application and context for each output, including outputs connected while
    /// running and reconnected outputs; it receives the output, the input proxy and the task scope
    pub make_context: F,
    /// returns the settings for each output's layer, applied before the output's first `build`
    /// and again when the output's mode, scale or transform changes or a new fractional scale
    /// is reported; see [`LayerConfig`]
    pub output_settings: S,
}

impl<F, S> LayerMultiConfig<F, S> {
    fn settings(&self) -> LayerSettings {
        LayerSettings::new(
            self.namespace.clone(),
            self.layer,
            self.anchor,
            self.size,
            self.exclusive_zone,
            self.margin,
            self.keyboard,
            self.input_region.clone(),
            self.output.clone(),
        )
    }
}

/// owns a running layer surface and drives one event loop iteration at a time
pub struct LayerSession<A: Application<Graphics = crate::wgpu::Backend>> {
    state: state::State<A>,
}

impl<A: Application<Graphics = crate::wgpu::Backend>> LayerSession<A> {
    /// connects to the compositor and creates the layer surface
    pub fn new<F, S>(config: LayerConfig<F, S>) -> Result<Self, RunError>
    where
        F: FnOnce(EventLoopProxy<A::Input>, TaskScope<A>) -> (A, A::Context) + 'static,
        S: FnMut(&LayerOutput) -> LayerSettingsOverrides + 'static,
    {
        if !matches!(config.output, OutputSelector::Default | OutputSelector::Name(_)) {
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
                    output_settings: Box::new(config.output_settings),
                },
            )?,
        })
    }

    /// creates one layer surface per selected output
    pub fn new_multi<F, S>(config: LayerMultiConfig<F, S>) -> Result<Self, RunError>
    where
        F: FnMut(&LayerOutput, EventLoopProxy<A::Input>, TaskScope<A>) -> (A, A::Context) + 'static,
        S: FnMut(&LayerOutput) -> LayerSettingsOverrides + 'static,
    {
        if !matches!(config.output, OutputSelector::Names(_) | OutputSelector::All) {
            return Err(RunError::Wayland(
                "run_layer_multi needs Names or All; use run_layer for Default or Name".into(),
            ));
        }
        let settings = config.settings();
        Ok(Self {
            state: state::State::new(
                settings,
                state::ContextSource::Multi {
                    make_context: Box::new(config.make_context),
                    output_settings: Box::new(config.output_settings),
                },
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
    F: FnOnce(EventLoopProxy<A::Input>, TaskScope<A>) -> (A, A::Context) + 'static,
    S: FnMut(&LayerOutput) -> LayerSettingsOverrides + 'static,
{
    let mut session = LayerSession::<A>::new(config)?;
    while session.pump(None)? {}
    Ok(())
}

/// runs one layer surface per selected output until the session ends
///
/// outputs may disconnect and reconnect; a surface is created again for each output that
/// comes back, with the layer settings it had when it closed. `output_settings` runs again and
/// its `Some` fields are applied on top of those settings; it also runs again when an output's
/// mode, scale or transform changes or a new fractional scale is reported
pub fn run_layer_multi<A, F, S>(config: LayerMultiConfig<F, S>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
    F: FnMut(&LayerOutput, EventLoopProxy<A::Input>, TaskScope<A>) -> (A, A::Context) + 'static,
    S: FnMut(&LayerOutput) -> LayerSettingsOverrides + 'static,
{
    let mut session = LayerSession::<A>::new_multi(config)?;
    while session.pump(None)? {}
    Ok(())
}
