PLAN: wayland layer-shell support for blit-desktop (wgpu only)

Status: not started. This file is the source of truth for the work. Tick checkboxes as tasks complete and record deviations in the decision log at the bottom.

0. How to work through this plan (read first)
Work strictly in task order (T0.1, T0.2, ...). Each task lists depends on, the files to touch, what to do, and acceptance criteria. Do not start a task until its dependencies are done and verified.
Before any change, record a baseline by running every command in section 3 and saving which ones already fail in the Baseline table in section 3. A failing baseline command is not your responsibility, but you must not make it worse.
Commit once per task with the message desktop: <task id> <short summary>. Keep each commit buildable.
Do not guess dependency APIs. Versions and method names below were written from memory of the crates; confirm them against the docs or the source in ~/.cargo/registry before relying on them. If one differs, adapt and note it in the decision log.
Do not refactor anything not listed here. Do not change the public API of blit-desktop except where a task says so.
Match the repo style: edition 2024, rustfmt.toml as committed, workspace clippy lints, lowercase doc/comments without trailing periods (see desktop/src/lib.rs).
Stop and ask the human (do not improvise) if: a task requires changing crates outside desktop/ and examples/ beyond what is listed; a dependency version conflict cannot be resolved with feature flags; or the Phase 0 refactor changes behaviour of the existing winit path.
1. Goal and non-goals

Goal: let a blit Application run as a wayland layer-shell surface (bars, overlays, launchers, wallpapers) using the existing wgpu renderer, build/layout/paint loop, input model and executor.

Non-goals:

CPU/softbuffer rendering for layer surfaces. Layer shell is wgpu-only and must be impossible to select with the CPU backend (enforced by types, see T1.1).
macOS or X11 behaviour changes.
Mixing a layer surface and a normal window in one process/session.
xdg_popup children, session-lock, input-method, or multi-surface apps (keep the design amenable, but do not build them).
Changing blit core, blit-gui, blit-widget or the renderer crates, except the small alpha-mode change in desktop/src/wgpu.rs (T3.3).
2. Verified facts about the current code

Repo layout (workspace members): blit, desktop, examples, executor, gui, gui/widget, gui/cpu, gui/gpu, gui/text-parley, profile, tui, util, widget. All work happens in desktop/ and examples/ plus flake.nix, README.md, a script, and Cargo.lock (T1.1 adds dependencies).

desktop/ (about 1.5k LOC) is the only crate touching windowing:

file	role
src/lib.rs	public API: Config, GraphicsBackend trait, EventLoopProxy, Application trait, RunError; re-exports winit
src/event_loop.rs	winit ApplicationHandler, Runner, Active, redraw(), input translation, Session::pump
src/context.rs	DesktopContext<G> (holds window: Option<Arc<Window>>, set_title)
src/cpu.rs	softbuffer backend (not touched functionally)
src/wgpu.rs	wgpu backend; BACKENDS = VULKAN on linux
src/clipboard.rs	smithay-clipboard from the raw wl_display pointer; holds Arc<Window> as keep-alive

Facts that drive the design:

