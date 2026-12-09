//! Lazy GPU creation for opt-in windows (`App::lazy_gpu`): the pure state machine here, and
//! the host side that creates the device through the same re-acquire path a lost surface
//! uses (`Host::reattach`), so a window has one GPU lifecycle however its device was made.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use super::Host;
use crate::window::handle::native_window_number;
use crate::window::state::FirstFrame;
use crate::window::surface::{
    Backoff, HiddenPace, LoopFrame, Native, Redraw, SurfaceRetries, TimerFrame, Win, drawable_size,
    max_surface_dim,
};

/// Where a window is in making its GPU device. `Eager` is every window that does not opt in
/// (and a CPU-first window before its handover); `Deferred` is an opt-in window created
/// hidden with no device yet; `Ready` has one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::window) enum LazyGpuState {
    #[default]
    Eager,
    Deferred,
    Ready,
}

/// What happened to a window whose GPU device may be deferred.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::window) enum LazyGpuEvent {
    /// The native window was created; `defer` is the host's `should_defer` answer.
    Created { defer: bool, size: (u32, u32), scale: f32, visible: bool },
    /// The window was resized (physical pixels), before or after its device was made.
    Resized { size: (u32, u32) },
    /// The window's scale factor changed.
    ScaleChanged { scale: f32 },
    /// The window came on screen (`true`) or left it (`false`).
    Visibility(bool),
    /// An explicit prewarm asked for the device before any present.
    Prewarm,
    /// A visible frame is about to draw.
    Present,
    /// The window's device is being given back, as `Host::release` does.
    Release,
    /// The host confirms the device and surface were made.
    Initialized,
}

/// What one [`LazyGpuEvent`] asks the host to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::window) enum LazyGpuEffect {
    None,
    /// Make the GPU device, surface and renderer now (`Host::reattach`).
    InitGpu,
    /// Give the device back through the usual release path.
    ReleaseDevice,
}

/// One window's lazy-GPU state: whether it opted in, its state, and the geometry and
/// visibility remembered while no device exists, applied when the device is made.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::window) struct LazyGpu {
    state: LazyGpuState,
    enabled: bool,
    size: (u32, u32),
    scale: f32,
    visible: bool,
}

impl LazyGpu {
    pub(in crate::window) fn new(enabled: bool) -> Self {
        Self { state: LazyGpuState::Eager, enabled, size: (1, 1), scale: 1.0, visible: false }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::window) fn state(self) -> LazyGpuState { self.state }

    pub(in crate::window) fn is_deferred(self) -> bool { self.state == LazyGpuState::Deferred }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::window) fn size(self) -> (u32, u32) { self.size }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::window) fn scale(self) -> f32 { self.scale }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::window) fn visible(self) -> bool { self.visible }

    /// Whether a window created now starts with no GPU device: opt-in, hidden, not a
    /// launcher (which renders a hidden first frame), and no retained device to reuse.
    pub(in crate::window) const fn should_defer(self, visible: bool, launcher: bool, has_gpu: bool) -> bool {
        self.enabled && !visible && !launcher && !has_gpu
    }

    pub(in crate::window) fn step(&mut self, event: LazyGpuEvent) -> LazyGpuEffect {
        match event {
            LazyGpuEvent::Created { defer, size, scale, visible } => {
                self.size = size;
                if scale > 0.0 && scale.is_finite() { self.scale = scale; }
                self.visible = visible;
                self.state = if defer { LazyGpuState::Deferred } else { LazyGpuState::Eager };
                LazyGpuEffect::None
            }
            LazyGpuEvent::Resized { size } => {
                self.size = size;
                LazyGpuEffect::None
            }
            LazyGpuEvent::ScaleChanged { scale } => {
                if scale > 0.0 && scale.is_finite() { self.scale = scale; }
                LazyGpuEffect::None
            }
            LazyGpuEvent::Visibility(visible) => {
                self.visible = visible;
                if visible && self.state == LazyGpuState::Deferred {
                    LazyGpuEffect::InitGpu
                } else {
                    LazyGpuEffect::None
                }
            }
            LazyGpuEvent::Prewarm | LazyGpuEvent::Present => {
                if self.state == LazyGpuState::Deferred {
                    LazyGpuEffect::InitGpu
                } else {
                    LazyGpuEffect::None
                }
            }
            LazyGpuEvent::Release => {
                self.visible = false;
                match self.state {
                    // Nothing was ever made: giving it back does nothing, and the window
                    // (with its remembered geometry) stays deferred.
                    LazyGpuState::Deferred => LazyGpuEffect::None,
                    LazyGpuState::Ready => {
                        self.state = LazyGpuState::Deferred;
                        LazyGpuEffect::ReleaseDevice
                    }
                    LazyGpuState::Eager => LazyGpuEffect::ReleaseDevice,
                }
            }
            LazyGpuEvent::Initialized => {
                self.state = LazyGpuState::Ready;
                LazyGpuEffect::None
            }
        }
    }
}

