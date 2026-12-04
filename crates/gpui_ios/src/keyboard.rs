use collections::HashMap;
use gpui::{KeybindingKeystroke, Keystroke, PlatformKeyboardLayout, PlatformKeyboardMapper};

/// The soft keyboard's layout. iOS exposes no stable identifier for the active software layout,
/// so every layout reports as the same one.
pub(crate) struct IosKeyboardLayout;

impl PlatformKeyboardLayout for IosKeyboardLayout {
    fn id(&self) -> &str {
        "ios.software-keyboard"
    }

    fn name(&self) -> &str {
        "iOS Keyboard"
    }
}

/// Keystrokes from a hardware or software keyboard already name the key that was typed, so
/// there is nothing to remap.
pub(crate) struct IosKeyboardMapper;

impl PlatformKeyboardMapper for IosKeyboardMapper {
    fn map_key_equivalent(
        &self,
        keystroke: Keystroke,
        _use_key_equivalents: bool,
    ) -> KeybindingKeystroke {
        KeybindingKeystroke::from_keystroke(keystroke)
    }

    fn get_key_equivalents(&self) -> Option<&HashMap<char, char>> {
        None
    }
}
