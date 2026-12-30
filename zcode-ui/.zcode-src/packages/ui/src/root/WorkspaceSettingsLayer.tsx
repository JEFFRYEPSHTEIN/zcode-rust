import { lazy, Suspense, useEffect } from "react";
const SettingsPage = lazy(() => import("@/SettingsPage.js").then((m) => ({ default: m.SettingsPage })));
const SettingsFallback = () => <div className="h-full w-full bg-background" />;
import { ServiceProvider } from "@/hooks/useServices.js";
import { logger } from "@/logger.js";
import type { WorkspaceSettingsLayerProps } from "@/root/types.js";
import { planetModeActions, usePlanetMode } from "@/planet-mode/planetModeStore.js";
import { cn } from "@/components/lib/utils.js";

export function WorkspaceSettingsLayer({
  workspaceScopedServices,
  isDesktop,
  isMacDesktop,
  isWindowsDesktop,
  isWebRemoteControl,
  windowsWindowControlsRightPaddingPx,
  captionWorkspacePath,
  onBack,
  onOpenTask,
  onCreateTask,
  onOpenWorkspace,
  onOpenRemoteWorkspace,
  allowOpenWorkspace,
  onLogin,
  onLogout,
  user,
}: WorkspaceSettingsLayerProps) {
  useEffect(() => {
    logger.info("[Root] settings layer mounted");
    return () => {
      logger.info("[Root] settings layer unmounted");
    };
  }, []);

  const { planetOpen, glassMode, glassExiting } = usePlanetMode();
  const isSettingsGlass = planetOpen && (glassMode || glassExiting);

  return (
    <div
      data-zcode-settings-layer="true"
      data-planet-settings-glass={isSettingsGlass ? "true" : undefined}
      data-planet-glass-exiting={glassExiting ? "true" : undefined}
      className={cn(
        "absolute inset-0 z-[40] overflow-hidden",
        isSettingsGlass ? "bg-[#161616]" : "bg-background",
      )}
    >
      {isSettingsGlass ? (
        <div
          data-zcode-settings-glass-stage="true"
          aria-hidden="true"
          className="pointer-events-none absolute inset-0 z-0 overflow-hidden bg-[#161616]"
        />
      ) : null}
      <div
        data-planet-glass={isSettingsGlass ? "true" : undefined}
        data-planet-glass-exiting={glassExiting ? "true" : undefined}
        onTransitionEnd={(e) => {
          if (
            glassExiting &&
            e.target === e.currentTarget &&
            (e.propertyName === "opacity" || e.propertyName === "transform")
          ) {
            planetModeActions.finishGlassExit();
          }
        }}
        className={cn(
          "relative z-10 h-full w-full",
          isSettingsGlass && "bg-background/72",
        )}
      >
        <Suspense fallback={<SettingsFallback />}>
        {workspaceScopedServices ? (
          <ServiceProvider services={workspaceScopedServices}>
            <SettingsPage
              isDesktop={isDesktop}
              isMacDesktop={isMacDesktop}
              isWindowsDesktop={isWindowsDesktop}
              isWebRemoteControl={isWebRemoteControl}
              windowsWindowControlsRightPaddingPx={windowsWindowControlsRightPaddingPx}
              captionWorkspacePath={captionWorkspacePath}
              onBack={onBack}
              onOpenTask={onOpenTask}
              onCreateTask={onCreateTask}
              onOpenWorkspace={onOpenWorkspace}
              onOpenRemoteWorkspace={onOpenRemoteWorkspace}
              allowOpenWorkspace={allowOpenWorkspace}
              onLogin={onLogin}
              onLogout={onLogout}
              user={user}
            />
          </ServiceProvider>
        ) : (
          <SettingsPage
            isDesktop={isDesktop}
            isMacDesktop={isMacDesktop}
            isWindowsDesktop={isWindowsDesktop}
            isWebRemoteControl={isWebRemoteControl}
            windowsWindowControlsRightPaddingPx={windowsWindowControlsRightPaddingPx}
            captionWorkspacePath={captionWorkspacePath}
            onBack={onBack}
            onOpenTask={onOpenTask}
            onCreateTask={onCreateTask}
            onOpenWorkspace={onOpenWorkspace}
            onOpenRemoteWorkspace={onOpenRemoteWorkspace}
            allowOpenWorkspace={allowOpenWorkspace}
            onLogin={onLogin}
            onLogout={onLogout}
            user={user}
          />
        )}
        </Suspense>
      </div>
    </div>
  );
}
