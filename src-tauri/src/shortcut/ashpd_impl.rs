//! XDG Desktop Portal global-shortcut implementation (ashpd)
//!
//! Linux backend using the org.freedesktop.portal.GlobalShortcuts portal.
//! The compositor owns key capture: Handy only receives Activated /
//! Deactivated signals for shortcuts the user approved — the secure,
//! Wayland-native path (no global key hooks).
//!
//! The portal is session- and batch-oriented: shortcuts are bound as a set
//! via BindShortcuts, and a session can only be bound once. So instead of
//! per-key register/unregister, this backend rebuilds the whole session
//! whenever bindings change. mod.rs triggers rebuild_session() explicitly
//! AFTER settings are written to disk.
//!
//! On non-Linux platforms this module compiles as stubs that fall back to
//! the Tauri implementation, so the dispatcher in mod.rs needs no
//! platform-specific match arms.

#[cfg(target_os = "linux")]
mod linux_impl {
    use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
    use ashpd::desktop::{CreateSessionOptions, Session};
    use futures_util::StreamExt;
    use log::{debug, error, info, warn};
    use std::sync::Mutex;
    use tauri::AppHandle;
    use tokio::sync::mpsc;

    use crate::settings::{self, get_settings, KeyboardImplementation, ShortcutBinding};
    use crate::shortcut::handler::handle_shortcut_event;

    enum Command {
        RebuildSession,
        Suspend,
        Resume,
    }

    /// Sender to the portal task. A Mutex<Option<..>> (rather than OnceLock)
    /// so a failed task can clear it, allowing a later runtime switch back.
    static COMMAND_TX: Mutex<Option<mpsc::UnboundedSender<Command>>> = Mutex::new(None);

    /// Translate a Handy binding string into the XDG shortcuts-spec format:
    /// xkbcommon modifier names and keysym names (no XKB_KEY_ prefix), joined
    /// by '+'. E.g. "ctrl+alt+space" -> "Ctrl+Alt+space".
    ///
    /// Returns an empty String when the binding cannot be expressed; the
    /// portal then offers its own configuration UI instead of a wrong trigger.
    fn format_xdg_trigger(binding: &str) -> String {
        let parts: Vec<&str> = binding
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        let Some((key, modifiers)) = parts.split_last() else {
            return String::new();
        };

        let mut translated: Vec<String> = Vec::with_capacity(parts.len());
        for modifier in modifiers {
            let mapped = match modifier.to_lowercase().as_str() {
                "ctrl" | "control" => "Ctrl",
                "shift" => "Shift",
                "alt" | "option" => "Alt",
                "super" | "win" | "windows" | "cmd" | "command" | "meta" => "Super",
                other => {
                    warn!("xdg trigger: unsupported modifier '{other}' in '{binding}'");
                    return String::new();
                }
            };
            if !translated.iter().any(|t| t == mapped) {
                translated.push(mapped.to_string());
            }
        }

        let key_lower = key.to_lowercase();
        let main_key = match key_lower.as_str() {
            "enter" | "return" => "Return".to_string(),
            "esc" | "escape" => "Escape".to_string(),
            "space" => "space".to_string(), // xkbcommon keysym is lowercase
            "tab" => "Tab".to_string(),
            "backspace" => "BackSpace".to_string(),
            "delete" | "del" => "Delete".to_string(),
            "insert" => "Insert".to_string(),
            "home" => "Home".to_string(),
            "end" => "End".to_string(),
            "up" => "Up".to_string(),
            "down" => "Down".to_string(),
            "left" => "Left".to_string(),
            "right" => "Right".to_string(),
            "pageup" | "page_up" => "Page_Up".to_string(),
            "pagedown" | "page_down" => "Page_Down".to_string(),
            "printscreen" | "print" => "Print".to_string(),
            "capslock" => "Caps_Lock".to_string(),
            "numlock" => "Num_Lock".to_string(),
            "scrolllock" => "Scroll_Lock".to_string(),
            _ => {
                if let Some(number) = key_lower.strip_prefix('f') {
                    match number.parse::<u8>() {
                        Ok(n) if (1..=35).contains(&n) => format!("F{n}"),
                        _ => key.to_string(),
                    }
                } else if key.chars().count() == 1 {
                    key.to_uppercase()
                } else {
                    key.to_string()
                }
            }
        };

        translated.push(main_key);
        translated.join("+")
    }

