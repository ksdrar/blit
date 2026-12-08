#[path = "desktop_demo_common.rs"]
mod common;

use blit_desktop::{
    layer::{
        Anchor as LayerAnchor, KeyboardInteractivity, Layer, LayerConfig, LayerOutput, LayerWindow, Margin,
        OutputSelector, run_layer,
    },
    wgpu::{self, AlphaPreference},
};
use blit_gui::color::Color;
use common::{App, DesktopContext, text_backend};

fn main() {
    let config = wgpu::Config {
        clear_color: Color::TRANSPARENT,
        ..wgpu::Config::default()
    };
    let graphics = wgpu::Backend::new(text_backend(), config).alpha(AlphaPreference::PreMultiplied);
    run_layer::<App, _>(LayerConfig {
        make_context: |_output: &LayerOutput| LayerWindow::new(DesktopContext::new(graphics)),
        namespace: "blit-desktop-layer".into(),
        // full-screen overlay, like the overlay mode of layer-demo
        layer: Layer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
        size: (0, 0),
        exclusive_zone: 0,
        margin: Margin::default(),
        keyboard: KeyboardInteractivity::Exclusive,
        output: OutputSelector::Default,
    })
    .unwrap();
}