Only examples/desktop.rs and desktop/ reference winit. blit_desktop::winit is publicly re-exported and must stay.
Winit 0.30 cannot create layer surfaces: it assigns xdg_toplevel to every surface and a wl_surface role cannot change. So layer shell needs a second driver that talks to wayland directly (sctk + calloop).
GraphicsBackend::resume(&mut self, window: Arc<winit::window::Window>) is the seam. wgpu uses create_surface(window.clone()), window.inner_size(), window.request_redraw(), window.pre_present_notify(). softbuffer needs the same handles.
The wgpu Lost recovery path calls create_surface(active.window.clone()) again, so the host must be an Arc.
wgpu backend uses surface.get_default_config(...) (alpha mode is whatever the surface lists first, usually opaque) and PresentMode default (Fifo). On wayland the Vulkan WSI does not reliably pace presents on its own: winit's pre_present_notify requests a wl_surface.frame callback and withholds RedrawRequested until it fires. The layer driver must do the same (see T1.2 decision log entry). Timeout/Occluded from get_current_texture already return Ok(false).
The renderer premultiplies its clear color with premultiplied(config.clear_color, 1.0) (gui/gpu/src/pipeline.rs:295): the second argument is opacity, and with 1.0 the color alpha passes through unchanged, so Color::TRANSPARENT clears to [0, 0, 0, 0]. A transparent surface still needs CompositeAlphaMode::PreMultiplied and a clear color with alpha 0 (T3.3).
The Vulkan WSI does not set the wayland buffer scale. Winit does it for its own windows, so the layer driver must set wl_surface.set_buffer_scale or use wp_viewport.
The winit path does not let blit-desktop set a cursor, but winit itself installs a default themed arrow on pointer enter (winit's wayland pointer handler). A layer surface gets no cursor from the compositor, so the layer driver must replicate that default (T2.4).
raw-window-handle 0.6.2 implements HasWindowHandle and HasDisplayHandle for Arc<H> where H: ?Sized, softbuffer 0.4.8 only requires those traits, and wgpu 30 accepts Arc<dyn SurfaceHost> via Into<SurfaceTarget>. No SurfaceTargetUnsafe fallback is expected.
smithay-client-toolkit 0.20.0 (already in the lock via smithay-clipboard) provides the wlr layer helper, keyboard repeat and cursor-shape support in its default features; 0.21.1 is the current crates.io release but would duplicate sctk in the graph. Both wayland-backend/client_system (smithay-clipboard, winit) and wayland-backend/dlopen (winit's wayland-dlopen) are already enabled in the existing lockfile.
The repo has no CI config (.github absent). Do not add one. A local smoke script is enough.
.cargo/config.toml sets target-cpu=native; irrelevant here.
flake.nix already exports wayland, libxkbcommon, vulkan-loader in LD_LIBRARY_PATH and sets VK_ADD_DRIVER_FILES to mesa's icd.d (which contains lavapipe).
3. Verification commands

Run from the repo root, inside nix develop if available. Record baseline first.

cargo fmt --all -- --check
cargo clippy --workspace --all-targets
cargo test --workspace
cargo check -p blit-desktop --no-default-features --features cpu
cargo check -p blit-desktop --no-default-features --features wgpu
cargo check -p blit-desktop --no-default-features --features wgpu,layer-shell      # from T1.1 on
cargo build -p blit-demo --no-default-features --features cpu  --example desktop-demo
cargo build -p blit-demo --no-default-features --features wgpu --example desktop-demo
cargo build -p blit-demo --no-default-features --features layer-shell --example layer-demo   # from T4.2 on

Notes: the README already uses --features wgpu (README.md:26), matching examples/Cargo.toml; there is no gpu/wgpu inconsistency to fix. If a macOS target toolchain is installed, also run cargo check -p blit-desktop --no-default-features --features wgpu --target aarch64-apple-darwin after each phase to confirm all layer code is cfg-gated away. Do not pass layer-shell to that check: it is deliberately gated with compile_error! on non-linux.

Baseline (recorded 2026-12-04, before any change):

command	baseline	result after work
cargo fmt --all -- --check	fail — pre-existing diff in tui/src/widgets/text_input.rs (unrelated crate; left untouched)	not made worse; changed .rs files formatted with rustfmt directly
cargo clippy --workspace --all-targets	fail — BLIT_TEST_FONT unset	pass with BLIT_TEST_FONT set
cargo test --workspace	fail — BLIT_TEST_FONT unset; with a substitute font, pre-existing failure in blit-text-parley measurement_and_carets_follow_layout	unchanged; no new failures
cargo check -p blit-desktop --no-default-features --features cpu	pass	pass
cargo check -p blit-desktop --no-default-features --features wgpu	pass	pass
cargo build -p blit-demo --no-default-features --features cpu --example desktop-demo	fail — BLIT_TEST_FONT unset	pass with BLIT_TEST_FONT set
cargo build -p blit-demo --no-default-features --features wgpu --example desktop-demo	fail — BLIT_TEST_FONT unset	pass with BLIT_TEST_FONT set
cargo check -p blit-desktop --no-default-features --features wgpu,layer-shell	n/a (new)	pass
cargo build -p blit-demo --no-default-features --features layer-shell --example layer-demo	n/a (new)	pass
cargo build -p blit-demo --no-default-features --features layer-shell --example layer-smoke	n/a (new)	pass
cargo build -p blit-demo --no-default-features --features layer-shell --example desktop-layer-demo	n/a (new)	pass
cargo doc -p blit-desktop --no-default-features --features wgpu,layer-shell --no-deps	n/a (new)	pass, no warnings

Manual/visual checks need a real wayland session. If none is available, say so in the decision log rather than claiming success.

4. Target design (summary)
Application (unchanged)
   |
 Core<A>            platform-neutral frame driver (new, extracted from event_loop.rs)
   |-- winit adapter   (existing Runner, thinned out)
   `-- layer adapter   (new, desktop/src/layer/, feature = "layer-shell", linux only)
         sctk + calloop + zwlr_layer_shell_v1
   |
 GraphicsBackend::resume(Arc<dyn SurfaceHost>)   (cpu.rs, wgpu.rs)

Public additions (all behind the feature):

blit_desktop::layer::{run_layer, LayerSession, LayerConfig, Layer, Anchor, Margin, KeyboardInteractivity, OutputSelector, LayerControl}
DesktopContext::layer(&mut self) -> Option<&mut LayerControl>
wgpu::Backend::alpha(AlphaPreference) builder (T3.3)
RunError gains wayland/layer-shell variants (mark #[non_exhaustive]; the crate is 0.1.0, so a breaking change is acceptable)

Enforcement of wgpu-only:

rust
pub fn run_layer<A>(config: LayerConfig<A::Context>) -> Result<(), RunError>
where
    A: Application<Graphics = crate::wgpu::Backend>;

The feature is declared as layer-shell = ["wgpu", ...]. Inside desktop/src/layer/, refer to the local module as crate::wgpu and to the external crate as ::wgpu (the module name shadows the crate name at the crate root).

Phase 0: refactor the seams (no behaviour change)

Exit criterion for the phase: cpu and wgpu builds of desktop-demo behave exactly as before; all baseline-passing commands still pass.

T0.1 introduce SurfaceHost

Depends on: none. Files: desktop/src/lib.rs, new desktop/src/host.rs, desktop/src/cpu.rs, desktop/src/wgpu.rs.

[x] Add in host.rs (re-exported crate-internally, public only if needed by GraphicsBackend):
rust
pub trait SurfaceHost: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static {
    fn physical_size(&self) -> PhysicalSize<u32>;
    fn scale_factor(&self) -> f64;
    fn request_redraw(&self);
    fn pre_present_notify(&self) {}
    /// returns whether the host has a title to set
    fn set_title(&self, _title: &str) -> bool { false }
}

Use winit::raw_window_handle and winit::dpi::PhysicalSize so no new dependency is needed.

[x] impl SurfaceHost for winit::window::Window forwarding inner_size, scale_factor, request_redraw, pre_present_notify, set_title (returns true).
[x] Change GraphicsBackend::resume to fn resume(&mut self, host: Arc<dyn SurfaceHost>) -> Result<(), GraphicsError>.
[x] wgpu.rs: replace Arc<Window> with Arc<dyn SurfaceHost> in Active and resume; use host.physical_size(); the Lost path clones the host. create_surface(host.clone()) must compile, since Arc<H: ?Sized> implements the raw-window-handle traits and wgpu accepts that; if wgpu 30 needs SurfaceTargetUnsafe, use it with the raw handles and note it.
[x] cpu.rs: mechanical type change only (Surface<Arc<dyn SurfaceHost>, Arc<dyn SurfaceHost>>, pre_present_notify via host). No new behaviour.

Acceptance: both feature builds compile; desktop-demo runs unchanged (manual check if a session is available).

T0.2 abstract the waker/proxy

Depends on: T0.1. Files: desktop/src/lib.rs, desktop/src/event_loop.rs.

[x] Introduce pub(crate) enum Waker<T> { Winit(winit::event_loop::EventLoopProxy<Event<T>>) } (the layer variant is added in T1.3) with send(&self, Event<T>) -> Result<(), Event<T>>.
[x] EventLoopProxy<T> wraps Waker<T> instead of the winit proxy. Public methods (send_event, Clone) unchanged. LocalExecutor wake closure and clipboard paste use Waker.

Acceptance: compiles; public API of EventLoopProxy is unchanged.

T0.3 extract Core<A>

Depends on: T0.1, T0.2. Files: new desktop/src/core.rs, desktop/src/event_loop.rs.

[x] Create pub(crate) struct Core<A: Application> holding what Active holds today (app, executor, context, stages, tree, host: Arc<dyn SurfaceHost>, ui_scale, render_deferred, occluded, suspended) plus what Runner holds that is platform-neutral (inputs, modifiers, started_at, waker: Waker<A::Input>). The waker is needed by redraw for clipboard.request_paste and by user-event handling.
[x] Move over unchanged in behaviour: scale() (using host.scale_factor() * ui_scale), resize, push_text, push_input (with MouseMove and Scroll coalescing), cancel_inputs, redraw (return Result<Flow, RunError> with Flow::{Continue, Quit} instead of calling event_loop.exit()), user_event-style handling for Event::{Input, TasksReady, Paste}. The winit adapter maps Flow::Quit and Err to the existing runner.error + event_loop.exit path; the layer adapter returns them from pump.
[x] Replace about_to_wait with fn next_wake(&self) -> Wake where Wake::{Idle, Redraw, Until(Instant)} reproduces the existing logic exactly (render deferred -> Idle; pending redraw, due timer or queued inputs -> Redraw; else future timer -> Until; else Idle).
[x] The winit Runner keeps winit-specific state only (cursor in physical pixels, error, winit event translation including the key table and logical_position) and calls into Core. Keep Session and run signatures identical.
[x] Keep the Ctrl +/- ui-scale shortcut in the translation layer for both drivers via a Core::handle_scale_shortcut(&Key, Modifiers, pressed) helper so the layer driver can reuse it.

Acceptance: line-by-line behavioural equivalence for redraw gating (inputs empty + no pending redraw + no due timer + no pending paste => return early). Winit tests/examples unchanged.

T0.4 DesktopContext and clipboard decoupling

Depends on: T0.1. Files: desktop/src/context.rs, desktop/src/clipboard.rs, desktop/src/event_loop.rs.

[x] Replace window: Option<Arc<Window>> with host: Option<Arc<dyn SurfaceHost>>. set_title keeps its public signature and delegates to SurfaceHost::set_title.
[x] Clipboard::new(host: Arc<dyn SurfaceHost>) reads the wayland display pointer from host.display_handle(); the stored Arc<dyn SurfaceHost> is the keep-alive (field order comment about drop order stays). The macOS impl takes the same argument and ignores it.

Acceptance: copy/paste still work in desktop-demo on wayland (manual); macOS cfg still compiles by inspection (or via the optional target check).

Phase 1: minimal layer surface (wgpu)

Exit criterion: layer-demo shows a static bar on sway that configures, renders, and exits cleanly on closed.

T1.1 feature, dependencies, skeleton

Depends on: Phase 0. Files: desktop/Cargo.toml, desktop/src/lib.rs, new desktop/src/layer/mod.rs.

[x] In [target.'cfg(target_os = "linux")'.dependencies] add optional deps:
smithay-client-toolkit = { version = "0.20", default-features = true } — reuse the version already in Cargo.lock via smithay-clipboard 0.7.3. It provides calloop, wayland-client and wayland-protocols re-exports under smithay_client_toolkit::reexports, xkb keyboard, layer shell helper and cursor-shape support in its default features. crates.io has 0.21.1, but taking it would duplicate sctk (and add wayland-protocols-experimental@20251230) for no API benefit; if 0.20 proves insufficient, upgrade and record the lockfile churn in the decision log.
wayland-backend = { version = "0.3", features = ["client_system"] } (needed for the sys client Backend::display_ptr() method). Note client_system is already enabled transitively by smithay-clipboard and winit, and dlopen is already enabled by winit's wayland-dlopen feature, so there is no feature conflict to resolve.
[x] Feature: layer-shell = ["wgpu", "dep:smithay-client-toolkit", "dep:wayland-backend"]. Accept that Cargo.lock will gain the direct sctk dep; no other workspace crate changes.
[x] In lib.rs: #[cfg(all(feature = "layer-shell", not(target_os = "linux")))] compile_error!("layer-shell requires linux"); and #[cfg(feature = "layer-shell")] pub mod layer;.
[x] layer/mod.rs: define own public types so sctk is not in the public API: Layer {Background, Bottom, Top, Overlay}, Anchor (bitflag-style struct with TOP|BOTTOM|LEFT|RIGHT consts), Margin {top,right,bottom,left: i32}, KeyboardInteractivity {None, OnDemand, Exclusive}, OutputSelector {Default, Name(String)}, and
rust
pub struct LayerConfig<C> {
    pub context: C,
    pub namespace: String,
    pub layer: Layer,
    pub anchor: Anchor,
    pub size: (u32, u32),          // 0 on an axis = let the compositor decide (needs both anchors on that axis)
    pub exclusive_zone: i32,
    pub margin: Margin,
    pub keyboard: KeyboardInteractivity,
    pub output: OutputSelector,
}
[x] run_layer and LayerSession<A> (new, pump(Option<Duration>) -> Result<bool, RunError>) with the wgpu-only bound from section 4. Stubs returning todo!() are fine at this task.
[x] Add RunError variants Wayland(String) and LayerShellUnavailable; mark the enum #[non_exhaustive]; update Display.

Acceptance: cargo check -p blit-desktop --no-default-features --features wgpu,layer-shell passes; with --features cpu,layer-shell it still resolves (wgpu is pulled in by the feature) but no CPU path exists for layer.

T1.2 layer host (raw handles)

Depends on: T1.1. Files: new desktop/src/layer/host.rs.

[x] struct LayerHost { conn: wayland_client::Connection, surface: wl_surface::WlSurface, size: Mutex<PhysicalSize<u32>> (or atomics), scale: AtomicU32 (f32 bits), redraw: AtomicBool, wake: calloop ping/sender }.
[x] impl HasDisplayHandle: WaylandDisplayHandle::new(NonNull::new(conn.backend().display_ptr() as *mut _)).
[x] impl HasWindowHandle: WaylandWindowHandle::new(NonNull::new(surface.id().as_ptr() as *mut _)). Confirm both calls exist with the client_system feature.
[x] impl SurfaceHost: physical_size, scale_factor, request_redraw (sets the flag and pings calloop), pre_present_notify no-op, set_title default false.
[x] The host owns a Connection clone so the display outlives wgpu and the clipboard.
[x] Drop-order rule (document it in a comment): on exit or closed, call graphics.suspend() (drops the wgpu surface) before the WlSurface/LayerSurface are destroyed.

Acceptance: unit-level compile; no runtime check yet.

T1.3 event loop, state, configure handshake

Depends on: T1.1, T1.2. Files: new desktop/src/layer/state.rs, desktop/src/layer/mod.rs, desktop/src/core.rs (add layer Waker variant).

[x] Add Waker::Layer(calloop::channel::Sender<Event<T>>).
[x] State struct implementing sctk handlers (CompositorHandler, OutputHandler, LayerShellHandler, SeatHandler, ProvidesRegistryState) with delegate_*! macros. Bind compositor, LayerShell (error LayerShellUnavailable if the global is missing), outputs and seat.
[x] Setup order: connect -> registry init -> create wl_surface -> create_layer_surface(qh, surface, layer, namespace, output) -> set anchor, size, exclusive zone, margin, keyboard interactivity -> initial commit() with no buffer. Do not touch wgpu yet.
[x] On the first configure: ack (sctk does this when you handle it), compute size, then construct Core<A> exactly as the winit resumed does (register profiler stages and graphics.register_profiler before A::new, create LayerHost, graphics.resume(host), set_scale, Clipboard::new, DesktopContext.host, LocalExecutor, A::new, initial resize). Equivalent of winit's Pending -> Active transition, so keep a Pending | Active enum.
[x] Later configure events: update host size and call core.resize. closed: set exit, run the drop-order rule from T1.2.
[x] Loop: register the wayland queue with calloop (calloop_wayland_source), a calloop::channel for Event<T> (feeds Core as in the winit user_event), and a ping for redraw requests. Per iteration: event_loop.dispatch(timeout, &mut state), then if host redraw flag is set (or core.next_wake() == Wake::Redraw) call core.redraw(); timeout derives from core.next_wake(): Idle -> None, Redraw -> Some(0), Until(t) -> Some(t - now). Implement both entry points on this single path: run_layer is a loop calling LayerSession::pump until it returns false, mirroring run/Session::pump.
[x] EventLoopProxy for the application is created from the calloop sender before A::new.

Acceptance: running a trivial app on sway (headless is fine, see T4.1) prints the configured size, presents at least one frame, and exits with code 0 when the layer surface is closed or when the app sets context.quit.

T1.4 minimal demo

Depends on: T1.3. Files: examples/Cargo.toml, new examples/layer.rs.

[x] Features: layer-shell = ["wgpu", "blit-desktop/layer-shell"].
[x] [[example]] name = "layer-demo" path = "layer.rs" required-features = ["layer-shell"].
[x] A top bar: anchor TOP|LEFT|RIGHT, size (0, 32), exclusive zone 32, layer Top, keyboard None, with a text label and a rectangle. Build the graphics exactly like examples/desktop.rs does for wgpu.

Acceptance: renders a solid bar on sway.

Phase 2: input

Exit criterion: the layer-demo launcher variant (T4.2) is fully usable with mouse and keyboard; scroll direction matches the winit path.

T2.1 pointer

Depends on: T1.3. Files: new desktop/src/layer/input.rs.

[x] Implement sctk PointerHandler. Wayland pointer positions are surface-local coordinates, already divided by the compositor scale, so do not divide by the host scale as the winit path does for physical pixels. They are still in blit's logical space only when ui_scale == 1: divide by Core::ui_scale() (equivalently Core::scale() / host.scale_factor()) so the Ctrl +/- shortcut from T0.3 stays consistent.
[x] Map enter/motion -> Input::MouseMove; leave -> Input::MouseLeave (also cancel semantics as in winit); button press/release -> MouseDown/MouseUp {leave: false}. Buttons from evdev codes: BTN_LEFT->Primary, BTN_RIGHT->Secondary, BTN_MIDDLE->Middle, BTN_SIDE->Back, BTN_EXTRA->Forward, other -> Other(code). Use the constants sctk exposes.
[x] Track the current pointer position for button events (the winit path caches the last CursorMoved).
[x] Axis -> Input::Scroll { position, delta, modifiers, continuous, phase }. Sign: blit's delta equals the wayland axis value (positive = down/right). This is intentional — winit negates the wayland axis in its wayland backend and blit negates winit's delta in event_loop.rs, so the two negations cancel. Divide pixel deltas by Core::ui_scale() for the same reason as pointer positions. Wheel (discrete/value120) steps are multiplied by 40.0 logical px, continuous (finger/kinetic) uses the pixel value; phase Started on the first axis event, Moved after, Ended on stop. Validate by running desktop-demo (winit) and layer-demo on the same compositor: scrolling down must move content the same way. If it does not, revisit the winit double negation and record the result.
[x] Request a redraw after each pushed input (as the winit path does with request_redraw).

Acceptance: hover, click and drag in layer-demo behave like the winit demo.

T2.2 keyboard

Depends on: T1.3. Files: desktop/src/layer/input.rs.

[x] Use sctk KeyboardHandler with repeat via get_keyboard_with_repeat and the calloop handle. Repeat callbacks push KeyInput { repeat: true }.
[x] Keysym -> blit::input::Key table (a second table next to, not replacing, the winit one): space->Character(' '), BackSpace, Delete, Left/Right/Up/Down, Return and KP_Enter->Enter, Tab and ISO_Left_Tab->Tab, Escape, Home, End, Page_Up, Page_Down, Insert, F1..F12->Function(n); printable keys -> Character(keysym.key_char()) (base character, not the control-code utf8, so Ctrl+C is Character('c') as with winit).
[x] Text input: push event.utf8 through Core::push_text only when pressed, no Ctrl, no Super (logo), no Alt, and the text has no control characters (same condition as the winit path on linux).
[x] update_modifiers -> Modifiers::new(shift, ctrl, alt, logo).
[x] Keyboard leave -> cancel_inputs(). Reuse the Ctrl +/- ui-scale shortcut helper from T0.3.

Acceptance: typing into a TextInput widget works, including repeat, backspace, arrows, shortcuts. With KeyboardInteractivity::None no key events arrive (expected).

T2.3 touch

Depends on: T1.3. Files: desktop/src/layer/input.rs.

[x] Implement sctk TouchHandler: down/motion/up/cancel -> Input::Touch { id, position, phase } with TouchPhase::{Down, Move, Up, Cancel}. blit::input uses u64 for id, so convert from sctk's id type. Wayland touch positions are surface-local: divide by Core::ui_scale() as for the pointer.

Acceptance: compiles; verified manually if touch hardware or a virtual touch device is available, otherwise noted as unverified.

T2.4 cursor (required, not optional)

Depends on: T2.1. Files: desktop/src/layer/input.rs, desktop/src/layer/state.rs.

[x] On pointer enter, set a cursor: use sctk's CursorShapeManager (wp_cursor_shape_v1, shape Default/arrow) when the global exists, otherwise fall back to sctk's themed pointer (wayland-cursor). Both are already available in sctk's default features. Either way a cursor surface must be attached with wl_pointer.set_cursor(serial, surface, x, y) on enter — the shape protocol alone does not create a cursor surface. Without this, the pointer can be invisible or stale over layer surfaces.
[x] Do not add an application-facing cursor API in this plan (the winit path has none either).

Acceptance: an arrow cursor is visible over the demo surface on sway and on a compositor with cursor-shape support.

Phase 3: scale, size, runtime control, alpha

Exit criterion: crisp rendering at scale 1, 1.5 and 2; transparent overlay works; runtime property changes apply.

T3.1 integer and fractional scale

Depends on: T1.3. Files: desktop/src/layer/state.rs, desktop/src/layer/host.rs.

[x] Integer scale: handle CompositorHandler scale changes (and preferred_buffer_scale where available); call wl_surface.set_buffer_scale(n); host physical size = logical configure size x n; update host.scale, call graphics.set_scale, then core.resize(physical).
[x] Fractional scale: if wp_fractional_scale_manager_v1 and wp_viewporter exist, bind the preferred_scale event (value / 120), use the viewport destination = logical size, buffer scale 1, physical size = round(logical x scale), and never call set_buffer_scale on that path. Use the wayland-protocols bindings re-exported by sctk unless sctk offers a helper.
[x] Mirror the winit behaviour of ScaleFactorChanged: set_scale(scale * ui_scale) then resize.

Acceptance: at scale 2 and at fractional 1.5 (sway: output * scale 1.5) text is sharp and layout fills the surface exactly.

T3.2 size 0, anchors, outputs

Depends on: T1.3. Files: desktop/src/layer/state.rs.

[x] Configure size 0 on an axis means "unspecified": use the requested size for that axis; if that is also 0, wait for a non-zero configure before creating the wgpu surface (do not call resume with a zero size; resize already ignores zero dimensions).
[x] OutputSelector::Name: match OutputInfo::name; if not found, fall back to the compositor default and log once.
[x] Output removal while running: if the surface receives closed, exit cleanly.

Acceptance: bar anchored to both left and right with width 0 spans the output; resizing or changing the output scale reconfigures without a crash.

T3.3 transparency

Depends on: T0.1. Files: desktop/src/wgpu.rs, possibly gui/gpu/src/lib.rs (read only unless required).

[x] Add pub enum AlphaPreference { Opaque /* default, current behaviour */, PreMultiplied } and Backend::alpha(self, AlphaPreference) -> Self.
[x] In both places a config is built (resume first-time path and Gpu::surface_config), after get_default_config, set config.alpha_mode = CompositeAlphaMode::PreMultiplied if requested and listed in surface.get_capabilities(..).alpha_modes; otherwise keep the default and log a warning once.
[x] Verified: premultiplied(color, opacity) multiplies rgb by opacity and passes alpha through as color.alpha * opacity, so with opacity 1.0 a RendererConfig.clear_color of Color::TRANSPARENT clears to [0, 0, 0, 0]. No renderer crate change is needed. If this turns out not to hold on a driver, report it in the decision log and ask the human before touching the renderer crate.
[x] Add a way for the demo to set RendererConfig::clear_color with alpha 0; without it the surface clears opaque even with CompositeAlphaMode::PreMultiplied, so nothing shows through. Keep the wgpu default unchanged so desktop-demo is unaffected.
[x] Optionally set the wl_surface opaque region when Opaque is chosen (compositor optimisation); skip if awkward.

Acceptance: a layer-demo mode with a semi-transparent panel shows the desktop behind it on sway; the opaque default behaves as before; the winit path is unaffected.

T3.4 runtime control

Depends on: T1.3. Files: desktop/src/layer/control.rs, desktop/src/context.rs, desktop/src/layer/state.rs.

[x] pub struct LayerControl holding a queue of requests: SetSize(u32,u32), SetAnchor(Anchor), SetMargin(Margin), SetExclusiveZone(i32), SetLayer(Layer), SetKeyboardInteractivity(KeyboardInteractivity). Public setter methods push to the queue; no wayland types are exposed.
[x] DesktopContext gets layer: Option<LayerControl> (cfg layer-shell), pub fn layer(&mut self) -> Option<&mut LayerControl>; the layer driver sets it to Some at creation, the winit driver leaves it None.
[x] Drain the queue on every driver iteration, before computing next_wake(), not only after redraw: Core::redraw early-returns when there are no inputs, pending redraw, due timer or pending paste, so a setter called from an input callback could otherwise be delayed indefinitely. Apply each request to the LayerSurface and call wl_surface.commit(). Setters must also call host.request_redraw(). Size changes take effect when the compositor sends the next configure.

Acceptance: an example action (button toggling exclusive zone or margin) visibly changes the bar position/size on sway.

Phase 4: clipboard, tests, examples, docs
T4.1 headless smoke test

Depends on: T1.4. Files: new scripts/layer-smoke.sh, new examples/layer_smoke.rs (or a flag on layer-demo), flake.nix.

[x] layer-smoke example: draws a frame, logs configured WxH and presented N frames to stderr, quits after N frames (default 3) with exit code 0; exits non-zero on any RunError.
[x] scripts/layer-smoke.sh: create a 0700 temp XDG_RUNTIME_DIR; export XDG_SESSION_TYPE=wayland, XDG_CURRENT_DESKTOP=sway and WAYLAND_DISPLAY; start sway headless with a minimal config (WLR_BACKENDS=headless, WLR_LIBINPUT_NO_DEVICES=1, WLR_RENDERER=pixman); wait for the wayland socket; run cargo run -p blit-demo --no-default-features --features layer-shell --example layer-smoke under timeout 60; assert exit code 0 and the expected log lines; always kill sway and its children on exit with a trap.
[x] flake.nix: add pkgs.sway (linux only) to the dev shell. The existing VK_ADD_DRIVER_FILES already points at mesa's ICDs; confirm lavapipe is selected when no GPU exists and pin VK_ICD_FILENAMES to the lavapipe JSON in the script if the compositor has no real GPU.
[x] Do not use cage or weston for this: neither is a dependable wlr-layer-shell implementation. Sway (and labwc/Hyprland/river/KDE) are.
[x] Do not add CI configuration.

Acceptance: scripts/layer-smoke.sh passes locally; if it cannot run in the agent's environment, state that and leave the script documented in the README.

T4.2 clipboard verification and examples

Depends on: T2.2. Files: examples/layer.rs, desktop/src/clipboard.rs if fixes are needed.

[x] Verify copy and paste with smithay-clipboard on the shared display under OnDemand and Exclusive keyboard interactivity. smithay-clipboard runs its own event queue and tracks the last observed seat, so the layer driver does not need to pass a seat serial; focus may still affect what a compositor offers, so verify empirically. If it is flaky, switch the layer path to sctk's data-device API behind the same Clipboard interface and record the decision.
[x] Extend layer-demo with modes selected by a command-line argument: bar, overlay (full-screen, Overlay, Exclusive keyboard, semi-transparent), launcher (centered, OnDemand, a TextInput that supports paste). Keep each under about 100 lines.

Acceptance: pasting into the launcher's text input works on sway.

T4.3 docs

Depends on: all above. Files: README.md, desktop/src/lib.rs module docs, desktop/Cargo.toml description.

[x] README: the design list says blit-desktop runs "(macos + wayland)"; extend with layer-shell (wayland, wgpu only) and add the run command cargo run -p blit-demo --no-default-features --features layer-shell --example layer-demo. The README already uses --features wgpu correctly, so no fix is needed there.
[x] lib.rs docs: a short "layer shell" section: wgpu only, needs a compositor with zwlr_layer_shell_v1 (not GNOME/Mutter), keyboard interactivity notes, one run_layer example in a fenced ignore block.
[x] Consider adding "layer-shell" to [package.metadata.docs.rs] features so docs.rs builds the layer module (linux only); no changes needed to desktop/Cargo.toml description beyond what this feature requires.

Acceptance: cargo doc -p blit-desktop --no-default-features --features wgpu,layer-shell --no-deps builds without warnings introduced by this work.

5. Risks and mitigations
risk	mitigation
sctk / wayland-backend APIs differ from this plan	read docs/source first; record changes in the decision log; prefer sctk 0.20 already in the lock to avoid duplicate versions
ui_scale does not match surface-local coordinates	divide wayland pointer/touch positions and pixel deltas by Core::ui_scale(); test Ctrl +/- with the layer demo (T0.3, T2.1, T2.3)
Vulkan WSI and sctk both commit the same wl_surface	keep the initial no-buffer commit before creating the wgpu surface; request/commit only through state-driven paths; test resize and property changes under load
alpha mode unsupported by the driver	capability check plus warning and fallback to opaque (T3.3)
no cursor over layer surfaces	cursor-shape / themed pointer is part of Phase 2 (T2.4)
clipboard needs keyboard focus	document it; verify under OnDemand (T4.2)
GNOME/Mutter lacks layer shell	RunError::LayerShellUnavailable with a clear message
headless CI-like testing needs software Vulkan	lavapipe via mesa; documented in the script
macOS build breakage	all layer code cfg-gated on feature = "layer-shell" and linux; optional --target aarch64-apple-darwin check
6. Definition of done
All tasks ticked; every command in section 3 that passed at baseline still passes.
layer-demo works on sway in bar, overlay and launcher modes with pointer, keyboard, scroll, cursor, scale 1/1.5/2 and transparency.
scripts/layer-smoke.sh passes (or its inability to run is documented).
Using cpu::Backend with run_layer fails to compile; cargo check ... --features cpu for the existing path is unchanged. Verify by checking a tiny temporary crate that calls blit_desktop::layer::run_layer with an Application whose Graphics = cpu::Backend and confirming the type error (do not add a permanent test crate).
Decision log below is filled in; no unrelated files changed.

7. Decision log

Record every deviation from the plan here, with the task id and date. Leave this section empty only if nothing deviated.

task	id	decision	reason
T1.1	2026-12-04	pinned smithay-client-toolkit to 0.20 instead of 0.21.1	0.20 is already in Cargo.lock via smithay-clipboard; avoids duplicate sctk and new experimental protocol deps. Cargo.lock gained xkbcommon 0.8 only.
T1.3	2026-12-04	State uses Option<Core<A>> inside Inner<A> rather than a Pending | Active enum, and Inner<A> is the calloop data type	the event loop cannot borrow itself mutably as dispatch data; splitting State (loop) from Inner (callbacks) removes that borrow conflict while keeping the same Pending -> Active transition.
T3.4	2026-12-04	setters queue requests but do not call host.request_redraw() themselves	the driver drains on every iteration before computing next_wake(), so queued changes are always applied in the same iteration; an extra redraw request would not make them apply sooner.
T4.1	2026-12-04	configured size is logged by the driver under BLIT_LAYER_LOG_SIZE instead of by the example	DesktopContext does not expose surface size; adding a new public getter was outside the plan's allowed API changes. The script sets the env var and asserts the log lines.
T4.1	2026-12-04	scripts/layer-smoke.sh was not executed successfully here	sway is not installed in the agent environment; the script detects this and exits 0 with a skip message. Runtime layer behaviour (bar/overlay/launcher, scroll sign, cursor, fractional scale, clipboard) is therefore unverified on a real compositor.
T3.2	2026-12-04	validate_size() panics with the precise reason when a zero dimension lacks its opposite anchors, both at startup and for LayerControl::set_size	zwlr_layer_surface_v1 forbids set_size(0, ...) unless both opposite anchors are set on that axis. The user preferred a clear early failure over a silent fallback size.
T1.2	2026-12-04	LayerHost::pre_present_notify now requests a wl_surface.frame callback; the driver suppresses redraws while that callback is in flight	root cause of the uncapped fps: winit's Wayland pre_present_notify requests a frame callback and its event loop withholds RedrawRequested until it fires, while the layer host had a no-op pre_present_notify and dispatched redraws immediately. The plan's claim that Vulkan WSI paces presents by itself was wrong.
T4.2	2026-12-04	added examples/desktop_layer.rs (desktop-layer-demo) as a verbatim copy of the desktop demo with only its entry point changed to run_layer with the overlay-mode settings	the request was to port the demo without sharing logic between examples; the new file copies all UI code and uses no helper module from layer.rs. It still uses the pre-existing blit-demo library, exactly as desktop.rs does.
T2.1	2026-12-04	scroll sign and direction not compared against desktop-demo at runtime	no wayland session available; the code keeps the wayland axis sign, which is what the winit path produces after its two negations.
global	2026-12-04	cargo test --workspace still fails in blit-text-parley with the substitute font	pre-existing environmental failure (the intended mononoki font from flake.nix is unavailable); no new failures introduced.

