use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use blit::{
    FrameInfo, LogicalPoint, Size, Tree,
    input::{Input, Key, Modifiers},
};
use blit_executor::LocalExecutor;
use blit_profile::StageId;
use winit::dpi::PhysicalSize;

use crate::{
    Application, EventLoopProxy, GraphicsBackend, RunError, SurfaceHost,
    clipboard::Clipboard,
    event_loop::{Event, Waker},
};

pub(crate) struct Core<A: Application> {
    app: A,
    executor: LocalExecutor<A>,
    // drop the host before the context so GPU resources outlive the Wayland surface host
    host: Arc<dyn SurfaceHost>,
    context: A::Context,
    stages: Stages,
    tree: Tree<A::Context>,
    waker: Waker<A::Input>,
    inputs: Vec<Input<f32>>,
    modifiers: Modifiers,
    started_at: Instant,
    ui_scale: f32,
    // applied at the start of the next redraw, when the renderer's frame is empty
    pending_scale: Option<f32>,
    render_deferred: bool,
    retry_at: Option<Instant>,
    occluded: bool,
    suspended: bool,
    #[cfg(feature = "layer-shell")]
    layer_slot: Option<usize>,
    #[cfg(feature = "layer-shell")]
    layer_output: Option<String>,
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

/// how long to wait before retrying a present that could not complete
const PRESENT_RETRY: Duration = Duration::from_millis(100);

fn retry_wake(retry_at: Option<Instant>, now: Instant) -> Wake {
    match retry_at {
        Some(deadline) if deadline <= now => Wake::Redraw,
        Some(deadline) => Wake::Until(deadline),
        None => Wake::Idle,
    }
}

impl<A: Application> Core<A> {
    pub fn new(
        host: Arc<dyn SurfaceHost>,
        mut context: A::Context,
        stages: Stages,
        input: EventLoopProxy<A::Input>,
        layer: bool,
        clipboard: Option<Clipboard>,
    ) -> Result<Self, RunError> {
        let size = host.physical_size();
        {
            let desktop = context.as_mut();
            desktop.graphics.resume(host.clone())?;
            desktop.graphics.set_scale(host.scale_factor() as f32);
            desktop.clipboard = clipboard;
            desktop.host = Some(host.clone());
            #[cfg(feature = "layer-shell")]
            if layer {
                desktop.layer = Some(crate::layer::LayerControl::default());
            }
            #[cfg(not(feature = "layer-shell"))]
            let _ = layer;
        }
        let waker = input.inner.clone();
        let wake = waker.clone();
        let executor = LocalExecutor::new(move || {
            let _ = wake.send(Event::TasksReady);
        });
        let root = executor.root();
        let app = A::new(input, root, &mut context);
        let mut core = Self {
            app,
            executor,
            host,
            context,
            stages,
            tree: Tree::default(),
            waker,
            inputs: Vec::new(),
            modifiers: Modifiers::NONE,
            started_at: Instant::now(),
            ui_scale: 1.0,
            pending_scale: None,
            render_deferred: false,
            retry_at: None,
            occluded: false,
            suspended: false,
            #[cfg(feature = "layer-shell")]
            layer_slot: None,
            #[cfg(feature = "layer-shell")]
            layer_output: None,
        };
        core.resize(size)?;
        Ok(core)
    }

    #[cfg(feature = "layer-shell")]
    pub fn set_layer_identity(&mut self, slot: usize, output: Option<String>) {
        self.layer_slot = Some(slot);
        self.layer_output = output.clone();
        self.context.as_mut().graphics.set_layer_identity(slot, output);
    }

    #[cfg(feature = "layer-shell")]
    pub fn share_handle(&mut self) -> Option<crate::wgpu::SharedHandle> {
        self.context.as_mut().graphics.share_handle()
    }

    pub fn resume(&mut self) -> Result<(), RunError> {
        self.context.as_mut().graphics.resume(self.host.clone())?;
        self.suspended = false;
        self.resize(self.host.physical_size())
    }

    /// rebinds a suspended core to a new surface host, keeping the application and context
    ///
    /// used when a hidden layer window is shown again on a freshly created surface
    #[cfg(feature = "layer-shell")]
    pub fn reattach(&mut self, host: Arc<dyn SurfaceHost>) -> Result<(), RunError> {
        self.host = host;
        self.context.as_mut().host = Some(self.host.clone());
        self.resume()
    }

