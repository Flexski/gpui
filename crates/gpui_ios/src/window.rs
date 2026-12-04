use crate::display::IosDisplay;
use anyhow::Context as _;
use collections::HashMap;
use gpui::{
    Bounds, Capslock, Corners, DevicePixels, DispatchEventResult, Edges, GpuSpecs, Modifiers,
    Pixels, PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow,
    Point, PromptButton, PromptLevel, RequestFrameOptions, Scene, Size, TextInputStateChange,
    TouchEvent, TouchId, TouchPhase, WindowAppearance, WindowBackgroundAppearance, WindowBounds,
    WindowInsets, WindowParams, WindowVisibility, point, px, size,
};
use gpui_apple::metal_renderer::{self as renderer, MetalRenderer};
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
    sel,
};
use objc2_core_foundation::CGRect;
use objc2_foundation::{NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes, NSSet};
use objc2_quartz_core::{CADisplayLink, CAMetalLayer};
use objc2_ui_kit::{
    UIEvent, UIScreen, UITouch, UITraitCollection, UITraitEnvironment, UIUserInterfaceStyle,
    UIView, UIViewController, UIWindow,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    UiKitWindowHandle, WindowHandle,
};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr::NonNull,
    rc::{Rc, Weak},
    sync::Arc,
};

type Callback<A, R = ()> = RefCell<Option<Box<dyn FnMut(A) -> R>>>;
type Callback0 = RefCell<Option<Box<dyn FnMut()>>>;

/// Calls a callback with the slot emptied, so the callback may reach back into the window
/// without a double borrow, and puts it back unless the callback installed a replacement.
fn fire<A, R>(slot: &Callback<A, R>, argument: A) -> Option<R> {
    let mut callback = slot.borrow_mut().take()?;
    let result = callback(argument);
    let mut slot = slot.borrow_mut();
    if slot.is_none() {
        *slot = Some(callback);
    }
    Some(result)
}

fn fire0(slot: &Callback0) {
    let Some(mut callback) = slot.borrow_mut().take() else {
        return;
    };
    callback();
    let mut slot = slot.borrow_mut();
    if slot.is_none() {
        *slot = Some(callback);
    }
}

#[derive(Default)]
struct Callbacks {
    request_frame: Callback<RequestFrameOptions>,
    input: Callback<PlatformInput, DispatchEventResult>,
    active_status: Callback<bool>,
    visibility: Callback<WindowVisibility>,
    resize: Callback<(Size<Pixels>, f32)>,
    insets: Callback<WindowInsets>,
    viewport: Callback0,
    appearance: Callback0,
    should_close: Callback<(), bool>,
    close: RefCell<Option<Box<dyn FnOnce()>>>,
}

#[derive(Clone, Copy, Default)]
struct Geometry {
    size: Size<Pixels>,
    scale: f32,
    safe_area: Edges<Pixels>,
}

pub(crate) struct WindowInner {
    view: Retained<GpuiView>,
    ui_window: Retained<UIWindow>,
    controller: Retained<UIViewController>,
    renderer: RefCell<MetalRenderer>,
    link: RefCell<Option<Retained<CADisplayLink>>>,
    geometry: Cell<Geometry>,
    input_handler: RefCell<Option<PlatformInputHandler>>,
    touch_ids: RefCell<HashMap<usize, u64>>,
    next_touch_id: Cell<u64>,
    last_touch: Cell<Point<Pixels>>,
    active: Cell<bool>,
    visibility: Cell<WindowVisibility>,
    callbacks: Callbacks,
}

