#[path = "desktop_demo_common.rs"]
mod common;

use blit_desktop::{
    layer::{
        Anchor as LayerAnchor, InputRegion, KeyboardInteractivity, Layer, LayerConfig, LayerOutput,
        LayerSettingsOverrides, Margin, OutputSelector, run_layer,
    },
    wgpu::{self, AlphaPreference},
};
use blit_gui::color::Color;
use common::{App, DesktopContext, text_backend};

fn main() {
    let config = wgpu::Config {
        clear_color: Color::TRANSPARENT,
        ..Default::default()
    };
    let graphics = wgpu::Backend::new_pending(text_backend(), config).alpha(AlphaPreference::PreMultiplied);
    run_layer::<App, _, _>(LayerConfig {
        make_context: |_, _| (App::default(), DesktopContext::new_detached(graphics)),
        output_settings: |_output: &LayerOutput| LayerSettingsOverrides::default(),
        namespace: "blit-desktop-layer".into(),
        layer: Layer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
        size: (0, 0),
        exclusive_zone: 0,
        margin: Margin::default(),
        keyboard: KeyboardInteractivity::OnDemand,
        input_region: InputRegion::All,
        output: OutputSelector::Default,
    })
    .unwrap();
}
