use crate::{
    display::IosDisplay,
    keyboard::{IosKeyboardLayout, IosKeyboardMapper},
    window::{IosWindow, WindowInner},
};
use anyhow::anyhow;
use futures::channel::oneshot;
use gpui::{
    Action, AnyWindowHandle, AppLifecyclePhase, BackgroundExecutor, ClipboardItem, CursorStyle,
    ForegroundExecutor, Keymap, Menu, MenuItem, OperatingSystem, PathPromptOptions, Platform,
    PlatformDisplay, PlatformInfo, PlatformKeyboardLayout, PlatformKeyboardMapper, PlatformTarget,
    PlatformTextSystem, PlatformWindow, PowerMode, Result, Task, ThermalState, WindowAppearance,
    WindowParams,
};
use gpui_apple::{
    AppleActivity, AppleDispatcher, keychain, main_thread_marker, metal_renderer as renderer,
    process_info::{self, ProcessInfoObserver},
};
use objc2::{
    ClassType, MainThreadMarker, MainThreadOnly, define_class, rc::Retained, runtime::AnyObject,
};
use objc2_foundation::{NSBundle, NSDictionary, NSObjectProtocol, NSString, NSURL};
use objc2_ui_kit::{UIApplication, UIApplicationDelegate};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
};

/// State the application delegate shares with the platform. UIKit creates the delegate itself,
/// so the two meet through this main-thread singleton.
pub(crate) struct Shared {
    finish_launching: RefCell<Option<Box<dyn FnOnce()>>>,
    open_urls: RefCell<Option<Box<dyn FnMut(Vec<String>)>>>,
    lifecycle: RefCell<Option<Box<dyn FnMut(AppLifecyclePhase)>>>,
    memory_warning: RefCell<Option<Box<dyn FnMut()>>>,
    windows: RefCell<Vec<(AnyWindowHandle, Weak<WindowInner>)>>,
    renderer_context: renderer::Context,
}

thread_local! {
    static SHARED: Rc<Shared> = Rc::new(Shared {
        finish_launching: RefCell::new(None),
        open_urls: RefCell::new(None),
        lifecycle: RefCell::new(None),
        memory_warning: RefCell::new(None),
        windows: RefCell::new(Vec::new()),
        renderer_context: renderer::Context::default(),
    });
}

fn shared() -> Rc<Shared> {
    SHARED.with(Rc::clone)
}

impl Shared {
    fn live_windows(&self) -> Vec<Rc<WindowInner>> {
        let mut windows = self.windows.borrow_mut();
        windows.retain(|(_, window)| window.strong_count() > 0);
        windows
            .iter()
            .filter_map(|(_, window)| window.upgrade())
            .collect()
    }

    fn phase(&self, phase: AppLifecyclePhase) {
        for window in self.live_windows() {
            match phase {
                AppLifecyclePhase::Active => {
                    window.set_presenting(true);
                    window.set_active(true);
                }
                AppLifecyclePhase::Inactive => window.set_active(false),
                AppLifecyclePhase::Background => {
                    window.set_active(false);
                    window.set_presenting(false);
                }
                AppLifecyclePhase::Foreground => window.set_presenting(true),
                AppLifecyclePhase::Disconnected => {}
            }
        }
        // Take the callback in its own statement: a temporary in an `if let` scrutinee would
        // keep the borrow alive through the body and panic when the callback is put back.
        let callback = self.lifecycle.borrow_mut().take();
        if let Some(mut callback) = callback {
            callback(phase);
            let mut slot = self.lifecycle.borrow_mut();
            if slot.is_none() {
                *slot = Some(callback);
            }
        }
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements.
    #[unsafe(super(objc2_ui_kit::UIResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "GpuiAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl UIApplicationDelegate for AppDelegate {
        #[unsafe(method(application:didFinishLaunchingWithOptions:))]
        fn did_finish_launching(
            &self,
            _application: &UIApplication,
            _options: Option<&AnyObject>,
        ) -> bool {
            let callback = shared().finish_launching.borrow_mut().take();
            if let Some(callback) = callback {
                callback();
            }
            true
        }

        #[unsafe(method(applicationDidBecomeActive:))]
        fn did_become_active(&self, _application: &UIApplication) {
            shared().phase(AppLifecyclePhase::Active);
        }

        #[unsafe(method(applicationWillResignActive:))]
        fn will_resign_active(&self, _application: &UIApplication) {
            shared().phase(AppLifecyclePhase::Inactive);
        }

        #[unsafe(method(applicationDidEnterBackground:))]
        fn did_enter_background(&self, _application: &UIApplication) {
            shared().phase(AppLifecyclePhase::Background);
        }

        #[unsafe(method(applicationWillEnterForeground:))]
        fn will_enter_foreground(&self, _application: &UIApplication) {
            shared().phase(AppLifecyclePhase::Foreground);
        }

        #[unsafe(method(applicationDidReceiveMemoryWarning:))]
        fn did_receive_memory_warning(&self, _application: &UIApplication) {
            let shared = shared();
            let callback = shared.memory_warning.borrow_mut().take();
            if let Some(mut callback) = callback {
                callback();
                let mut slot = shared.memory_warning.borrow_mut();
                if slot.is_none() {
                    *slot = Some(callback);
                }
            }
        }
    }
);