/// What `try_create` already made for the window that a deferred creation keeps: on macOS
/// the adopted panel and drop target, on Windows the custom frame, cloak and accessibility
/// timing. Elsewhere nothing.
#[cfg(target_os = "macos")]
type DeferredParts = (
    Option<crate::platform::macos::Panel>,
    Option<crate::platform::macos::drop::DropTarget>,
);
#[cfg(target_os = "windows")]
type DeferredParts = (
    Option<crate::platform::win32::CustomFrame>,
    crate::platform::win32::Cloak,
    crate::window::surface::native::A11yStart,
);
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
type DeferredParts = ();

impl Host {
    /// The rest of `try_create` for an opt-in window that starts hidden: the winit window,
    /// its OS hooks and the creation callbacks, but no GPU device, queue, swapchain or
    /// pipelines. The placeholder config carries the window's size until the device is made;
    /// `ensure_lazy_gpu` then takes the usual re-acquire path (`reattach`).
    pub(in crate::window) fn create_deferred_gpu(
        &mut self,
        event_loop: &ActiveEventLoop,
        window: Arc<Window>,
        a11y: Option<crate::a11y::Adapter>,
        _parts: DeferredParts,
        built: bool,
    ) -> Result<(), String> {
        let phys = window.inner_size();
        let size = drawable_size(None, (phys.width, phys.height), max_surface_dim(None));
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: wgpu::TextureFormat::Bgra8Unorm,
            width: size.0,
            height: size.1,
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: crate::window::surface::frame_latency(self.frame_latency),
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
            color_space: Default::default(),
        };
        let scale = window.scale_factor() as f32;
        {
            let rt = self.app.rt_mut();
            rt.set_system_dark(crate::platform::preferences::window_dark(&window, self.args.theme.as_deref()));
            rt.set_viewport((size.0 as f32 / scale, size.1 as f32 / scale), scale);
            // Reopening paints the settled state in its first frame (guarantee 8).
            if self.shown && !built { rt.settle_all(); }
        }
        self.shown = true;
        self.idle = true;
        self.app.set_live_visible(false);
        *self.native_handle.native.window.lock().unwrap() = Arc::downgrade(&window);
        self.native_handle.native.number.store(native_window_number(&window).unwrap_or(0), Ordering::Release);
        #[cfg(target_os = "macos")]
        let (panel, drop_target) = _parts;
        #[cfg(target_os = "macos")]
        let native = {
            let handle = self.native_handle.clone();
            Native {
                pacing: None,
                present: None,
                present_log: self.present_log.clone(),
                shadow: None,
                panel,
                materials: crate::system_material::macos::Materials::new(),
                help: Default::default(),
                full_screen: crate::window::chrome::mac::FullScreenWatch::new(&window),
                fn_key: if self.app.rt().modifier_keys() { crate::input::fn_key::FnKey::new(&window) } else { None },
                media_keys: if self.app.rt().media_keys() {
                    crate::input::media_keys::MediaKeys::new(&window, Arc::new(move || handle.send(crate::window::WakeEvent::App)))
                } else {
                    None
                },
                prime: crate::window::surface::native::Prime::Steady,
                launch_drawables: crate::window::surface::LaunchDrawables::Steady,
                _spot: crate::platform::macos::traffic_lights::Spot::new(&window),
                _drop: drop_target,
            }
        };
        #[cfg(target_os = "windows")]
        let native = {
            let (frame, cloak, a11y_start) = _parts;
            Native {
                cloak,
                frame,
                mode: crate::window::win32::handover::SurfaceMode::Gpu,
                a11y_start,
                last_maximized: window.is_maximized(),
                ..Default::default()
            }
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let native = Native::default();
        self.win = Some(Win {
            a11y,
            native,
            first_frame: FirstFrame::opened(crate::time::now()),
            surface: None,
            config,
            surface_ok: false,
            surface_retries: SurfaceRetries::for_mode(crate::gpu::fallback::GpuMode::Hardware),
            window,
            backoff: Backoff::default(),
            hidden_pace: HiddenPace::default(),
            cursor: crate::cursor::os::OsCursor::new(),
            alpha: None,
            corners: None,
            timer_frame: TimerFrame::default(),
            loop_frame: LoopFrame::default(),
            presented: None,
            #[cfg(target_os = "windows")]
            covered_draw: crate::window::win32::covered_draw::CoveredDraw::Current,
            redraw: std::cell::Cell::new(Redraw::Idle),
        });
        self.lazy_gpu.step(LazyGpuEvent::Created {
            defer: true,
            size,
            scale,
            visible: false,
        });
        self.apply_placement(event_loop);
        crate::marks::mark("window.created");
        if let Some(created) = self.on_created.take() { created(self.native_handle.clone()); }
        if let Some(on_window) = self.on_window.as_mut() { on_window(&self.native_handle); }
        self.creation_geometry();
        if let Some(w) = self.win.as_mut() {
            let size = w.window.inner_size();
            let scale = w.window.scale_factor() as f32;
            let rt = self.app.rt_mut();
            if size.width > 0 && size.height > 0 {
                w.resize_surface(None, size);
                rt.set_viewport((w.config.width as f32 / scale, w.config.height as f32 / scale), scale);
            }
            crate::window::chrome::sync_chrome_core(rt, w, self.chrome, self.titlebar);
            crate::window::sync_screen_origin_core(rt, &w.window);
            if w.window.has_focus() { self.app.window_focus(true); }
        }
        Ok(())
    }

