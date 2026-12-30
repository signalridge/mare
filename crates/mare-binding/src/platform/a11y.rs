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

/// Asks the OS once for screen-reader presence and the system reduce-motion setting within `limit`.
#[cfg(any(target_os = "macos", windows))]
pub async fn probe_a11y(limit: std::time::Duration) -> A11yPrefs {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Native calls cannot be cancelled. A detached thread avoids waiting for a blocked OS probe
    // when the Tokio runtime shuts down.
    let _ = std::thread::Builder::new().name("a11y-probe".into()).spawn(move || {
        let _ = tx.send(probe_native());
    });
    tokio::time::timeout(limit, rx).await.ok().and_then(Result::ok).unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn probe_native() -> A11yPrefs {
    let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
    A11yPrefs {
        screen_reader: Some(ws.isVoiceOverEnabled()),
        prefers_reduced_motion: Some(ws.accessibilityDisplayShouldReduceMotion()),
    }
}

#[cfg(any(target_os = "linux", windows))]
fn combine_bool(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

#[cfg(windows)]
fn probe_native() -> A11yPrefs {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SPI_GETSCREENREADER};

    let screen_reader = combine_bool(system_param_bool(SPI_GETSCREENREADER), super::a11y_windows::narrator_running());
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

/// Bounds each accessibility fact independently to `deadline` so one slow service cannot discard
/// the other fact's answer.
#[cfg(any(target_os = "linux", test))]
async fn probe_pair_until(
    deadline: tokio::time::Instant,
    screen_reader: impl std::future::Future<Output = Option<bool>>,
    prefers_reduced_motion: impl std::future::Future<Output = Option<bool>>,
) -> A11yPrefs {
    let (screen_reader, prefers_reduced_motion) =
        tokio::join!(async { tokio::time::timeout_at(deadline, screen_reader).await.ok().flatten() }, async {
            tokio::time::timeout_at(deadline, prefers_reduced_motion).await.ok().flatten()
        },);
    A11yPrefs { screen_reader, prefers_reduced_motion }
}

/// Asks the OS once for screen-reader presence and the system reduce-motion setting within `limit`.
#[cfg(target_os = "linux")]
pub async fn probe_a11y(limit: std::time::Duration) -> A11yPrefs {
    let deadline = tokio::time::Instant::now() + limit;
    let Ok(Ok(connection)) = tokio::time::timeout_at(deadline, zbus::Connection::session()).await else {
        return A11yPrefs::default();
    };
    let atspi = async {
        let proxy = zbus::Proxy::new(&connection, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status").await.ok()?;
        // Prefer the reader-specific signal. Some AT-SPI setups expose only IsEnabled, which can
        // also indicate other assistive tools, so err on the side of reducing motion.
        match proxy.get_property::<bool>("ScreenReaderEnabled").await {
            Ok(enabled) => Some(enabled),
            Err(_) => proxy.get_property::<bool>("IsEnabled").await.ok(),
        }
    };
    let orca = async {
        let proxy = zbus::fdo::DBusProxy::new(&connection).await.ok()?;
        let names = proxy.list_names().await.ok()?;
        Some(names.iter().any(|name| matches!(name.as_str(), "org.gnome.Orca.Service" | "org.gnome.Orca1.Service")))
    };
    let screen_reader = async {
        tokio::pin!(atspi, orca);
        // A positive probe wins immediately, even if the other probe is unresponsive.
        tokio::select! {
            result = &mut atspi => if result == Some(true) { Some(true) } else { combine_bool(result, orca.await) },
            result = &mut orca => if result == Some(true) { Some(true) } else { combine_bool(result, atspi.await) },
        }
    };
    let reduced_motion = async {
        let proxy = zbus::Proxy::new(
            &connection,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
        )
        .await
        .ok()?;
        let val: zbus::OwnedVariant =
            proxy.call("ReadOne", &("org.gnome.desktop.interface", "enable-animations")).await.ok()?;
        bool::try_from(val).ok().map(|enabled| !enabled)
    };
    probe_pair_until(deadline, screen_reader, reduced_motion).await
}

/// Asks the OS once for screen-reader presence and the system reduce-motion setting within `limit`.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub async fn probe_a11y(_limit: std::time::Duration) -> A11yPrefs {
    A11yPrefs::default()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn probe_pair_until_keeps_ready_fact_when_other_hangs() {
        let limit = Duration::from_millis(450);

        let start = tokio::time::Instant::now();
        let prefs = probe_pair_until(start + limit, std::future::ready(Some(true)), std::future::pending()).await;
        assert_eq!(prefs, A11yPrefs { screen_reader: Some(true), prefers_reduced_motion: None });
        assert_eq!(tokio::time::Instant::now() - start, limit);

        let start = tokio::time::Instant::now();
        let prefs = probe_pair_until(start + limit, std::future::pending(), std::future::ready(Some(true))).await;
        assert_eq!(prefs, A11yPrefs { screen_reader: None, prefers_reduced_motion: Some(true) });
        assert_eq!(tokio::time::Instant::now() - start, limit);
    }
}