impl WindowInner {
    /// Reads the view's size, scale and safe area, and tells GPUI what changed.
    fn layout_changed(&self) {
        let bounds: CGRect = self.view.bounds();
        let scale = self.view.contentScaleFactor() as f32;
        let insets = self.view.safeAreaInsets();
        let new = Geometry {
            size: size(px(bounds.size.width as f32), px(bounds.size.height as f32)),
            scale,
            safe_area: Edges {
                top: px(insets.top as f32),
                right: px(insets.right as f32),
                bottom: px(insets.bottom as f32),
                left: px(insets.left as f32),
            },
        };
        let old = self.geometry.replace(new);
        if new.size == old.size && new.scale == old.scale && new.safe_area == old.safe_area {
            return;
        }
        let drawable = size(
            DevicePixels::from((f32::from(new.size.width) * scale).round() as i32),
            DevicePixels::from((f32::from(new.size.height) * scale).round() as i32),
        );
        self.renderer.borrow_mut().update_drawable_size(drawable);
        if new.size != old.size || new.scale != old.scale {
            fire(&self.callbacks.resize, (new.size, new.scale));
        }
        if new.safe_area != old.safe_area {
            fire(&self.callbacks.insets, self.insets());
            fire0(&self.callbacks.viewport);
        }
    }

    fn insets(&self) -> WindowInsets {
        WindowInsets {
            safe_area: self.geometry.get().safe_area,
            ime: Edges::default(),
            corner_radii: Corners::default(),
        }
    }

    /// One tick of the display link. GPUI draws only when something changed.
    fn step(&self) {
        let Some(mut callback) = self.callbacks.request_frame.borrow_mut().take() else {
            return;
        };
        callback(RequestFrameOptions::default());
        let mut slot = self.callbacks.request_frame.borrow_mut();
        if slot.is_none() {
            *slot = Some(callback);
        }
    }

    fn touches(&self, touches: &NSSet<UITouch>, phase: TouchPhase) {
        let view: &UIView = &self.view;
        for touch in touches.iter() {
            let key = Retained::as_ptr(&touch) as usize;
            let id = {
                let mut ids = self.touch_ids.borrow_mut();
                match ids.get(&key) {
                    Some(id) => *id,
                    None => {
                        let id = self.next_touch_id.get();
                        self.next_touch_id.set(id + 1);
                        ids.insert(key, id);
                        id
                    }
                }
            };
            if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                self.touch_ids.borrow_mut().remove(&key);
            }
            let location = touch.locationInView(Some(view));
            let position = point(px(location.x as f32), px(location.y as f32));
            self.last_touch.set(position);
            fire(
                &self.callbacks.input,
                PlatformInput::Touch(TouchEvent {
                    id: TouchId(id),
                    phase,
                    position,
                    predicted_position: None,
                    force: None,
                }),
            );
        }
    }

    pub(crate) fn set_active(&self, active: bool) {
        self.active.set(active);
        fire(&self.callbacks.active_status, active);
    }

    /// Pauses frame delivery while the app is not in the foreground. Submitting GPU work from
    /// the background makes iOS terminate the app.
    pub(crate) fn set_presenting(&self, presenting: bool) {
        if let Some(link) = &*self.link.borrow() {
            link.setPaused(!presenting);
        }
        let visibility = if presenting {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        };
        if self.visibility.replace(visibility) != visibility {
            fire(&self.callbacks.visibility, visibility);
        }
    }

    pub(crate) fn appearance_changed(&self) {
        fire0(&self.callbacks.appearance);
    }

    fn appearance(&self) -> WindowAppearance {
        let traits: Retained<UITraitCollection> = self.view.traitCollection();
        // SAFETY: a plain getter on the main thread.
        match unsafe { traits.userInterfaceStyle() } {
            UIUserInterfaceStyle::Dark => WindowAppearance::Dark,
            _ => WindowAppearance::Light,
        }
    }
}

struct ViewIvars {
    window: RefCell<Weak<WindowInner>>,
}

