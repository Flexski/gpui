use gpui::{Bounds, DisplayId, Pixels, PlatformDisplay, point, px, refresh_interval_from_hz, size};
use objc2::MainThreadMarker;
use objc2_ui_kit::UIScreen;
use std::time::Duration;
use uuid::Uuid;

/// The device's main screen. An iPhone or iPad has one; an external display is not supported.
#[derive(Debug)]
pub(crate) struct IosDisplay;

const MAIN_DISPLAY_ID: u64 = 1;

impl PlatformDisplay for IosDisplay {
    fn id(&self) -> DisplayId {
        DisplayId::new(MAIN_DISPLAY_ID)
    }

    fn uuid(&self) -> anyhow::Result<Uuid> {
        Ok(Uuid::from_u128(MAIN_DISPLAY_ID as u128))
    }

    fn bounds(&self) -> Bounds<Pixels> {
        let Some(mtm) = MainThreadMarker::new() else {
            return Bounds::default();
        };
        #[allow(deprecated, reason = "the one screen of a sceneless app")]
        let frame = UIScreen::mainScreen(mtm).bounds();
        Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(frame.size.width as f32), px(frame.size.height as f32)),
        }
    }

    fn refresh_interval(&self) -> Option<Duration> {
        let mtm = MainThreadMarker::new()?;
        #[allow(deprecated, reason = "the one screen of a sceneless app")]
        let hz = UIScreen::mainScreen(mtm).maximumFramesPerSecond();
        refresh_interval_from_hz(hz as f64)
    }
}
