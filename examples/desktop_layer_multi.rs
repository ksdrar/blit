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
        layer: Layer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
        size: (0, 0),
        exclusive_zone: 0,
        margin: Margin::default(),
        keyboard: KeyboardInteractivity::OnDemand,
        input_region: InputRegion::All,
        output: OutputSelector::All,
        make_context: |_output: &LayerOutput, _, _| {
            let config = wgpu::Config {
                clear_color: Color::TRANSPARENT,
                ..Default::default()
            };
            let graphics = wgpu::Backend::new_pending(text_backend(), config).alpha(AlphaPreference::PreMultiplied);
            (App::default(), DesktopContext::new_detached(graphics))
        },
        output_settings: |output: &LayerOutput| {
            if let Some(name) = &output.name {
                eprintln!("layer on {name}");
            }
            match output.name.as_deref() {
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