pub struct IosPlatform {
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    thermal_observer: RefCell<Option<ProcessInfoObserver>>,
    power_observer: RefCell<Option<ProcessInfoObserver>>,
    keyboard_mapper: Rc<IosKeyboardMapper>,
    mtm: MainThreadMarker,
}

impl IosPlatform {
    pub fn new(headless: bool) -> Self {
        let mtm = main_thread_marker().expect("iOS platform not created on the main thread");
        let dispatcher = Arc::new(AppleDispatcher::new());

        #[cfg(feature = "font-kit")]
        let text_system: Arc<dyn PlatformTextSystem> = Arc::new(gpui_apple::AppleTextSystem::new());
        #[cfg(not(feature = "font-kit"))]
        let text_system: Arc<dyn PlatformTextSystem> = {
            if !headless {
                log::warn!(
                    "gpui_ios was compiled without the `font-kit` feature, so no text will be rendered."
                );
            }
            Arc::new(gpui::NoopTextSystem::new())
        };
        let _ = headless;

        Self {
            background_executor: BackgroundExecutor::new(dispatcher.clone()),
            foreground_executor: ForegroundExecutor::new(dispatcher),
            text_system,
            thermal_observer: RefCell::new(None),
            power_observer: RefCell::new(None),
            keyboard_mapper: Rc::new(IosKeyboardMapper),
            mtm,
        }
    }
}

impl Platform for IosPlatform {
    fn platform_info(&self) -> PlatformInfo {
        PlatformInfo {
            os: OperatingSystem::Ios,
            target: PlatformTarget::Native,
        }
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.background_executor.clone()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn FnOnce()>) {
        *shared().finish_launching.borrow_mut() = Some(on_finish_launching);
        let delegate = NSString::from_class(AppDelegate::class());
        // UIKit owns the process from here: `UIApplicationMain` never returns.
        UIApplication::main(None, Some(&delegate), self.mtm);
    }

    fn quit(&self) {
        // An iOS app does not quit itself; the user does that from the app switcher.
        log::info!("ignoring a request to quit: iOS apps are closed by the user");
    }

    fn restart(&self, _binary_path: Option<PathBuf>, _arguments: Vec<std::ffi::OsString>) {}

    fn activate(&self, _ignoring_other_apps: bool) {}

    fn hide(&self) {}

    fn hide_other_apps(&self) {}

