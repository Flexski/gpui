#![cfg(target_os = "ios")]
//! iOS and iPadOS platform implementation for GPUI.
//!
//! The renderer, the text system, task dispatch and the Keychain come from `gpui_apple`, shared
//! with `gpui_macos`. This crate adds what UIKit owns: the application delegate and its
//! lifecycle, a `UIWindow` hosting a view backed by a `CAMetalLayer`, `CADisplayLink` frame
//! pacing, raw touch delivery (GPUI's core turns touches into taps, scrolls and long presses),
//! safe-area insets and the on-screen keyboard.
//!
//! UIKit's coordinate system is in points with the origin at the top left, which is also GPUI's.

mod display;
mod keyboard;
mod platform;
mod window;

pub use platform::IosPlatform;
