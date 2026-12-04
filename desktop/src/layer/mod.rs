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

/// a zero dimension requires both opposite anchors, otherwise the compositor rejects the surface
/// with a protocol error. Fail early with the reason instead of letting that happen.
pub(super) fn validate_size(size: (u32, u32), anchor: Anchor) {
    if size.0 == 0 && !anchor.contains(Anchor::LEFT | Anchor::RIGHT) {
        panic!(
            "layer width is 0 but both LEFT and RIGHT anchors are not set: \
             zwlr_layer_surface_v1 requires opposite anchors on an axis when its size is 0; \
             set an explicit width or anchor both LEFT and RIGHT"
        );
    }
    if size.1 == 0 && !anchor.contains(Anchor::TOP | Anchor::BOTTOM) {
        panic!(
            "layer height is 0 but both TOP and BOTTOM anchors are not set: \
             zwlr_layer_surface_v1 requires opposite anchors on an axis when its size is 0; \
             set an explicit height or anchor both TOP and BOTTOM"
        );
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
    Name(String),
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

/// owns a running layer surface and drives one event loop iteration at a time
pub struct LayerSession<A: Application<Graphics = crate::wgpu::Backend>> {
    state: state::State<A>,
}

impl<A: Application<Graphics = crate::wgpu::Backend>> LayerSession<A> {
    /// connects to the compositor and creates the layer surface
    pub fn new(config: LayerConfig<A::Context>) -> Result<Self, RunError> {
        Ok(Self {
            state: state::State::new(config)?,
        })
    }

    /// waits for and handles one event loop iteration
    /// returns false when the application exits
    pub fn pump(&mut self, timeout: Option<Duration>) -> Result<bool, RunError> {
        self.state.pump(timeout)
    }
}

/// runs a layer surface until the compositor closes it or the application quits
pub fn run_layer<A>(config: LayerConfig<A::Context>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>,
{
    let mut session = LayerSession::<A>::new(config)?;
    while session.pump(None)? {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Anchor, validate_size};

    #[test]
    fn zero_size_with_opposite_anchors_is_valid() {
        validate_size((0, 32), Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
        validate_size((0, 0), Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT);
        validate_size((420, 160), Anchor::empty());
    }

    #[test]
    #[should_panic(expected = "both LEFT and RIGHT anchors are not set")]
    fn zero_width_without_both_horizontal_anchors_panics() {
        validate_size((0, 32), Anchor::TOP | Anchor::LEFT);
    }

    #[test]
    #[should_panic(expected = "both TOP and BOTTOM anchors are not set")]
    fn zero_height_without_both_vertical_anchors_panics() {
        validate_size((420, 0), Anchor::TOP | Anchor::LEFT);
    }
}
