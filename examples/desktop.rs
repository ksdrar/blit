#[path = "desktop_demo_common.rs"]
mod common;

#[cfg(not(feature = "wgpu"))]
use blit_desktop::cpu;
#[cfg(feature = "wgpu")]
use blit_desktop::wgpu;
use blit_desktop::winit::{dpi::LogicalSize, window::WindowAttributes};
use common::{App, DesktopContext, text_backend};

fn main() {
    blit_desktop::run(
        WindowAttributes::default()
            .with_title("blit / demo")
            .with_inner_size(LogicalSize::new(1120, 800)),
        |_, _, window| {
            #[cfg(not(feature = "wgpu"))]
            let graphics = cpu::Backend::new(window.clone(), text_backend(), cpu::Config::default())?;
            #[cfg(feature = "wgpu")]
            let graphics = wgpu::Backend::new(window.clone(), text_backend(), wgpu::Config::default())?;
            let mut context = DesktopContext::new(window, graphics);
            context.profiler.set_enabled(true);
            Ok((App::default(), context))
        },
    )
    .unwrap();
}
