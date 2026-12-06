#[path = "desktop_demo_common.rs"]
mod common;

use blit_desktop::{
    layer::{
        Anchor as LayerAnchor, KeyboardInteractivity, Layer, LayerMultiConfig, LayerWindow, Margin, OutputSelector,
        run_layer_multi,
    },
    wgpu::{self, AlphaPreference},
};
use blit_gui::color::Color;
use common::{App, DesktopContext, text_backend};

fn main() {
    run_layer_multi::<App, _>(LayerMultiConfig {
        namespace: "blit-desktop-layer-multi".into(),
        // full-screen overlay on every connected output
        layer: Layer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
        size: (0, 0),
        exclusive_zone: 0,
        margin: Margin::default(),
        keyboard: KeyboardInteractivity::Exclusive,
        output: OutputSelector::All,
        make_context: |output: &blit_desktop::layer::LayerOutput| {
            if let Some(name) = &output.name {
                eprintln!("layer on {name}");
            }
            let config = wgpu::Config {
                clear_color: Color::TRANSPARENT,
                ..wgpu::Config::default()
            };
            let graphics = wgpu::Backend::new(text_backend(), config).alpha(AlphaPreference::PreMultiplied);
            let mut window = LayerWindow::new(DesktopContext::new(graphics));
            if let Some(name) = &output.name {
                window = match name.as_str() {
                    "HDMI-A-1" => window.size(2560, 40),
                    "eDP-1" => window.size(0, 28),
                    _ => window,
                };
            }
            window
        },
    })
    .unwrap();
}