    fn unhide_other_apps(&self) {}

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        vec![Rc::new(IosDisplay)]
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(IosDisplay))
    }

    fn on_displays_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn active_window(&self) -> Option<AnyWindowHandle> {
        let shared = shared();
        let windows = shared.windows.borrow();
        windows
            .iter()
            .rev()
            .find(|(_, window)| window.strong_count() > 0)
            .map(|(handle, _)| *handle)
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        let shared = shared();
        let (window, weak) = IosWindow::open(shared.renderer_context.clone(), &options)?;
        shared.windows.borrow_mut().push((handle, weak));
        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> WindowAppearance {
        use objc2_ui_kit::{UIScreen, UITraitEnvironment, UIUserInterfaceStyle};
        #[allow(deprecated, reason = "the one screen of a sceneless app")]
        let screen = UIScreen::mainScreen(self.mtm);
        // SAFETY: a plain getter on the main thread.
        match unsafe { screen.traitCollection().userInterfaceStyle() } {
            UIUserInterfaceStyle::Dark => WindowAppearance::Dark,
            _ => WindowAppearance::Light,
        }
    }

    fn open_url(&self, url: &str) {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else {
            log::error!("cannot open an invalid URL");
            return;
        };
        let application = UIApplication::sharedApplication(self.mtm);
        // SAFETY: an empty options dictionary and no completion handler are both allowed.
        unsafe {
            application.openURL_options_completionHandler(&url, &NSDictionary::new(), None);
        }
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        *shared().open_urls.borrow_mut() = Some(callback);
    }

    fn register_url_scheme(&self, _url: &str) -> Task<Result<()>> {
        // A URL scheme is declared in Info.plist, never at run time.
        Task::ready(Err(anyhow!("iOS registers URL schemes in Info.plist")))
    }

    fn prompt_for_paths(
        &self,
        _options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        // The Files-app document picker arrives with local-file import (milestone M3 onwards).
        let (sender, receiver) = oneshot::channel();
        sender
            .send(Err(anyhow!("choosing files is not implemented on iOS yet")))
            .ok();
        receiver
    }

    fn prompt_for_new_path(
        &self,
        _directory: &Path,
        _suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let (sender, receiver) = oneshot::channel();
        sender
            .send(Err(anyhow!("saving files is not implemented on iOS yet")))
            .ok();
        receiver
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        false
    }

    fn reveal_path(&self, _path: &Path) {}

    fn open_with_system(&self, _path: &Path) {}

    fn on_quit(&self, _callback: Box<dyn FnMut() -> bool>) {}

    fn on_reopen(&self, _callback: Box<dyn FnMut()>) {}

    fn on_system_sleep(&self, _callback: Box<dyn FnMut()>) {}

    fn on_system_wake(&self, _callback: Box<dyn FnMut()>) {}

    fn on_app_lifecycle(&self, callback: Box<dyn FnMut(AppLifecyclePhase)>) {
        *shared().lifecycle.borrow_mut() = Some(callback);
    }

    fn on_memory_warning(&self, callback: Box<dyn FnMut()>) {
        *shared().memory_warning.borrow_mut() = Some(callback);
    }

    fn set_menus(&self, _menus: Vec<Menu>, _keymap: &Keymap) {}

    fn set_dock_menu(&self, _menu: Vec<MenuItem>, _keymap: &Keymap) {}

    fn on_app_menu_action(&self, _callback: Box<dyn FnMut(&dyn Action)>) {}

    fn on_will_open_app_menu(&self, _callback: Box<dyn FnMut()>) {}

    fn on_validate_app_menu_command(&self, _callback: Box<dyn FnMut(&dyn Action) -> bool>) {}

    fn thermal_state(&self) -> ThermalState {
        process_info::thermal_state()
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        let observer = process_info::observe_thermal_state(&self.foreground_executor, callback);
        *self.thermal_observer.borrow_mut() = Some(observer);
    }

    fn power_mode(&self) -> PowerMode {
        process_info::power_mode()
    }

    fn on_power_mode_change(&self, callback: Box<dyn FnMut()>) {
        let observer = process_info::observe_power_mode(&self.foreground_executor, callback);
        *self.power_observer.borrow_mut() = Some(observer);
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<gpui::ActivityGuard>> {
        Task::ready(Ok(AppleActivity::begin(
            reason,
            objc2_foundation::NSActivityOptions::UserInitiated,
        )))
    }

    fn app_path(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(
            NSBundle::mainBundle().bundlePath().to_string(),
        ))
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        let path = self.app_path()?.join(name);
        anyhow::ensure!(path.exists(), "resource not found");
        Ok(path)
    }

    fn set_cursor_style(&self, _style: CursorStyle) {}

    fn hide_cursor_until_mouse_moves(&self) {}

    fn show_cursor(&self) {}

    fn is_cursor_visible(&self) -> bool {
        false
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        true
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        None
    }

    fn write_to_clipboard(&self, _item: ClipboardItem) {}

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        let (url, username, password) = (url.to_string(), username.to_string(), password.to_vec());
        self.background_executor
            .spawn(async move { Ok(keychain::write_credentials(&url, &username, &password)?) })
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_string();
        self.background_executor
            .spawn(async move { Ok(keychain::read_credentials(&url)?) })
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        let url = url.to_string();
        self.background_executor
            .spawn(async move { Ok(keychain::delete_credentials(&url)?) })
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(IosKeyboardLayout)
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        self.keyboard_mapper.clone()
    }

    fn on_keyboard_layout_change(&self, _callback: Box<dyn FnMut()>) {}
}

#[allow(dead_code)]
fn _assert_delegate_class(_: &Retained<AppDelegate>) {}