define_class!(
    // SAFETY: `UIView` has no subclassing requirements beyond calling super where documented.
    #[unsafe(super(UIView))]
    #[thread_kind = MainThreadOnly]
    #[name = "GpuiView"]
    #[ivars = ViewIvars]
    struct GpuiView;

    impl GpuiView {
        #[unsafe(method(layerClass))]
        fn layer_class() -> &'static AnyClass {
            CAMetalLayer::class()
        }

        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            let _: () = unsafe { msg_send![super(self), layoutSubviews] };
            if let Some(window) = self.window() {
                window.layout_changed();
            }
        }

        #[unsafe(method(safeAreaInsetsDidChange))]
        fn safe_area_insets_did_change(&self) {
            let _: () = unsafe { msg_send![super(self), safeAreaInsetsDidChange] };
            if let Some(window) = self.window() {
                window.layout_changed();
            }
        }

        #[unsafe(method(traitCollectionDidChange:))]
        fn trait_collection_did_change(&self, previous: Option<&UITraitCollection>) {
            let _: () = unsafe { msg_send![super(self), traitCollectionDidChange: previous] };
            if let Some(window) = self.window() {
                window.appearance_changed();
            }
        }

        #[unsafe(method(step:))]
        fn step(&self, _link: &CADisplayLink) {
            if let Some(window) = self.window() {
                window.step();
            }
        }

        #[unsafe(method(touchesBegan:withEvent:))]
        fn touches_began(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            if let Some(window) = self.window() {
                window.touches(touches, TouchPhase::Started);
            }
        }

        #[unsafe(method(touchesMoved:withEvent:))]
        fn touches_moved(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            if let Some(window) = self.window() {
                window.touches(touches, TouchPhase::Moved);
            }
        }

        #[unsafe(method(touchesEnded:withEvent:))]
        fn touches_ended(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            if let Some(window) = self.window() {
                window.touches(touches, TouchPhase::Ended);
            }
        }

        #[unsafe(method(touchesCancelled:withEvent:))]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            if let Some(window) = self.window() {
                window.touches(touches, TouchPhase::Cancelled);
            }
        }
    }

    unsafe impl NSObjectProtocol for GpuiView {}
);

impl GpuiView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            window: RefCell::new(Weak::new()),
        });
        // SAFETY: `initWithFrame:` is `UIView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn window(&self) -> Option<Rc<WindowInner>> {
        self.ivars().window.borrow().upgrade()
    }
}

pub(crate) struct IosWindow {
    inner: Rc<WindowInner>,
}

impl IosWindow {
    pub(crate) fn open(
        renderer_context: renderer::Context,
        params: &WindowParams,
    ) -> anyhow::Result<(Self, Weak<WindowInner>)> {
        let mtm = MainThreadMarker::new().context("iOS windows require the main thread")?;
        #[allow(deprecated, reason = "the one screen of a sceneless app")]
        let frame = UIScreen::mainScreen(mtm).bounds();

        let view = GpuiView::new(mtm, frame);
        view.setMultipleTouchEnabled(true);
        view.setOpaque(true);
        let layer = view
            .layer()
            .downcast::<CAMetalLayer>()
            .map_err(|_| anyhow::anyhow!("GpuiView's layer is not a CAMetalLayer"))?;
        let renderer = MetalRenderer::from_layer(renderer_context, &layer, false)?;

        #[allow(deprecated, reason = "the one window of a sceneless app")]
        let ui_window = UIWindow::initWithFrame(UIWindow::alloc(mtm), frame);
        let controller = UIViewController::new(mtm);
        let root: &UIView = &view;
        controller.setView(Some(root));
        ui_window.setRootViewController(Some(&controller));

        let inner = Rc::new(WindowInner {
            view: view.clone(),
            ui_window,
            controller,
            renderer: RefCell::new(renderer),
            link: RefCell::new(None),
            geometry: Cell::new(Geometry::default()),
            input_handler: RefCell::new(None),
            touch_ids: RefCell::new(HashMap::default()),
            next_touch_id: Cell::new(1),
            last_touch: Cell::new(Point::default()),
            active: Cell::new(false),
            visibility: Cell::new(WindowVisibility::Visible),
            callbacks: Callbacks::default(),
        });
        *view.ivars().window.borrow_mut() = Rc::downgrade(&inner);

        // SAFETY: `GpuiView` implements `step:`, and the main run loop outlives the link, which
        // `Drop` invalidates.
        let link = unsafe {
            let target = &*(Retained::as_ptr(&view) as *const AnyObject);
            let link = CADisplayLink::displayLinkWithTarget_selector(target, sel!(step:));
            link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes);
            link
        };
        *inner.link.borrow_mut() = Some(link);

        if params.show {
            inner.ui_window.makeKeyAndVisible();
        }
        view.layoutIfNeeded();
        inner.layout_changed();

        let weak = Rc::downgrade(&inner);
        Ok((Self { inner }, weak))
    }
}

