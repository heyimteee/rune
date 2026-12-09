use super::{LazyGpu, LazyGpuEffect, LazyGpuEvent, LazyGpuState};

fn deferred() -> LazyGpu {
    let mut lazy = LazyGpu::new(true);
    assert!(lazy.should_defer(false, false, false));
    assert_eq!(
        lazy.step(LazyGpuEvent::Created { defer: true, size: (800, 600), scale: 2.0, visible: false }),
        LazyGpuEffect::None,
    );
    lazy
}

#[test]
fn lazy_gpu_is_off_by_default_and_never_defers() {
    let app = crate::App::new(crate::AppSpec::new("plain", (200.0, 100.0), || (), |_, _| crate::el()));
    assert!(!app.lazy_gpu, "an app that never opts in keeps the eager GPU path");

    let mut lazy = LazyGpu::new(false);
    assert!(!lazy.should_defer(false, false, false), "disabled: a hidden window still creates its GPU");
    assert_eq!(
        lazy.step(LazyGpuEvent::Created { defer: false, size: (800, 600), scale: 2.0, visible: false }),
        LazyGpuEffect::None,
    );
    assert_eq!(lazy.state(), LazyGpuState::Eager);
    assert_eq!(lazy.step(LazyGpuEvent::Present), LazyGpuEffect::None);
    assert_eq!(lazy.step(LazyGpuEvent::Initialized), LazyGpuEffect::None);
    assert_eq!(lazy.state(), LazyGpuState::Ready);
}

#[test]
fn window_spec_forwards_lazy_gpu_to_its_app() {
    let window = crate::WindowSpec::new(
        "dock",
        crate::AppSpec::new("dock", (200.0, 100.0), || (), |_, _| crate::el()),
    )
    .lazy_gpu(true);
    assert!(window.app.lazy_gpu);
    let off = crate::WindowSpec::new(
        "dock-off",
        crate::AppSpec::new("dock-off", (200.0, 100.0), || (), |_, _| crate::el()),
    )
    .lazy_gpu(false);
    assert!(!off.app.lazy_gpu);
}

#[test]
fn a_visible_launcher_or_existing_gpu_never_defers() {
    let lazy = LazyGpu::new(true);
    assert!(!lazy.should_defer(true, false, false), "visible at creation: the GPU is made at once");
    assert!(!lazy.should_defer(false, true, false), "a launcher renders its hidden first frame");
    assert!(!lazy.should_defer(false, false, true), "a retained GPU is reused, not deferred past");
}

#[test]
fn hidden_creation_defers_and_remembers_resize_scale_and_visibility() {
    let mut lazy = deferred();
    assert!(lazy.is_deferred());

    assert_eq!(lazy.step(LazyGpuEvent::Resized { size: (1024, 768) }), LazyGpuEffect::None);
    assert_eq!(lazy.size(), (1024, 768), "a resize before first init is remembered");
    assert_eq!(lazy.step(LazyGpuEvent::ScaleChanged { scale: 1.5 }), LazyGpuEffect::None);
    assert_eq!(lazy.scale(), 1.5, "a scale change before first init is remembered");
    assert_eq!(lazy.step(LazyGpuEvent::ScaleChanged { scale: 0.0 }), LazyGpuEffect::None);
    assert_eq!(lazy.scale(), 1.5, "a zero scale is not a real display change");
    assert!(!lazy.visible());

    // Releasing a GPU that was never made is a no-op: still deferred, geometry kept.
    assert_eq!(lazy.step(LazyGpuEvent::Release), LazyGpuEffect::None);
    assert!(lazy.is_deferred());
    assert_eq!(lazy.size(), (1024, 768));
}

#[test]
fn first_present_initializes_once() {
    let mut lazy = deferred();
    assert_eq!(lazy.step(LazyGpuEvent::Visibility(true)), LazyGpuEffect::InitGpu);
    assert!(lazy.visible());
    assert!(lazy.is_deferred(), "still deferred until the host confirms init ran");

    assert_eq!(lazy.step(LazyGpuEvent::Initialized), LazyGpuEffect::None);
    assert_eq!(lazy.state(), LazyGpuState::Ready);
    assert_eq!(lazy.step(LazyGpuEvent::Present), LazyGpuEffect::None, "a second present makes nothing");
    assert_eq!(lazy.step(LazyGpuEvent::Prewarm), LazyGpuEffect::None);
}

#[test]
fn explicit_prewarm_initializes_before_any_visible_present() {
    let mut lazy = deferred();
    assert_eq!(lazy.step(LazyGpuEvent::Prewarm), LazyGpuEffect::InitGpu);
    assert!(!lazy.visible(), "a prewarm does not show the window");
    assert_eq!(lazy.step(LazyGpuEvent::Initialized), LazyGpuEffect::None);
    assert_eq!(lazy.step(LazyGpuEvent::Present), LazyGpuEffect::None);
}

#[test]
fn a_failed_init_stays_deferred_so_the_next_present_retries() {
    let mut lazy = deferred();
    assert_eq!(lazy.step(LazyGpuEvent::Present), LazyGpuEffect::InitGpu);
    // No Initialized confirmation: the host's init failed, so the next present asks again.
    assert_eq!(lazy.step(LazyGpuEvent::Present), LazyGpuEffect::InitGpu);
    assert!(lazy.is_deferred());
}

#[test]
fn release_after_init_returns_to_the_uninitialized_state() {
    let mut lazy = deferred();
    assert_eq!(lazy.step(LazyGpuEvent::Resized { size: (640, 480) }), LazyGpuEffect::None);
    assert_eq!(lazy.step(LazyGpuEvent::Present), LazyGpuEffect::InitGpu);
    assert_eq!(lazy.step(LazyGpuEvent::Initialized), LazyGpuEffect::None);

    assert_eq!(lazy.step(LazyGpuEvent::Release), LazyGpuEffect::ReleaseDevice);
    assert!(lazy.is_deferred());
    assert_eq!(lazy.size(), (640, 480), "the size it released at is remembered for the next init");
    assert!(!lazy.visible());
    // And releasing again is the uninitialized no-op.
    assert_eq!(lazy.step(LazyGpuEvent::Release), LazyGpuEffect::None);
}
