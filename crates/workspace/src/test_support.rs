//! What the tests of the crate share.
use sandbox_settings::settings::Settings;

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
