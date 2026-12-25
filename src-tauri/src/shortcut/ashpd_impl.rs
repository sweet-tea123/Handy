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
//! Host identity: xdg-desktop-portal >= 1.21 refuses CreateSession without an
//! app id, and >= 1.20 expects non-sandboxed apps to declare one through
//! org.freedesktop.host.portal.Registry. We register on a private connection
//! before any portal call, so nothing else in the process can make us "too
//! late". The id must be backed by an installed com.pais.handy.desktop.
//!
//! Failure policy: the user's backend choice is never rewritten and we never
//! auto-switch implementations. Bind failures are logged and retried on the
//! next rebuild. Portal service restarts are detected via the bus name owner
//! and re-registered automatically (capped for a flapping service).
//! Infrastructure failures (D-Bus / portal unavailable) stop the task, with a
//! clear log. Switching backends stays the user's decision in Settings.
//!
//! On non-Linux platforms this module compiles as stubs that fall back to
//! the Tauri implementation, so the dispatcher in mod.rs needs no
//! platform-specific match arms.

#[cfg(target_os = "linux")]
mod linux_impl {
    use ashpd::desktop::global_shortcuts::{
        BindShortcutsOptions, ConfigureShortcutsOptions, GlobalShortcuts, NewShortcut,
    };
    use ashpd::desktop::{CreateSessionOptions, ResponseError, Session};
    use ashpd::{register_host_app_with_connection, AppID, Error as AshpdError};
    use futures_util::StreamExt;
    use log::{debug, error, info, warn};
    use std::sync::Mutex;
    use tauri::{AppHandle, Emitter};
    use tokio::sync::mpsc;

    use crate::settings::{get_settings, ShortcutBinding};
    use crate::shortcut::handler::handle_shortcut_event;

    /// Reverse-DNS app id, matching tauri.conf.json's `identifier` and the
    /// installed com.pais.handy.desktop. "Handy" is not a valid AppID.
    const PORTAL_APP_ID: &str = "com.pais.handy";

    /// Upper bound on restarts in quick succession, so a flapping portal
    /// cannot spin forever. Reset after a stable period.
    const MAX_PORTAL_RESTARTS: u32 = 8;

    /// Handy's modifier aliases mapped to the shortcuts-spec names. Single
    /// source of truth for both formatting and validation.
    const MODIFIERS: &[(&str, &str)] = &[
        ("ctrl", "CTRL"),
        ("control", "CTRL"),
        ("shift", "SHIFT"),
        ("alt", "ALT"),
        ("option", "ALT"),
        ("super", "LOGO"),
        ("win", "LOGO"),
        ("windows", "LOGO"),
        ("cmd", "LOGO"),
        ("command", "LOGO"),
        ("meta", "LOGO"),
    ];

