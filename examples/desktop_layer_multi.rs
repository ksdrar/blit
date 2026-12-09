#[path = "desktop_demo_common.rs"]
mod common;

use blit_desktop::{
    layer::{
        Anchor as LayerAnchor, InputRegion, KeyboardInteractivity, Layer, LayerMultiConfig, LayerOutput,
        LayerSettingsOverrides, Margin, OutputSelector, run_layer_multi,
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
        input_region: InputRegion::All,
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
                // a 2560x40 bar that only takes input on itself
                Some("HDMI-A-1") => LayerSettingsOverrides::default()
                    .size(2560, 40)
                    .input_region(InputRegion::rect(0, 0, 2560, 40)),
                Some("eDP-1") => LayerSettingsOverrides::default().size(0, 28),
                _ => LayerSettingsOverrides::default(),
            }
        },
    })
    .unwrap();
}
