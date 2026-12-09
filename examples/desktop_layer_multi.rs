#[path = "desktop_demo_common.rs"]
mod common;

use blit_desktop::{
    layer::{
        Anchor as LayerAnchor, KeyboardInteractivity, Layer, LayerMultiConfig, LayerOutput, Margin,
        OutputLayerSettings, OutputSelector, run_layer_multi,
    },
    wgpu::{self, AlphaPreference},
};
use blit_gui::color::Color;
use common::{App, DesktopContext, text_backend};

fn main() {
    run_layer_multi::<App, _, _>(LayerMultiConfig {
        namespace: "blit-desktop-layer-multi".into(),
        // full-screen overlay on every connected output
        layer: Layer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
        size: (0, 0),
        exclusive_zone: 0,
        margin: Margin::default(),
        keyboard: KeyboardInteractivity::Exclusive,
        output: OutputSelector::All,
        make_context: |_output: &LayerOutput| {
            let config = wgpu::Config {
                clear_color: Color::TRANSPARENT,
                ..wgpu::Config::default()
            };
            let graphics = wgpu::Backend::new(text_backend(), config).alpha(AlphaPreference::PreMultiplied);
            DesktopContext::new(graphics)
        },
        output_settings: |output: &LayerOutput| {
            if let Some(name) = &output.name {
                eprintln!("layer on {name}");
            }
            match output.name.as_deref() {
                Some("HDMI-A-1") => OutputLayerSettings {
                    size: Some((2560, 40)),
                    ..Default::default()
                },
                Some("eDP-1") => OutputLayerSettings {
                    size: Some((0, 28)),
                    ..Default::default()
                },
                _ => OutputLayerSettings::default(),
            }
        },
    })
    .unwrap();
}
