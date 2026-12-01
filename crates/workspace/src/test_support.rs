//! What the tests of the crate share.
use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, VisualTestContext};
use sandbox_settings::settings::Settings;

/// Presses and releases `key`, as a user does.
///
/// The release matters: GPUI clicks a focused element when Enter or Space is released, and
/// `simulate_keystrokes` only presses keys.
pub(crate) fn press(cx: &mut VisualTestContext, key: &str) {
    let keystroke = Keystroke::parse(key).unwrap();
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
}

/// Sets up the application's log store, which the application sets up once per process.
///
/// The log view reads the store. `logging::init` also installs the global subscriber and
/// replaces the panic hook: the tests keep their own panic reporting.
pub(crate) fn logs() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let report = std::panic::take_hook();
        let settings = Settings::default();
        crate::logging::init(None, settings.current_log_limit, settings.logging);
        std::panic::set_hook(report);
    });
}