    fn canonical_modifier(part: &str) -> Option<&'static str> {
        MODIFIERS
            .iter()
            .find(|(alias, _)| *alias == part)
            .map(|(_, canonical)| *canonical)
    }

    enum Command {
        RebuildSession,
        Suspend,
        Resume,
        Configure,
    }

    /// Sender to the portal task. A Mutex<Option<..>> (rather than OnceLock)
    /// so a failed task can clear it, allowing a later runtime switch back.
    static COMMAND_TX: Mutex<Option<mpsc::UnboundedSender<Command>>> = Mutex::new(None);

    /// Trigger descriptions the portal reported on the last successful bind.
    /// The portal owns the real triggers, so this is what the UI should show
    /// rather than Handy's last suggested combo.
    static BOUND_DESCRIPTIONS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

    /// Outcome of one bind attempt. A user declining the portal dialog is not
    /// a malfunction and must not be treated as a backend failure.
    enum BindOutcome {
        Bound(Session<GlobalShortcuts>),
        Declined,
        Failed(String),
    }

    /// Why the portal task's inner loop ended.
    enum PortalExit {
        /// The portal service gained a new owner (it restarted): re-register.
        Restart,
        /// Command channel closed or signal streams ended: stop for good.
        Closed,
    }

    /// Translate a Handy binding string into the XDG shortcuts-spec format:
    /// uppercase modifier names, xkbcommon keysym names (no XKB_KEY_ prefix)
    /// for the key, joined by '+'. E.g. "ctrl+alt+space" -> "CTRL+ALT+space".
    ///
    /// Keys stay lowercase: the spec limits shortcuts to the base layer, and
    /// XKB_KEY_a is `a`. Verified against a working portal client.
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
            let Some(mapped) = canonical_modifier(&modifier.to_lowercase()) else {
                warn!("xdg trigger: unsupported modifier '{modifier}' in '{binding}'");
                return String::new();
            };
            if !translated.iter().any(|t| t == mapped) {
                translated.push(mapped.to_string());
            }
        }

        let key_lower = key.to_lowercase();
        let main_key = match key_lower.as_str() {
            "enter" | "return" => "Return".to_string(),
            "esc" | "escape" => "Escape".to_string(),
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
                        _ => key_lower,
                    }
                } else {
                    key_lower
                }
            }
        };

        translated.push(main_key);
        translated.join("+")
    }

    /// Initialize the portal-backed shortcuts. Failure policy: never rewrite
    /// the user's backend choice and never auto-switch implementations. If the
    /// portal infrastructure is unavailable the task logs clearly and stops;
    /// the user can pick another backend in Settings (switching away and back
    /// retries this one).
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
            let mut rx = rx;
            // Each run_portal call opens a fresh connection, which is exactly
            // what re-registration needs, so a portal restart is handled by
            // simply running it again. rx is borrowed, so queued commands live.
            let mut restarts: u32 = 0;
            let mut last_restart: Option<std::time::Instant> = None;
            // Lives here so it survives a portal restart.
            let mut is_suspended = false;
            loop {
                match run_portal(app.clone(), &mut rx, &mut is_suspended).await {
                    Ok(PortalExit::Restart) => {
                        // Count only restarts in quick succession; a portal that
                        // has been stable is not flapping, so reset the count.
                        if last_restart.is_some_and(|t| t.elapsed().as_secs() > 60) {
                            restarts = 0;
                        }
                        last_restart = Some(std::time::Instant::now());
                        restarts += 1;
                        if restarts > MAX_PORTAL_RESTARTS {
                            error!(
                                "XDG portal restarted too many times; giving up. Switch \
                                 the keyboard backend away and back to retry."
                            );
                            break;
                        }
                        info!("XDG portal service restarted; re-registering and rebinding");
                    }
                    Ok(PortalExit::Closed) => break,
                    Err(e) => {
                        error!("XDG Global Shortcuts portal backend stopped: {e}");
                        error!(
                            "Shortcuts are inactive. Pick a different keyboard backend in \
                             Settings, or switch away and back to retry the portal."
                        );
                        break;
                    }
                }
            }
            // Clear the dead sender so a later switch back can retry.
            if let Ok(mut slot) = COMMAND_TX.lock() {
                *slot = None;
            }
        });
    }

    /// Create a fresh session and bind the shortcut set to it. A session can
    /// only be bound once (per the portal spec), hence rebuild = new session.
    async fn bind_session(bindings: &[ShortcutBinding], proxy: &GlobalShortcuts) -> BindOutcome {
        let session = match proxy.create_session(CreateSessionOptions::default()).await {
            Ok(s) => s,
            Err(e) => return BindOutcome::Failed(format!("failed to create XDG session: {e}")),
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
            Err(e) => return BindOutcome::Failed(format!("failed to bind XDG shortcuts: {e}")),
        };

        match request.response() {
            Ok(bound) => {
                // The portal tells us what it actually understood; this is how
                // trigger-format problems become visible instead of silent.
                let mut reported = Vec::new();
                for shortcut in bound.shortcuts() {
                    info!(
                        "XDG bound shortcut '{}': {}",
                        shortcut.id(),
                        shortcut.trigger_description()
                    );
                    reported.push((
                        shortcut.id().to_string(),
                        shortcut.trigger_description().to_string(),
                    ));
                }
                if let Ok(mut slot) = BOUND_DESCRIPTIONS.lock() {
                    *slot = reported;
                }
                if bound.shortcuts().is_empty() {
                    warn!("XDG portal bound no shortcuts (empty response)");
                }
                BindOutcome::Bound(session)
            }
            Err(AshpdError::Response(ResponseError::Cancelled)) => BindOutcome::Declined,
            Err(e) => BindOutcome::Failed(format!("XDG portal rejected shortcut binding: {e}")),
        }
    }

    async fn rebuild_session_internal(
        app: &AppHandle,
        proxy: &GlobalShortcuts,
        current_session: &mut Option<Session<GlobalShortcuts>>,
    ) -> Result<(), String> {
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

        if current_bindings.is_empty() {
            debug!("No XDG shortcuts to bind; skipping session creation");
            return Ok(());
        }

        match bind_session(&current_bindings, proxy).await {
            BindOutcome::Bound(session) => {
                *current_session = Some(session);
                emit_descriptions_changed(app);
                Ok(())
            }
            BindOutcome::Declined => {
                warn!(
                    "User declined the XDG shortcut dialog; shortcuts stay inactive until the \
                     backend is re-selected or a binding is re-recorded"
                );
                Ok(())
            }
            BindOutcome::Failed(e) => Err(e),
        }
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
        rx: &mut mpsc::UnboundedReceiver<Command>,
        is_suspended: &mut bool,
    ) -> Result<PortalExit, String> {
        // A private connection guarantees our registration is the first portal
        // call on it, and each task run gets a fresh connection, satisfying the
        // Registry's "at most once per connection" rule.
        let connection = ashpd::zbus::Connection::session()
            .await
            .map_err(|e| format!("failed to open D-Bus session connection: {e}"))?;

        let app_id = AppID::try_from(PORTAL_APP_ID)
            .map_err(|e| format!("invalid portal app id '{PORTAL_APP_ID}': {e}"))?;

        // Non-fatal: portals older than 1.20 have no Registry interface and
        // derive the app id from the systemd scope instead.
        match register_host_app_with_connection(connection.clone(), app_id).await {
            Ok(()) => info!("Registered host app id '{PORTAL_APP_ID}' with the XDG portal"),
            Err(e) => warn!("Could not register host app id with the XDG portal (continuing): {e}"),
        }

        let proxy = GlobalShortcuts::with_connection(connection)
            .await
            .map_err(|e| format!("failed to create GlobalShortcuts proxy: {e}"))?;

        let mut activated = proxy
            .receive_activated()
            .await
            .map_err(|e| format!("failed to subscribe to XDG Activated signal: {e}"))?;
        let mut deactivated = proxy
            .receive_deactivated()
            .await
            .map_err(|e| format!("failed to subscribe to XDG Deactivated signal: {e}"))?;
        let mut owner_changed = proxy
            .receive_owner_changed()
            .await
            .map_err(|e| format!("failed to watch XDG portal owner: {e}"))?;
        let mut shortcuts_changed = proxy
            .receive_shortcuts_changed()
            .await
            .map_err(|e| format!("failed to subscribe to XDG ShortcutsChanged signal: {e}"))?;

        let mut current_session: Option<Session<GlobalShortcuts>> = None;

        // Bind failures are not fatal: log and keep the task alive so a later
        // rebuild (binding change / resume) can retry without user intervention.
        // Skip the initial bind while suspended; Resume rebuilds from settings.
        if !*is_suspended {
            if let Err(e) = rebuild_session_internal(&app, &proxy, &mut current_session).await {
                error!(
                    "Initial XDG shortcut bind failed: {e}. Shortcuts are inactive; will retry \
                     when bindings change or the backend is re-selected."
                );
            }
        }

        // One loop owns the commands and the signal streams, so every listener
        // dies with this task instead of being detached.
        loop {
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    Some(Command::RebuildSession) => {
                        // While suspended, skip: Resume rebuilds from the latest
                        // settings anyway, so no change can be lost.
                        if !*is_suspended {
                            if let Err(e) =
                                rebuild_session_internal(&app, &proxy, &mut current_session).await
                            {
                                error!("XDG session rebuild failed: {e}; keeping backend alive for the next retry");
                            }
                        }
                    }
                    Some(Command::Suspend) => {
                        if !*is_suspended {
                            *is_suspended = true;
                            if let Some(old_session) = current_session.take() {
                                let _ = old_session.close().await;
                            }
                        }
                    }
                    Some(Command::Resume) => {
                        if *is_suspended {
                            *is_suspended = false;
                            if let Err(e) =
                                rebuild_session_internal(&app, &proxy, &mut current_session).await
                            {
                                error!("XDG session resume failed: {e}; keeping backend alive for the next retry");
                            }
                        }
                    }
                    Some(Command::Configure) => {
                        // The portal owns the triggers; this reopens its own
                        // configuration UI so the user can reassign them.
                        match current_session.as_ref() {
                            Some(session) => {
                                if let Err(e) = proxy
                                    .configure_shortcuts(
                                        session,
                                        None,
                                        ConfigureShortcutsOptions::default(),
                                    )
                                    .await
                                {
                                    error!("Failed to open XDG shortcut configuration: {e}");
                                }
                            }
                            None => warn!(
                                "No XDG session to configure; re-select the backend or \
                                 change a binding first"
                            ),
                        }
                    }
                    None => return Ok(PortalExit::Closed),
                },
                Some(sig) = activated.next() => {
                    dispatch_event(&app, sig.shortcut_id(), true);
                }
                Some(sig) = deactivated.next() => {
                    dispatch_event(&app, sig.shortcut_id(), false);
                }
                Some(changed) = shortcuts_changed.next() => {
                    // The user reassigned triggers in the portal's own UI. It may
                    // report only the changed subset, so upsert by id rather than
                    // replacing, or unchanged entries would be dropped.
                    if let Ok(mut slot) = BOUND_DESCRIPTIONS.lock() {
                        for shortcut in changed.shortcuts() {
                            let id = shortcut.id().to_string();
                            let description = shortcut.trigger_description().to_string();
                            match slot.iter().position(|(existing, _)| *existing == id) {
                                Some(index) => slot[index].1 = description,
                                None => slot.push((id, description)),
                            }
                        }
                    }
                    emit_descriptions_changed(&app);
                    debug!("XDG shortcuts changed in the portal; updated reported triggers");
                }
                Some(owner) = owner_changed.next() => {
                    // Some(..) = the portal name gained a new owner, so it
                    // restarted and lost our registration; re-run setup on a
                    // fresh connection. None = released; wait for it to return.
                    if owner.is_some() {
                        return Ok(PortalExit::Restart);
                    }
                    debug!("XDG portal name released; waiting for it to return");
                }
                else => return Ok(PortalExit::Closed),
            }
        }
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

    /// Reopen the portal's shortcut configuration UI so the user can reassign
    /// the triggers it owns.
    pub fn configure_shortcuts() -> Result<(), String> {
        send_command(Command::Configure)
    }

    /// The trigger description the portal reported for a shortcut, if any.
    pub fn bound_description(shortcut_id: &str) -> Option<String> {
        BOUND_DESCRIPTIONS
            .lock()
            .ok()?
            .iter()
            .find(|(id, _)| id == shortcut_id)
            .map(|(_, description)| description.clone())
    }

    /// Tell the UI the reported triggers changed. Without this it only re-reads
    /// on mount or window focus, so a bind that completes after the settings
    /// panel opens would leave a stale value on screen.
    fn emit_descriptions_changed(app: &AppHandle) {
        if let Err(e) = app.emit("xdg-shortcuts-changed", ()) {
            debug!("Failed to emit xdg-shortcuts-changed: {e}");
        }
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

        let main_key = parts
            .last()
            .expect("non-empty check above guarantees a part");
        if canonical_modifier(main_key).is_some() {
            return Err("XDG shortcuts must include a main key (letter, number, F-key, etc.) in addition to modifiers".into());
        }

        for part in &parts[..parts.len() - 1] {
            if canonical_modifier(part).is_none() {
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
            assert_eq!(format_xdg_trigger("ctrl+alt+space"), "CTRL+ALT+space");
            assert_eq!(
                format_xdg_trigger("ctrl+alt+shift+space"),
                "CTRL+ALT+SHIFT+space"
            );
            assert_eq!(format_xdg_trigger("escape"), "Escape");
        }

        #[test]
        fn translates_aliases_to_spec_names() {
            assert_eq!(format_xdg_trigger("cmd+enter"), "LOGO+Return");
            assert_eq!(format_xdg_trigger("option+shift+a"), "ALT+SHIFT+a");
            assert_eq!(format_xdg_trigger("ctrl+shift+esc"), "CTRL+SHIFT+Escape");
            assert_eq!(format_xdg_trigger("super+tab"), "LOGO+Tab");
        }

        #[test]
        fn formats_special_and_function_keys() {
            assert_eq!(format_xdg_trigger("f13"), "F13");
            assert_eq!(format_xdg_trigger("ctrl+pageup"), "CTRL+Page_Up");
            assert_eq!(format_xdg_trigger("capslock"), "Caps_Lock");
            assert_eq!(format_xdg_trigger("ctrl+backspace"), "CTRL+BackSpace");
        }

        #[test]
        fn keys_stay_on_the_base_layer() {
            assert_eq!(format_xdg_trigger("ctrl+a"), "CTRL+a");
            assert_eq!(format_xdg_trigger("ctrl+1"), "CTRL+1");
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

    pub fn configure_shortcuts() -> Result<(), String> {
        Err("The XDG portal backend is only available on Linux".into())
    }

    pub fn bound_description(_shortcut_id: &str) -> Option<String> {
        None
    }

    pub fn validate_shortcut(_raw: &str) -> Result<(), String> {
        Err("The XDG portal backend is only available on Linux".into())
    }
}

#[cfg(not(target_os = "linux"))]
pub use other_platforms::*;
