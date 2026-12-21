use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use blit::{
    LogicalPoint, Size, Slop, Tree,
    input::{Input, Key, Modifiers},
};
use blit_executor::LocalExecutor;
use blit_profile::StageId;
use winit::dpi::PhysicalSize;

use crate::{
    Application, EventLoopProxy, GraphicsBackend, RunError, SurfaceHost,
    event_loop::{Event, Waker},
};

const PRESENT_RETRY: Duration = Duration::from_millis(100);

/// how long a redraw may remain throttled by the compositor before the application is run
/// without presenting; long enough to cover a normal frame interval, short enough that
/// input and timers stay responsive while presentation is stalled (for example while an
/// output is DPMS-off and answers no frame callbacks)
pub(crate) const UNPRESENTED_BUILD_GRACE: Duration = Duration::from_millis(100);

/// the frame driver shared by the winit window driver and the layer driver
pub(crate) struct Core<A: Application> {
    app: A,
    executor: LocalExecutor<A::Context, A>,
    // drop the host before the context so GPU resources outlive the surface host
    host: Arc<dyn SurfaceHost>,
    context: A::Context,
    stages: Stages,
    tree: Tree<A::Context>,
    waker: Waker<A::Input>,
    inputs: Vec<Input<f32>>,
    modifiers: Modifiers,
    started_at: Instant,
    ui_scale: f32,
    render_deferred: bool,
    retry_at: Option<Instant>,
    occluded: bool,
    suspended: bool,
    // a build ran whose paint was never presented (an unpresented build, a failed or
    // cancelled present); the next presenting redraw must rebuild and present it even if
    // no input, frame request, or timer is pending any more
    built_unpresented: bool,
    // whether a blank frame has been presented for the current host surface
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    blanked: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Stages {
    pub build: StageId,
    pub layout: StageId,
    pub paint: StageId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    Quit,
}

pub(crate) enum Wake {
    Idle,
    Redraw,
    Until(Instant),
}

/// the application, context and executor of a window whose surface was released, kept so a
/// reconnected output can resume them
#[cfg(all(feature = "layer-shell", target_os = "linux"))]
pub(crate) struct Parked<A: Application> {
    pub app: A,
    pub context: A::Context,
    pub executor: LocalExecutor<A::Context, A>,
}

#[cfg(all(feature = "layer-shell", target_os = "linux"))]
impl<A: Application> Parked<A> {
    /// clears per-surface state so a reconnected output can reuse the context;
    /// Core::new registers the profiler stages again when it is reused
    pub(crate) fn reset(&mut self) {
        let desktop = self.context.as_mut();
        desktop.clipboard = None;
        desktop.layer = None;
        desktop.window = None;
        desktop.pending_paste = None;
        desktop.paste_requested = false;
        desktop.quit = false;
        desktop.profiler = Default::default();
    }
}

impl<A: Application> Core<A> {
    /// creates a core for a pre-built application, context and executor; the caller sets the
    /// clipboard and layer control on the context beforehand, and the profiler stages are
    /// registered here
    pub(crate) fn new(
        host: Arc<dyn SurfaceHost>,
        app: A,
        mut context: A::Context,
        executor: LocalExecutor<A::Context, A>,
        input: EventLoopProxy<A::Input>,
    ) -> Result<Self, RunError> {
        let size = host.physical_size();
        let stages = {
            let desktop = context.as_mut();
            let stages = Stages {
                build: desktop.profiler.register("build"),
                layout: desktop.profiler.register("layout"),
                paint: desktop.profiler.register("paint"),
            };
            desktop.graphics.register_profiler(&mut desktop.profiler);
            stages
        };
        context.as_mut().graphics.resume(host.clone())?;
        let scale = host.scale_factor() as f32;
        let mut tree = Tree::new(Size::new(
            size.width as f32 / scale.max(f32::EPSILON),
            size.height as f32 / scale.max(f32::EPSILON),
        ));
        tree.set_slop(Slop::new().touch(6.0).mouse(2.0));
        let mut core = Self {
            app,
            executor,
            host,
            context,
            stages,
            tree,
            waker: input.inner.clone(),
            inputs: Vec::new(),
            modifiers: Modifiers::NONE,
            started_at: Instant::now(),
            ui_scale: 1.0,
            render_deferred: false,
            retry_at: None,
            occluded: false,
            suspended: false,
            built_unpresented: false,
            #[cfg(all(feature = "layer-shell", target_os = "linux"))]
            blanked: false,
        };
        core.sync_scale();
        core.resize(size)?;
        Ok(core)
    }

