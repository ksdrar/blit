#[path = "desktop_demo_common.rs"]
mod common;

#[cfg(not(feature = "wgpu"))]
use blit_desktop::cpu;
#[cfg(feature = "wgpu")]
use blit_desktop::wgpu;
use blit_desktop::{Config, WindowAttributes, winit::dpi::LogicalSize};
use common::{App, DesktopContext, text_backend};

fn main() {
    #[cfg(not(feature = "wgpu"))]
    let graphics = cpu::Backend::new(text_backend(), cpu::Config::default());
    #[cfg(feature = "wgpu")]
    let graphics = wgpu::Backend::new(text_backend(), wgpu::Config::default());
    blit_desktop::run::<App>(Config {
        window: WindowAttributes::default()
            .with_title("blit / demo")
            .with_inner_size(LogicalSize::new(1120, 800)),
        context: DesktopContext::new(graphics),
    })
    .unwrap();
}