    /// releases the surface host while keeping the application and context
    ///
    /// the returned host must be dropped after the wayland surface it wraps
    #[cfg(feature = "layer-shell")]
    pub fn detach(&mut self) -> Arc<dyn SurfaceHost> {
        let size = self.host.physical_size();
        let scale = self.host.scale_factor();
        self.suspend();
        self.context.as_mut().host = None;
        std::mem::replace(&mut self.host, Arc::new(crate::host::DetachedHost::new(size, scale)))
    }

    pub fn suspend(&mut self) {
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] Core {:p} suspend slot={:?} output={:?}",
                self as *const _, self.layer_slot, self.layer_output
            );
        }
        self.context.as_mut().graphics.suspend();
        self.suspended = true;
        self.render_deferred = true;
        self.retry_at = None;
        self.cancel_inputs();
    }

    #[cfg(feature = "layer-shell")]
    pub fn shutdown(&mut self) {
        self.context.as_mut().graphics.shutdown();
        self.suspended = true;
        self.render_deferred = true;
        self.retry_at = None;
        self.cancel_inputs();
    }

    /// releases the surface and returns the context, keeping the renderer so it can resume on
    /// a new host (used to recycle a context for a reconnected output)
    #[cfg(feature = "layer-shell")]
    pub fn into_context(mut self) -> A::Context {
        self.suspend();
        self.context
    }

    pub fn scale(&self) -> f32 {
        self.host.scale_factor() as f32 * self.ui_scale
    }

    // used by the wayland input driver to convert surface-local coordinates
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    pub fn ui_scale(&self) -> f32 {
        self.ui_scale
    }

    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub fn set_modifiers(&mut self, modifiers: Modifiers) {
        self.modifiers = modifiers;
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), RunError> {
        self.context.as_mut().graphics.resize(size)?;
        self.retry_at = None;
        self.render_deferred = self.occluded || size.width == 0 || size.height == 0;
        if !self.render_deferred {
            self.tree.request_frame();
            self.host.request_redraw();
        }
        Ok(())
    }

    pub fn set_scale(&mut self, scale: f32) -> Result<(), RunError> {
        // the renderer rejects scale changes while it holds a recorded frame, so the value is
        // applied by the next redraw after reset_frame
        self.pending_scale = Some(scale);
        self.resize(self.host.physical_size())
    }

    pub fn set_occluded(&mut self, occluded: bool) -> Result<(), RunError> {
        self.occluded = occluded;
        if occluded {
            self.render_deferred = true;
            self.retry_at = None;
            self.cancel_inputs();
            Ok(())
        } else {
            self.resize(self.host.physical_size())
        }
    }

    pub fn handle_scale_shortcut(&mut self, key: &Key, modifiers: Modifiers, pressed: bool) {
        if !pressed || !modifiers.control() {
            return;
        }
        let scale = match key {
            Key::Character('+') | Key::Character('=') => Some(self.ui_scale + 0.25),
            Key::Character('-') => Some(self.ui_scale - 0.25),
            _ => None,
        };
        if let Some(scale) = scale {
            self.ui_scale = scale.clamp(0.5, 4.0);
            self.pending_scale = Some(self.host.scale_factor() as f32);
        }
    }

    pub fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(Input::Text(pending)) = self.inputs.last_mut() {
            pending.push_str(text);
        } else {
            self.inputs.push(Input::Text(text.into()));
        }
    }

    pub fn push_input(&mut self, input: Input<f32>) {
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

    /// handles a pointer move, returning whether a redraw was requested
    ///
    /// with `DesktopContext::filter_pointer_motion` enabled, a move that cannot change the
    /// ui only records the new position
    pub fn pointer_moved(&mut self, position: LogicalPoint, modifiers: Modifiers) -> bool {
        let filter = self.context.as_mut().filter_pointer_motion;
        let pending_move = self.inputs.iter().any(|input| matches!(input, Input::MouseMove { .. }));
        if filter && !pending_move && !self.tree.pointer_motion_requires_build(position) {
            self.tree.track_pointer(position);
            return false;
        }
        self.push_input(Input::MouseMove { position, modifiers });
        true
    }

    pub fn cancel_inputs(&mut self) {
        self.modifiers = Modifiers::NONE;
        self.inputs.push(Input::Cancel);
    }

    pub fn request_redraw(&self) {
        self.host.request_redraw();
    }

    pub fn redraw_requested(&mut self) {
        self.tree.request_frame();
        self.host.request_redraw();
    }

    pub fn host_size(&self) -> PhysicalSize<u32> {
        self.host.physical_size()
    }

    #[cfg(feature = "layer-shell")]
    pub fn layer_control_mut(&mut self) -> Option<&mut crate::layer::LayerControl> {
        self.context.as_mut().layer.as_mut()
    }

    pub fn handle_event(&mut self, event: Event<A::Input>) -> bool {
        let request_frame = match event {
            Event::Input(input) => {
                self.app.input(input);
                true
            }
            Event::TasksReady => self.executor.run_ready(&mut self.app),
            Event::Paste(text) => {
                self.context.as_mut().pending_paste = Some(text);
                true
            }
        };
        if request_frame {
            self.redraw_requested();
        }
        request_frame
    }

    /// whether input or a requested frame is waiting
    ///
    /// unlike [`Self::next_wake`] this ignores the presentation state, so a hidden window can
    /// still run the application for pending work. Timers are deliberately excluded: a hidden
    /// window is quiescent and only runs in response to real input or an explicit frame request.
    #[cfg(feature = "layer-shell")]
    pub fn has_pending_work(&self) -> bool {
        !self.inputs.is_empty() || self.tree.frame_requested()
    }

    /// runs the application for pending work while its surface is hidden
    ///
    /// builds and lays out the tree without painting to the graphics backend or presenting, so
    /// the app can react to events (for example by showing the window again) without driving
    /// visual frames
    #[cfg(feature = "layer-shell")]
    pub fn redraw_hidden(&mut self) -> Result<Flow, RunError> {
        let scale = self.scale().max(f32::EPSILON);
        let physical = self.host.physical_size();
        let info = FrameInfo::new(Size::new(physical.width as f32 / scale, physical.height as f32 / scale));
        let time = self.started_at.elapsed();
        let stages = self.stages;
        self.context.as_mut().profiler.begin_frame(time);
        self.context.as_mut().graphics.reset_frame();
        // a scale change while hidden is applied by the next visible redraw: hidden frames
        // never present, so there is nothing to rescale here
        let no_input = self.inputs.is_empty().then_some(Input::None);
        for input in self.inputs.drain(..).chain(no_input) {
            self.tree
                .build(&mut self.context, info, time, input, |ui: blit::Ui<'_, A::Context>| {
                    self.app.build(ui)
                });
            let desktop = self.context.as_mut();
            desktop.pending_paste = None;
            desktop.profiler.mark(stages.build, || self.started_at.elapsed());
            if desktop.quit {
                desktop.profiler.cancel_frame();
                return Ok(Flow::Quit);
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
        // paint releases retained values, but its commands are never presented: drop them so
        // the renderer's display list is empty between hidden frames
        self.tree.paint(&mut self.context, |_, _, _| {}, |_| {});
        self.context.as_mut().graphics.reset_frame();
        self.context.as_mut().profiler.cancel_frame();
        Ok(Flow::Continue)
    }

    pub fn next_wake(&self) -> Wake {
        if self.render_deferred {
            return retry_wake(self.retry_at, Instant::now());
        }
        let now = self.started_at.elapsed();
        if self.tree.has_pending_redraw()
            || self.tree.next_timer_deadline().is_some_and(|deadline| deadline <= now)
            || !self.inputs.is_empty()
        {
            Wake::Redraw
        } else if let Some(deadline) = self.tree.next_timer_deadline() {
            Wake::Until(self.started_at + deadline)
        } else {
            Wake::Idle
        }
    }

    /// presents a frame without running the application, so a placeholder surface gets mapped
    /// before its output is known
    #[cfg(feature = "layer-shell")]
    pub fn present_blank(&mut self) -> Result<(), RunError> {
        let time = self.started_at.elapsed();
        let desktop = self.context.as_mut();
        desktop.profiler.begin_frame(time);
        desktop.graphics.reset_frame();
        match desktop.graphics.render(&mut desktop.profiler, self.started_at) {
            Ok(true) => desktop.profiler.finish_frame(),
            Ok(false) => desktop.profiler.cancel_frame(),
            Err(error) => {
                desktop.profiler.cancel_frame();
                return Err(error.into());
            }
        }
        Ok(())
    }

    pub fn redraw(&mut self) -> Result<Flow, RunError> {
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] Core {:p} redraw slot={:?} output={:?}",
                self as *const _, self.layer_slot, self.layer_output
            );
        }
        let size = self.host.physical_size();
        if self.suspended || self.occluded || size.width == 0 || size.height == 0 {
            self.render_deferred = true;
            self.retry_at = None;
            return Ok(Flow::Continue);
        }
        let time = self.started_at.elapsed();
        let timer_due = self.tree.next_timer_deadline().is_some_and(|deadline| time >= deadline);
        if self.inputs.is_empty()
            && !self.tree.has_pending_redraw()
            && !timer_due
            && self.context.as_mut().pending_paste.is_none()
        {
            return Ok(Flow::Continue);
        }
        let scale = self.scale();
        let info = FrameInfo::new(Size::new(size.width as f32 / scale, size.height as f32 / scale));
        let no_input = self.inputs.is_empty().then_some(Input::None);
        let stages = self.stages;
        {
            let desktop = self.context.as_mut();
            desktop.profiler.begin_frame(time);
            desktop.graphics.reset_frame();
            if let Some(scale) = self.pending_scale.take() {
                desktop.graphics.set_scale(scale * self.ui_scale);
            }
        }
        for input in self.inputs.drain(..).chain(no_input) {
            self.tree
                .build(&mut self.context, info, time, input, |ui: blit::Ui<'_, A::Context>| {
                    self.app.build(ui)
                });
            let desktop = self.context.as_mut();
            desktop.pending_paste = None;
            desktop.profiler.mark(stages.build, || self.started_at.elapsed());
            if desktop.quit {
                desktop.profiler.cancel_frame();
                return Ok(Flow::Quit);
            }
            self.tree.layout(&mut self.context);
            self.context
                .as_mut()
                .profiler
                .mark(stages.layout, || self.started_at.elapsed());
        }
        {
            let requested = std::mem::take(&mut self.context.as_mut().paste_requested);
            if requested && let Some(clipboard) = &self.context.as_mut().clipboard {
                clipboard.request_paste(self.waker.clone());
            }
        }
        self.tree.paint(
            &mut self.context,
            |cx, area, radius| cx.as_mut().graphics.push_clip(area, radius),
            |cx| cx.as_mut().graphics.pop_clip(),
        );
        let presented = {
            let desktop = self.context.as_mut();
            desktop.profiler.mark(stages.paint, || self.started_at.elapsed());
            match desktop.graphics.render(&mut desktop.profiler, self.started_at) {
                Ok(presented) => presented,
                Err(error) => {
                    desktop.profiler.cancel_frame();
                    return Err(error.into());
                }
            }
        };
        let desktop = self.context.as_mut();
        if presented {
            desktop.profiler.finish_frame();
        } else {
            desktop.profiler.cancel_frame();
        }
        self.render_deferred = !presented;
        if presented {
            self.retry_at = None;
        } else {
            // retry after a delay instead of immediately: a failing surface would otherwise
            // rebuild and repaint in a tight loop, and an occluded one never recovers
            self.retry_at = Some(Instant::now() + PRESENT_RETRY);
            self.tree.request_frame();
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::{Wake, retry_wake};
    use std::time::{Duration, Instant};

    #[test]
    fn retry_wake_waits_for_the_deadline_then_redraws() {
        let now = Instant::now();
        assert!(matches!(retry_wake(None, now), Wake::Idle));
        assert!(matches!(
            retry_wake(Some(now + Duration::from_millis(50)), now),
            Wake::Until(deadline) if deadline > now
        ));
        assert!(matches!(retry_wake(Some(now), now), Wake::Redraw));
        assert!(matches!(
            retry_wake(Some(now - Duration::from_millis(1)), now),
            Wake::Redraw
        ));
    }
}