    /// Makes this window's GPU device, surface and renderer if it was deferred, through
    /// `reattach`: the one re-acquire path a lost surface takes, so the placeholder config
    /// and the remembered size and scale become a real swapchain at the window's size.
    /// True when the window has a device (or never deferred one); false when making it
    /// failed and the next present should try again.
    pub(in crate::window) fn ensure_lazy_gpu(&mut self) -> bool {
        self.ensure_lazy_gpu_on(LazyGpuEvent::Present)
    }

    fn ensure_lazy_gpu_on(&mut self, event: LazyGpuEvent) -> bool {
        if !self.lazy_gpu.is_deferred() || self.win.is_none() { return true; }
        if self.lazy_gpu.step(event) != LazyGpuEffect::InitGpu { return true; }
        match self.reattach(crate::gpu::fallback::GpuMode::Hardware) {
            Ok(()) => {
                self.lazy_gpu.step(LazyGpuEvent::Initialized);
                self.app.rt_mut().set_renderer_kind(crate::RendererKind::Gpu);
                let viewport = self.win.as_ref().map(|w| {
                    let scale = w.window.scale_factor() as f32;
                    ((w.config.width as f32 / scale, w.config.height as f32 / scale), scale)
                });
                if let Some((viewport, scale)) = viewport {
                    self.app.rt_mut().set_viewport(viewport, scale);
                }
                true
            }
            Err(error) => {
                if self.is_terminal_gpu_policy() {
                    self.latch_loss_latch(
                        crate::render::loss_latch::GpuFailureKind::InitFailed,
                        error.message.clone(),
                    );
                } else {
                    eprintln!("rune: could not create the GPU for {}: {}", self.native_handle.key(), error.message);
                }
                false
            }
        }
    }

    /// An explicit prewarm (`WindowHandle::prewarm_gpu`): makes the deferred device now so
    /// the first show draws at once, and asks for a frame if the window is already showing.
    pub(in crate::window) fn prewarm_lazy_gpu(&mut self) {
        if self.ensure_lazy_gpu_on(LazyGpuEvent::Prewarm)
            && self.life.shown()
            && let Some(w) = &self.win
        {
            w.request_redraw();
        }
    }
}

#[cfg(test)]
#[path = "lazy_gpu_tests.rs"]
mod tests;
