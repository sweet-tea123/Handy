import React, { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { formatKeyCombination } from "../../lib/utils/keyboard";
import { notify } from "@/stores/noticeStore";
import { ResetButton } from "../ui/ResetButton";
import { SettingContainer } from "../ui/SettingContainer";
import { useSettings } from "../../hooks/useSettings";
import { useOsType } from "../../hooks/useOsType";
import { useShortcutCapture } from "../../hooks/useShortcutCapture";
import { usePressAway } from "../../hooks/usePressAway";

interface ShortcutInputProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
  shortcutId: string;
  disabled?: boolean;
}

/**
 * A binding's shortcut; click to record a new one. Clicking elsewhere cancels;
 * Escape is recorded like any key (Cancel's default is Escape).
 */
export const ShortcutInput: React.FC<ShortcutInputProps> = ({
  descriptionMode = "tooltip",
  grouped = false,
  shortcutId,
  disabled = false,
}) => {
  const { t } = useTranslation();
  const { getSetting, resetBinding, isUpdating, isLoading } = useSettings();
  const osType = useOsType();
  const { capturing, partial, start, cancel } = useShortcutCapture(
    shortcutId,
    osType,
  );
  const shortcutRef = useRef<HTMLDivElement | null>(null);

  const bindings = getSetting("bindings") || {};

  usePressAway(capturing, shortcutRef, cancel);

  // The portal owns the real triggers. In portal mode the pill opens the
  // portal's own assigner and shows what the compositor reported, and the reset
  // button is hidden: resetting Handy's suggestion cannot change what the
  // portal has already bound.
  const isPortal = getSetting("keyboard_implementation") === "ashpd";
  const [portalTrigger, setPortalTrigger] = useState<string | null>(null);

  useEffect(() => {
    if (!isPortal) {
      setPortalTrigger(null);
      return;
    }
    let alive = true;
    const load = () => {
      invoke<string | null>("get_xdg_bound_description", { id: shortcutId })
        .then((description) => {
          if (!alive) return;
          if (!description) {
            setPortalTrigger(null);
            return;
          }
          // The portal reports a localized sentence like "Press <Control>space".
          // Take the <modifier> groups and the trailing key, ignore the prose,
          // so the result does not depend on the desktop's language.
          const groups = description.match(/<[^>]+>/g);
          if (!groups) {
            setPortalTrigger(description);
            return;
          }
          const key = description
            .slice(description.lastIndexOf(">") + 1)
            .trim();
          const parts = [...groups.map((g) => g.slice(1, -1)), key];
          setPortalTrigger(parts.filter(Boolean).join(" + "));
        })
        .catch(console.error);
    };
    load();
    // Pushed by the backend whenever the reported triggers change.
    const unlisten = listen("xdg-shortcuts-changed", load);
    // Belt and braces: the dialog is a separate window, so refocus means it closed.
    window.addEventListener("focus", load);
    return () => {
      alive = false;
      window.removeEventListener("focus", load);
      unlisten.then((fn) => fn());
    };
  }, [isPortal, shortcutId]);

  const openPortalAssigner = () => {
    invoke("configure_xdg_shortcuts").catch((error) => {
      notify({
        title: t("settings.general.shortcut.errors.set", {
          error: String(error),
        }),
      });
    });
  };

  // If still loading, show loading state
  if (isLoading) {
    return (
      <SettingContainer
        title={t("settings.general.shortcut.title")}
        description={t("settings.general.shortcut.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      >
        <div className="text-sm text-ink-3">
          {t("settings.general.shortcut.loading")}
        </div>
      </SettingContainer>
    );
  }

  // If no bindings are loaded, show empty state
  if (Object.keys(bindings).length === 0) {
    return (
      <SettingContainer
        title={t("settings.general.shortcut.title")}
        description={t("settings.general.shortcut.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      >
        <div className="text-sm text-ink-3">
          {t("settings.general.shortcut.none")}
        </div>
      </SettingContainer>
    );
  }

  const binding = bindings[shortcutId];
  if (!binding) {
    return (
      <SettingContainer
        title={t("settings.general.shortcut.title")}
        description={t("settings.general.shortcut.notFound")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      >
        <div className="text-sm text-ink-3">
          {t("settings.general.shortcut.none")}
        </div>
      </SettingContainer>
    );
  }

  // Get translated name and description for the binding
  const translatedName = t(
    `settings.general.shortcut.bindings.${shortcutId}.name`,
    binding.name,
  );
  const translatedDescription = t(
    `settings.general.shortcut.bindings.${shortcutId}.description`,
    binding.description,
  );

  return (
    <SettingContainer
      title={translatedName}
      description={translatedDescription}
      descriptionMode={descriptionMode}
      grouped={grouped}
      disabled={disabled}
      layout="horizontal"
    >
      <div className="flex items-center space-x-1">
        {capturing ? (
          <div
            ref={shortcutRef}
            className="px-2 py-1 text-sm font-semibold border border-logo-primary bg-logo-primary/20 rounded-md"
          >
            {partial
              ? formatKeyCombination(partial, osType)
              : t("settings.general.shortcut.pressKeys")}
          </div>
        ) : (
          <div
            className="px-2 py-1 text-sm font-semibold bg-wash border border-line-strong hover:bg-logo-primary/10 rounded-md cursor-pointer hover:border-logo-primary"
            onClick={isPortal ? openPortalAssigner : start}
          >
            {isPortal && portalTrigger
              ? portalTrigger
              : formatKeyCombination(binding.current_binding, osType)}
          </div>
        )}
        {!isPortal && (
          <ResetButton
            ariaLabel={t("common.resetSetting", { setting: translatedName })}
            onClick={() => resetBinding(shortcutId)}
            disabled={isUpdating(`binding_${shortcutId}`)}
          />
        )}
      </div>
    </SettingContainer>
  );
};