impl Drop for IosWindow {
    fn drop(&mut self) {
        if let Some(link) = self.inner.link.borrow_mut().take() {
            link.invalidate();
        }
        self.inner.renderer.borrow().destroy();
        self.inner.ui_window.setHidden(true);
        let close = self.inner.callbacks.close.borrow_mut().take();
        if let Some(close) = close {
            close();
        }
    }
}

impl HasWindowHandle for IosWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let view = NonNull::from(&*self.inner.view).cast::<c_void>();
        let mut handle = UiKitWindowHandle::new(view);
        handle.ui_view_controller = Some(NonNull::from(&*self.inner.controller).cast());
        // SAFETY: the view and its controller live as long as the window.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::UiKit(handle)) })
    }
}

impl HasDisplayHandle for IosWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::uikit())
    }
}

impl PlatformWindow for IosWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(Point::default(), self.inner.geometry.get().size)
    }

    fn is_maximized(&self) -> bool {
        true
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Fullscreen(self.bounds())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.inner.geometry.get().size
    }

    fn insets(&self) -> WindowInsets {
        self.inner.insets()
    }

    fn on_insets_changed(&self, callback: Box<dyn FnMut(WindowInsets)>) {
        *self.inner.callbacks.insets.borrow_mut() = Some(callback);
    }

    fn on_visual_viewport_changed(&self, callback: Box<dyn FnMut()>) {
        *self.inner.callbacks.viewport.borrow_mut() = Some(callback);
    }

    fn resize(&mut self, _size: Size<Pixels>) {
        // The system owns an iOS window's size.
    }

    fn scale_factor(&self) -> f32 {
        self.inner.geometry.get().scale.max(1.0)
    }

    fn appearance(&self) -> WindowAppearance {
        self.inner.appearance()
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(IosDisplay))
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.inner.last_touch.get()
    }

    fn modifiers(&self) -> Modifiers {
        Modifiers::default()
    }

    fn capslock(&self) -> Capslock {
        Capslock::default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        *self.inner.input_handler.borrow_mut() = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.inner.input_handler.borrow_mut().take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        // UIAlertController arrives with the touch-usability milestone.
        None
    }

    fn activate(&self) {
        self.inner.ui_window.makeKeyAndVisible();
    }

    fn is_active(&self) -> bool {
        self.inner.active.get()
    }

    fn visibility(&self) -> WindowVisibility {
        self.inner.visibility.get()
    }

    fn is_hovered(&self) -> bool {
        false
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Opaque
    }

    fn set_title(&mut self, _title: &str) {}

    fn set_background_appearance(&self, _background_appearance: WindowBackgroundAppearance) {}

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {}

    fn is_fullscreen(&self) -> bool {
        true
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        *self.inner.callbacks.request_frame.borrow_mut() = Some(callback);
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        *self.inner.callbacks.input.borrow_mut() = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        *self.inner.callbacks.active_status.borrow_mut() = Some(callback);
    }

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        *self.inner.callbacks.visibility.borrow_mut() = Some(callback);
    }

    fn on_hover_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        let mut callback = callback;
        *self.inner.callbacks.resize.borrow_mut() =
            Some(Box::new(move |(size, scale)| callback(size, scale)));
    }

    fn on_moved(&self, _callback: Box<dyn FnMut()>) {}

    fn on_display_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        let mut callback = callback;
        *self.inner.callbacks.should_close.borrow_mut() = Some(Box::new(move |()| callback()));
    }

    fn on_hit_test_window_control(
        &self,
        _callback: Box<dyn FnMut() -> Option<gpui::WindowControlArea>>,
    ) {
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        *self.inner.callbacks.close.borrow_mut() = Some(callback);
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        *self.inner.callbacks.appearance.borrow_mut() = Some(callback);
    }

    fn draw(&self, scene: &Scene) {
        self.inner.renderer.borrow_mut().draw(scene);
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.inner.renderer.borrow().sprite_atlas().clone()
    }

    fn can_release_idle_gpu_memory(&self) -> bool {
        true
    }

    fn release_idle_gpu_memory(&self) {
        self.inner.renderer.borrow_mut().release_idle_targets();
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn text_input_state_changed(&self, _change: TextInputStateChange) {}
}