    pub(crate) fn request_quit(&mut self) {
        self.context.as_mut().quit = true;
        self.tree.request_frame();
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn resume(&mut self) -> Result<(), RunError> {
        self.context.as_mut().graphics.resume(self.host.clone())?;
        self.sync_scale();
        self.blanked = false;
        self.suspended = false;
        self.resize(self.host.physical_size())
    }

    /// rebinds a suspended core to a new surface host, keeping the application, context and executor
    ///
    /// used when a hidden layer window is shown again on a freshly created surface
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn reattach(&mut self, host: Arc<dyn SurfaceHost>) -> Result<(), RunError> {
        self.host = host;
        self.resume()
    }

    /// releases the surface host while keeping the application, context and executor
    ///
    /// the returned host must be dropped after the wayland surface it wraps
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn detach(&mut self) -> Arc<dyn SurfaceHost> {
        let size = self.host.physical_size();
        let scale = self.host.scale_factor();
        self.suspend();
        std::mem::replace(&mut self.host, Arc::new(crate::host::DetachedHost::new(size, scale)))
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn suspend(&mut self) {
        self.context.as_mut().graphics.suspend();
        self.mark_suspended();
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn shutdown(&mut self) {
        self.context.as_mut().graphics.shutdown();
        self.mark_suspended();
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    fn mark_suspended(&mut self) {
        self.suspended = true;
        self.render_deferred = true;
        self.retry_at = None;
        self.cancel_inputs();
    }

    /// releases the surface, keeping the renderer so it can resume on a new host
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn into_parts(mut self) -> Parked<A> {
        self.suspend();
        Parked {
            app: self.app,
            context: self.context,
            executor: self.executor,
        }
    }

    // layer surfaces retry a failed present after a delay instead of waiting for the next event,
    // so a failing surface does not rebuild and repaint in a tight loop; window surfaces keep
    // waiting for an event
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    fn retries_presents(&mut self) -> bool {
        self.context.as_mut().layer.is_some()
    }

    #[cfg(not(all(feature = "layer-shell", target_os = "linux")))]
    fn retries_presents(&mut self) -> bool {
        false
    }

    pub(crate) fn scale(&self) -> f32 {
        self.host.scale_factor() as f32 * self.ui_scale
    }

    /// a resumed surface can have a different host scale than the renderer last painted at,
    /// so the renderer is set from the same value layout reads through scale()
    fn sync_scale(&mut self) {
        let scale = self.scale();
        self.context.as_mut().graphics.set_scale(scale);
    }

    // used by the wayland input driver to convert surface-local coordinates, which are already
    // logical: only the user's ui scale applies on top of them
    #[cfg_attr(not(all(feature = "layer-shell", target_os = "linux")), allow(dead_code))]
    pub(crate) fn ui_scale(&self) -> f32 {
        self.ui_scale
    }

    pub(crate) fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub(crate) fn cursor(&self) -> blit::input::CursorIcon {
        self.tree.cursor()
    }

    pub(crate) fn set_modifiers(&mut self, modifiers: Modifiers) {
        if self.modifiers == modifiers {
            return;
        }
        self.modifiers = modifiers;
        self.push_input(Input::ModifiersChanged(modifiers));
        self.redraw_requested();
    }

    pub(crate) fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), RunError> {
        self.context.as_mut().graphics.resize(size)?;
        self.retry_at = None;
        self.render_deferred = self.occluded || size.width == 0 || size.height == 0;
        if !self.render_deferred {
            self.tree.request_frame();
            self.host.request_redraw();
        }
        Ok(())
    }

    pub(crate) fn set_scale(&mut self, scale: f32) -> Result<(), RunError> {
        self.context.as_mut().graphics.set_scale(scale * self.ui_scale);
        self.resize(self.host.physical_size())
    }

    pub(crate) fn set_occluded(&mut self, occluded: bool) -> Result<(), RunError> {
        self.occluded = occluded;
        if occluded {
            self.render_deferred = true;
            self.retry_at = None;
            self.cancel_inputs();
            self.context.as_mut().graphics.release_retained();
            Ok(())
        } else {
            self.resize(self.host.physical_size())
        }
    }

    pub(crate) fn handle_scale_shortcut(&mut self, key: &Key, modifiers: Modifiers, pressed: bool) {
        if !pressed || !modifiers.contains(Modifiers::CONTROL) {
            return;
        }
        let scale = match key {
            Key::Character('+') | Key::Character('=') => Some(self.ui_scale + 0.25),
            Key::Character('-') => Some(self.ui_scale - 0.25),
            _ => None,
        };
        if let Some(scale) = scale {
            self.ui_scale = scale.clamp(0.5, 4.0);
            self.sync_scale();
        }
    }

    pub(crate) fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(Input::Text(pending)) = self.inputs.last_mut() {
            pending.push_str(text);
        } else {
            self.inputs.push(Input::Text(text.into()));
        }
    }

    pub(crate) fn push_input(&mut self, input: Input<f32>) {
        if let Input::MouseMove { position, modifiers } = input
            && let Some(Input::MouseMove {
                position: pending,
                modifiers: pending_modifiers,
            }) = self.inputs.last_mut()
        {
            *pending = position;
            *pending_modifiers = modifiers;
        } else if let Input::Scroll {
            position,
            delta,
            modifiers,
            continuous,
            phase,
        } = input
            && let Some(Input::Scroll {
                position: pending_position,
                delta: pending_delta,
                modifiers: pending_modifiers,
                continuous: pending_continuous,
                phase: pending_phase,
            }) = self.inputs.last_mut()
            && *pending_modifiers == modifiers
            && *pending_continuous == continuous
            && *pending_phase == phase
        {
            *pending_position = position;
            *pending_delta = LogicalPoint::new(pending_delta.x + delta.x, pending_delta.y + delta.y);
        } else {
            self.inputs.push(input);
        }
    }

    pub(crate) fn cancel_inputs(&mut self) {
        // Input::Cancel implies modifiers are cleared: do not emit ModifiersChanged(NONE),
        // which would be indistinguishable from a physical modifier release
        self.modifiers = Modifiers::NONE;
        if !matches!(self.inputs.last(), Some(Input::Cancel)) {
            self.inputs.push(Input::Cancel);
        }
    }

    pub(crate) fn redraw_requested(&mut self) {
        self.tree.request_frame();
        self.host.request_redraw();
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn layer_control_mut(&mut self) -> Option<&mut crate::layer::LayerControl> {
        self.context.as_mut().layer.as_mut()
    }

    pub(crate) fn handle_event(&mut self, event: Event<A::Input>) {
        let request_frame = match event {
            Event::Input(input) => {
                self.app.input(input);
                true
            }
            Event::TasksReady => self.executor.run_ready(&mut self.context, &mut self.app),
            Event::Paste(text) => {
                self.context.as_mut().pending_paste = Some(text);
                true
            }
        };
        if request_frame {
            self.redraw_requested();
        }
    }

    /// whether input or a frame request is waiting, ignoring timers
    ///
    /// unlike next_wake this ignores the presentation state, so a hidden or occluded window
    /// can still run the application for pending work. timers are deliberately excluded: a
    /// hidden window is quiescent and only runs in response to real input or an explicit
    /// frame request. paste and quit work still reach this predicate because delivering
    /// them requests a frame (handle_event, request_quit)
    pub(crate) fn has_pending_work(&self) -> bool {
        !self.inputs.is_empty() || self.tree.has_pending_redraw()
    }

    /// whether queued input, a frame request, or a due timer would make a build run
    /// anything, ignoring paste and quit (which arrive with a frame request)
    pub(crate) fn has_pending_build(&self) -> bool {
        !self.inputs.is_empty()
            || self.tree.has_pending_redraw()
            || self
                .tree
                .next_timer_deadline()
                .is_some_and(|deadline| self.started_at.elapsed() >= deadline)
    }

    /// whether a build would run anything: queued inputs, a requested frame, a due timer,
    /// a pending paste, or a quit request
    ///
    /// this mirrors the build-work check in Core::redraw (which additionally defers while
    /// the window cannot render at all). unlike next_wake it ignores the presentation
    /// state, so callers can tell work that is merely waiting for a throttled presentation
    /// (for example a Wayland frame callback answered late, or never while the output is
    /// DPMS-off) from work that has already been presented
    pub(crate) fn has_unpresented_work(&mut self) -> bool {
        self.has_pending_build() || self.context.as_mut().pending_paste.is_some() || self.context.as_mut().quit
    }

    /// whether a presenting redraw should run now: pending build work or an unpresented
    /// frame, honouring the present-retry deadline while deferred
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn wants_present(&self) -> bool {
        matches!(self.next_wake(), Wake::Redraw)
            || (self.built_unpresented && self.retry_at.is_none_or(|deadline| deadline <= Instant::now()))
    }

    /// whether unpresented work is stalled on presentation (as opposed to merely queued
    /// behind a presenting redraw that has not run yet)
    ///
    /// a suspended or zero-size window never builds unpresented, and an occluded window
    /// matches hidden-window behaviour: it runs for input and frame requests, but its
    /// timers stay quiescent until it is visible again
    pub(crate) fn has_stalled_work(&mut self) -> bool {
        if self.suspended {
            return false;
        }
        let size = self.host.physical_size();
        if size.width == 0 || size.height == 0 {
            return false;
        }
        if self.occluded {
            self.has_pending_work()
        } else {
            self.has_unpresented_work()
        }
    }

    /// builds and lays out the tree for the queued inputs, then services a paste request;
    /// the profiler frame is left open for the caller to paint (or cancel) presentations
    fn build(&mut self) -> Flow {
        let scale = self.scale().max(f32::EPSILON);
        let physical = self.host.physical_size();
        self.tree
            .set_size(Size::new(physical.width as f32 / scale, physical.height as f32 / scale));
        let time = self.started_at.elapsed();
        let no_input = self.inputs.is_empty().then_some(Input::None);
        let stages = self.stages;
        {
            let desktop = self.context.as_mut();
            desktop.profiler.begin_frame(time);
            desktop.graphics.reset_frame();
        }
        for input in self.inputs.drain(..).chain(no_input) {
            self.tree
                .build(&mut self.context, time, input, |ui: blit::Ui<'_, A::Context>| {
                    self.app.build(ui)
                });
            let desktop = self.context.as_mut();
            desktop.pending_paste = None;
            desktop.profiler.mark(stages.build, || self.started_at.elapsed());
            if desktop.quit {
                desktop.profiler.cancel_frame();
                return Flow::Quit;
            }
            self.tree.layout(&mut self.context);
            self.context
                .as_mut()
                .profiler
                .mark(stages.layout, || self.started_at.elapsed());
        }
        let requested = std::mem::take(&mut self.context.as_mut().paste_requested);
        if requested && let Some(clipboard) = &self.context.as_mut().clipboard {
            clipboard.request_paste(self.waker.clone());
        }
        Flow::Continue
    }

    /// runs the application for pending work without presenting a frame
    ///
    /// builds and lays out the tree and discards the paint commands without presenting, so
    /// the app can react to events (for example by showing the window again) without driving
    /// visual frames. used for hidden layer surfaces, and by both drivers when a presenting
    /// redraw is throttled by the compositor so input and timers are not gated on
    /// presentation. the built tree is remembered (built_unpresented) so a later presenting
    /// redraw rebuilds and presents it instead of discarding the update. a zero-size window
    /// does not build, except that a quit request still builds (mirroring Core::redraw) so
    /// it is not stranded. suspended cores do build here: hidden layer windows are detached
    /// and suspended, and building is how they queue being shown again
    pub(crate) fn redraw_unpresented(&mut self) -> Result<Flow, RunError> {
        let quit = self.context.as_mut().quit;
        let physical = self.host.physical_size();
        if !quit && (physical.width == 0 || physical.height == 0) {
            self.context.as_mut().graphics.advance_idle();
            return Ok(Flow::Continue);
        }
        if matches!(self.build(), Flow::Quit) {
            return Ok(Flow::Quit);
        }
        self.built_unpresented = true;
        // paint releases retained values, but its commands are never presented: drop them so
        // the renderer's display list is empty between hidden frames
        self.tree.paint(&mut self.context, |_, _, _| {}, |_| {});
        self.context.as_mut().graphics.reset_frame();
        self.context.as_mut().graphics.advance_idle();
        self.context.as_mut().profiler.cancel_frame();
        Ok(Flow::Continue)
    }

    pub(crate) fn next_wake(&self) -> Wake {
        if self.render_deferred {
            let now = Instant::now();
            return match self.retry_at {
                Some(deadline) if deadline <= now => Wake::Redraw,
                Some(deadline) => Wake::Until(deadline),
                None => Wake::Idle,
            };
        }
        let now = self.started_at.elapsed();
        let deadline = self.tree.next_timer_deadline();
        if self.tree.has_pending_redraw()
            || deadline.is_some_and(|deadline| deadline <= now)
            || !self.inputs.is_empty()
            || self.built_unpresented
        {
            Wake::Redraw
        } else if let Some(deadline) = deadline {
            Wake::Until(self.started_at + deadline)
        } else {
            Wake::Idle
        }
    }

    /// presents a frame without running the application, so a placeholder surface gets mapped
    /// before its output is known
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn reset_blank(&mut self) {
        self.blanked = false;
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn has_blanked(&self) -> bool {
        self.blanked
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn present_blank(&mut self) -> Result<(), RunError> {
        if self.blanked {
            return Ok(());
        }
        let time = self.started_at.elapsed();
        let presented = {
            let desktop = self.context.as_mut();
            desktop.profiler.begin_frame(time);
            desktop.graphics.reset_frame();
            match desktop.graphics.render(&mut desktop.profiler, self.started_at) {
                Ok(presented) => presented,
                Err(error) => {
                    desktop.profiler.cancel_frame();
                    return Err(error.into());
                }
            }
        };
        if presented {
            self.context.as_mut().profiler.finish_frame();
            self.retry_at = None;
            self.render_deferred = false;
            self.blanked = true;
        } else {
            self.context.as_mut().profiler.cancel_frame();
            self.retry_at = self.retries_presents().then(|| Instant::now() + PRESENT_RETRY);
            self.render_deferred = true;
        }
        Ok(())
    }

    pub(crate) fn redraw(&mut self) -> Result<Flow, RunError> {
        let size = self.host.physical_size();
        let can_render = !self.suspended && !self.occluded && size.width > 0 && size.height > 0;
        if !can_render && !self.context.as_mut().quit {
            self.context.as_mut().graphics.advance_idle();
            self.render_deferred = true;
            self.retry_at = None;
            return Ok(Flow::Continue);
        }
        if !self.has_unpresented_work() && !self.built_unpresented {
            return Ok(Flow::Continue);
        }
        if matches!(self.build(), Flow::Quit) {
            return Ok(Flow::Quit);
        }
        if !can_render {
            self.built_unpresented = true;
            self.context.as_mut().profiler.cancel_frame();
            self.tree.request_frame();
            self.render_deferred = true;
            return Ok(Flow::Continue);
        }
        // a hide queued during this build makes the present pointless: the surface is
        // destroyed in the same tick, before the compositor could meaningfully show it
        #[cfg(all(feature = "layer-shell", target_os = "linux"))]
        if self
            .context
            .as_mut()
            .layer
            .as_ref()
            .is_some_and(|layer| layer.pending_hide())
        {
            self.built_unpresented = true;
            self.context.as_mut().profiler.cancel_frame();
            return Ok(Flow::Continue);
        }
        self.tree.paint(
            &mut self.context,
            |cx, area, radius| cx.as_mut().graphics.push_clip(area, radius),
            |cx| cx.as_mut().graphics.pop_clip(),
        );
        let presented = {
            let desktop = self.context.as_mut();
            desktop.profiler.mark(self.stages.paint, || self.started_at.elapsed());
            match desktop.graphics.render(&mut desktop.profiler, self.started_at) {
                Ok(presented) => presented,
                Err(error) => {
                    desktop.profiler.cancel_frame();
                    return Err(error.into());
                }
            }
        };
        if presented {
            self.context.as_mut().profiler.finish_frame();
            self.retry_at = None;
            self.built_unpresented = false;
        } else {
            self.built_unpresented = true;
            self.context.as_mut().profiler.cancel_frame();
            self.context.as_mut().graphics.advance_idle();
            self.retry_at = self.retries_presents().then(|| Instant::now() + PRESENT_RETRY);
            self.tree.request_frame();
        }
        self.render_deferred = !presented;
        Ok(Flow::Continue)
    }
}

#[cfg(all(feature = "layer-shell", target_os = "linux"))]
impl<A: Application<Graphics = crate::wgpu::Backend>> Core<A> {
    pub(crate) fn share_handle(&mut self) -> Option<crate::wgpu::SharedHandle> {
        self.context.as_mut().graphics.share_handle()
    }
}
