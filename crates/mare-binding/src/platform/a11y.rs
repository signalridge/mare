//! OS accessibility preference probe (screen reader and system reduce-motion).
//!
//! Runs off the first-frame path. On macOS and Windows, blocking native calls run on a detached
//! thread so a hung OS call cannot block runtime shutdown or exceed the caller's timeout.

/// OS-reported accessibility signals. `None` means unknown (query failed, timed out, or unsupported).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct A11yPrefs {
    pub screen_reader: Option<bool>,
    pub prefers_reduced_motion: Option<bool>,
}

/// Asks the OS once for screen-reader presence and the system reduce-motion setting.
/// Unbounded by itself: the caller wraps it in `tokio::time::timeout`.
#[cfg(any(target_os = "macos", windows))]
pub async fn probe_a11y() -> A11yPrefs {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Native calls cannot be cancelled. A detached thread avoids waiting for a blocked OS probe
    // when the Tokio runtime shuts down.
    let _ = std::thread::Builder::new().name("a11y-probe".into()).spawn(move || {
        let _ = tx.send(probe_native());
    });
    rx.await.unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn probe_native() -> A11yPrefs {
    let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
    A11yPrefs {
        screen_reader: Some(ws.isVoiceOverEnabled()),
        prefers_reduced_motion: Some(ws.accessibilityDisplayShouldReduceMotion()),
    }
}

#[cfg(windows)]
fn probe_native() -> A11yPrefs {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SPI_GETSCREENREADER};

    let screen_reader = match (system_param_bool(SPI_GETSCREENREADER), super::a11y_windows::narrator_running()) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    };
    // Deliberate extension (no agent reference probes Windows reduce-motion): query the
    // system-wide "Animation effects" switch as the counterpart of macOS Reduce Motion and
    // GNOME enable-animations.
    let prefers_reduced_motion = system_param_bool(SPI_GETCLIENTAREAANIMATION).map(|enabled| !enabled);
    A11yPrefs { screen_reader, prefers_reduced_motion }
}

#[cfg(windows)]
fn system_param_bool(
    action: windows_sys::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_ACTION,
) -> Option<bool> {
    let mut enabled: windows_sys::core::BOOL = 0;
    // SAFETY: SPI_GETSCREENREADER and SPI_GETCLIENTAREAANIMATION write one BOOL to this valid,
    // aligned pointer.
    let ok = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SystemParametersInfoW(
            action,
            0,
            (&mut enabled as *mut windows_sys::core::BOOL).cast(),
            0,
        )
    };
    (ok != 0).then_some(enabled != 0)
}

#[cfg(not(any(target_os = "macos", windows)))]
pub async fn probe_a11y() -> A11yPrefs {
    A11yPrefs::default()
}