    /// Initialize the portal-backed shortcuts. On failure, fall back to the
    /// Tauri implementation and persist the fallback (mirroring handy-keys).
    pub fn init_shortcuts(app: &AppHandle) {
        let mut slot = COMMAND_TX.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|tx| !tx.is_closed()) {
            return; // Already running
        }
        let (tx, rx) = mpsc::unbounded_channel();
        *slot = Some(tx);
        drop(slot);

        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = run_portal(app.clone(), rx).await {
                error!("XDG Global Shortcuts portal unavailable: {e}");
                // Clear the dead sender so a later switch back can retry.
                if let Ok(mut slot) = COMMAND_TX.lock() {
                    *slot = None;
                }
                let mut settings = get_settings(&app);
                if settings.keyboard_implementation == KeyboardImplementation::Ashpd {
                    warn!("Falling back to Tauri global shortcut implementation and saving fallback to settings");
                    settings.keyboard_implementation = KeyboardImplementation::Tauri;
                    settings::write_settings(&app, settings);
                }
                crate::shortcut::tauri_impl::init_shortcuts(&app);
            }
        });
    }

    /// Create a fresh session and bind the shortcut set to it. A session can
    /// only be bound once (per the portal spec), hence rebuild = new session.
    async fn bind_session(
        bindings: &[ShortcutBinding],
        proxy: &GlobalShortcuts,
    ) -> Option<Session<GlobalShortcuts>> {
        let session = match proxy.create_session(CreateSessionOptions::default()).await {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to create XDG session: {e}");
                return None;
            }
        };

        let shortcuts: Vec<NewShortcut> = bindings
            .iter()
            .map(|b| {
                let trigger = format_xdg_trigger(&b.current_binding);
                let trigger_opt: Option<&str> = if trigger.is_empty() {
                    None
                } else {
                    Some(trigger.as_str())
                };
                NewShortcut::new(&b.id, &b.description).preferred_trigger(trigger_opt)
            })
            .collect();

        let request = match proxy
            .bind_shortcuts(&session, &shortcuts, None, BindShortcutsOptions::default())
            .await
        {
            Ok(req) => req,
            Err(e) => {
                error!("Failed to bind XDG shortcuts: {e}");
                return None;
            }
        };

        match request.response().await {
            Ok(_) => {
                info!("XDG Global Shortcuts session created and bound.");
                Some(session)
            }
            Err(e) => {
                error!("XDG Portal rejected shortcut binding or failed: {e}");
                None
            }
        }
    }

    async fn rebuild_session_internal(
        app: &AppHandle,
        proxy: &GlobalShortcuts,
        current_session: &mut Option<Session<GlobalShortcuts>>,
    ) {
        let settings = get_settings(app);
        let current_bindings: Vec<ShortcutBinding> = settings
            .bindings
            .iter()
            // "cancel" is dynamic and disabled on Linux, matching the other
            // backends; post-process is skipped while disabled.
            .filter(|(id, _)| {
                *id != "cancel"
                    && !(*id == "transcribe_with_post_process" && !settings.post_process_enabled)
            })
            .map(|(_, binding)| binding.clone())
            .collect();

        if let Some(old_session) = current_session.take() {
            if let Err(e) = old_session.close().await {
                error!("Failed to close old XDG session: {e}");
            }
        }
        *current_session = bind_session(&current_bindings, proxy).await;
    }

    /// Forward one portal signal into the shared handler. The portal reports
    /// only the shortcut ID; the trigger string is looked up for log parity.
    fn dispatch_event(app: &AppHandle, shortcut_id: &str, is_pressed: bool) {
        let hotkey_string = get_settings(app)
            .bindings
            .get(shortcut_id)
            .map(|b| b.current_binding.clone())
            .unwrap_or_else(|| shortcut_id.to_string());
        debug!(
            "xdg portal event: binding={}, shortcut={}, pressed={}",
            shortcut_id, hotkey_string, is_pressed
        );
        handle_shortcut_event(app, shortcut_id, &hotkey_string, is_pressed);
    }

    async fn run_portal(
        app: AppHandle,
        mut rx: mpsc::UnboundedReceiver<Command>,
    ) -> Result<(), String> {
        let proxy = GlobalShortcuts::new()
            .await
            .map_err(|e| format!("failed to create GlobalShortcuts proxy: {e}"))?;
        let mut current_session: Option<Session<GlobalShortcuts>> = None;
        let mut is_suspended = false;

        let act_proxy = proxy.clone();
        let act_app = app.clone();
        tauri::async_runtime::spawn(async move {
            match act_proxy.receive_activated().await {
                Ok(mut stream) => {
                    while let Some(sig) = stream.next().await {
                        dispatch_event(&act_app, sig.shortcut_id(), true);
                    }
                }
                Err(e) => error!("Failed to subscribe to XDG Activated signal: {e}"),
            }
        });

        let deact_proxy = proxy.clone();
        let deact_app = app.clone();
        tauri::async_runtime::spawn(async move {
            match deact_proxy.receive_deactivated().await {
                Ok(mut stream) => {
                    while let Some(sig) = stream.next().await {
                        dispatch_event(&deact_app, sig.shortcut_id(), false);
                    }
                }
                Err(e) => error!("Failed to subscribe to XDG Deactivated signal: {e}"),
            }
        });

        rebuild_session_internal(&app, &proxy, &mut current_session).await;

        while let Some(cmd) = rx.recv().await {
            match cmd {
                Command::RebuildSession => {
                    // While suspended, skip: Resume rebuilds from the latest
                    // settings anyway, so no change can be lost.
                    if !is_suspended {
                        rebuild_session_internal(&app, &proxy, &mut current_session).await;
                    }
                }
                Command::Suspend => {
                    if !is_suspended {
                        is_suspended = true;
                        if let Some(old_session) = current_session.take() {
                            let _ = old_session.close().await;
                        }
                    }
                }
                Command::Resume => {
                    if is_suspended {
                        is_suspended = false;
                        rebuild_session_internal(&app, &proxy, &mut current_session).await;
                    }
                }
            }
        }
        Ok(())
    }

    /// No-op by design: the portal binds shortcuts as a batch. mod.rs calls
    /// rebuild_session() AFTER settings are written.
    pub fn register_shortcut(_app: &AppHandle, _binding: ShortcutBinding) -> Result<(), String> {
        Ok(())
    }

    /// No-op by design; see register_shortcut.
    pub fn unregister_shortcut(_app: &AppHandle, _binding: ShortcutBinding) -> Result<(), String> {
        Ok(())
    }

    pub fn rebuild_session() -> Result<(), String> {
        send_command(Command::RebuildSession)
    }

    pub fn suspend_shortcuts() -> Result<(), String> {
        send_command(Command::Suspend)
    }

    pub fn resume_shortcuts() -> Result<(), String> {
        send_command(Command::Resume)
    }

    fn send_command(cmd: Command) -> Result<(), String> {
        let slot = COMMAND_TX
            .lock()
            .map_err(|_| "Failed to lock command sender")?;
        slot.as_ref()
            .ok_or_else(|| "XDG shortcut backend is not initialized".to_string())?
            .send(cmd)
            .map_err(|e| e.to_string())
    }

    /// Validate for the portal: reject combos it cannot express (unknown or
    /// side-specific modifiers, modifier-only combos) so the app's existing
    /// reset-to-default machinery handles them visibly.
    pub fn validate_shortcut(raw: &str) -> Result<(), String> {
        if raw.trim().is_empty() {
            return Err("Shortcut cannot be empty".into());
        }

        let parts: Vec<String> = raw.split('+').map(|p| p.trim().to_lowercase()).collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(format!("Invalid shortcut '{raw}'"));
        }

        let known_modifiers = [
            "ctrl", "control", "shift", "alt", "option", "meta", "command", "cmd", "super", "win",
            "windows",
        ];

        let main_key = parts
            .last()
            .expect("non-empty check above guarantees a part");
        if known_modifiers.contains(&main_key.as_str()) {
            return Err("XDG shortcuts must include a main key (letter, number, F-key, etc.) in addition to modifiers".into());
        }

        for part in &parts[..parts.len() - 1] {
            if !known_modifiers.contains(&part.as_str()) {
                return Err(format!(
                    "The '{part}' modifier is not supported by the XDG portal (side-specific keys like ctrl_right and fn cannot be expressed)"
                ));
            }
        }

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{format_xdg_trigger, validate_shortcut};

        #[test]
        fn formats_the_linux_default_shortcuts() {
            assert_eq!(format_xdg_trigger("ctrl+alt+space"), "Ctrl+Alt+space");
            assert_eq!(
                format_xdg_trigger("ctrl+alt+shift+space"),
                "Ctrl+Alt+Shift+space"
            );
            assert_eq!(format_xdg_trigger("escape"), "Escape");
        }

        #[test]
        fn translates_aliases_to_xkbcommon_names() {
            assert_eq!(format_xdg_trigger("cmd+enter"), "Super+Return");
            assert_eq!(format_xdg_trigger("option+shift+a"), "Alt+Shift+A");
            assert_eq!(format_xdg_trigger("ctrl+shift+esc"), "Ctrl+Shift+Escape");
            assert_eq!(format_xdg_trigger("super+tab"), "Super+Tab");
        }

        #[test]
        fn formats_special_and_function_keys() {
            assert_eq!(format_xdg_trigger("f13"), "F13");
            assert_eq!(format_xdg_trigger("ctrl+pageup"), "Ctrl+Page_Up");
            assert_eq!(format_xdg_trigger("capslock"), "Caps_Lock");
            assert_eq!(format_xdg_trigger("ctrl+backspace"), "Ctrl+BackSpace");
        }

        #[test]
        fn unknown_modifier_yields_no_trigger() {
            assert_eq!(format_xdg_trigger("fn+space"), "");
            assert_eq!(format_xdg_trigger(""), "");
        }

        #[test]
        fn rejects_side_specific_and_unknown_modifiers() {
            for raw in ["ctrl_right+space", "option_left+space", "fn+space"] {
                assert!(validate_shortcut(raw).is_err(), "{raw} should be rejected");
            }
        }

        #[test]
        fn rejects_modifier_only_combos() {
            assert!(validate_shortcut("ctrl+shift").is_err());
        }

        #[test]
        fn accepts_the_linux_defaults() {
            for raw in ["ctrl+alt+space", "ctrl+alt+shift+space", "escape", "f13"] {
                assert_eq!(validate_shortcut(raw), Ok(()), "{raw} should be accepted");
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::*;

#[cfg(not(target_os = "linux"))]
mod other_platforms {
    use log::warn;
    use tauri::AppHandle;

    use crate::settings::{self, get_settings, KeyboardImplementation, ShortcutBinding};

    pub fn init_shortcuts(app: &AppHandle) {
        warn!("XDG portal shortcuts are Linux-only; falling back to Tauri");
        let mut settings = get_settings(app);
        if settings.keyboard_implementation == KeyboardImplementation::Ashpd {
            settings.keyboard_implementation = KeyboardImplementation::Tauri;
            settings::write_settings(app, settings);
        }
        crate::shortcut::tauri_impl::init_shortcuts(app);
    }

    pub fn register_shortcut(_app: &AppHandle, _binding: ShortcutBinding) -> Result<(), String> {
        Ok(())
    }

    pub fn unregister_shortcut(_app: &AppHandle, _binding: ShortcutBinding) -> Result<(), String> {
        Ok(())
    }

    pub fn rebuild_session() -> Result<(), String> {
        Ok(())
    }

    pub fn suspend_shortcuts() -> Result<(), String> {
        Ok(())
    }

    pub fn resume_shortcuts() -> Result<(), String> {
        Ok(())
    }

    pub fn validate_shortcut(_raw: &str) -> Result<(), String> {
        Err("The XDG portal backend is only available on Linux".into())
    }
}

#[cfg(not(target_os = "linux"))]
pub use other_platforms::*;
