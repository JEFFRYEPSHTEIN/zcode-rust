import { useEffect, useId } from "react";
import { AlertTriangle, Layers } from "lucide-react";
import { Button } from "@/components/ui/button.js";
import { cn } from "@/components/lib/utils.js";
import { ControlHintTooltip } from "@/ControlHintTooltip.js";

import { planetModeActions, usePlanetMode } from "./planetModeStore.js";

/** Exact open-ring Saturn icon tuned to match ZCode Zai Dark header icon stroke weight and luminance. */
export function PlanetModeIcon({ className }: { className?: string }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.6"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      className={className}
    >
      {/* Upper-left planet body arc */}
      <path d="M 7.11 16.72 A 6.8 6.8 0 0 1 17.64 8.2" />
      {/* Lower-right planet body arc */}
      <path d="M 18.76 12.71 A 6.8 6.8 0 0 1 9.45 18.3" />
      {/* Inner curved specular highlight on upper-left of planet */}
      <path d="M 8.01 12.28 A 4.0 4.0 0 0 1 10.76 8.2" />
      {/* Mathematically smooth tilted Saturn ring sweeping across front with clean gaps behind planet */}
      <path d="M 17.19 5.2 A 11.8 3.4 -36 1 1 3.93 14.84" />
    </svg>
  );
}

/** High-precision slashed Saturn icon (Planet Off) matching PlanetModeIcon geometry with clean SVG mask knockout. */
export function PlanetOffIcon({ className }: { className?: string }) {
  const maskId = useId();
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.6"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      className={className}
    >
      <defs>
        <mask id={maskId}>
          <rect x="0" y="0" width="24" height="24" fill="white" />
          <line
            x1="3.4"
            y1="3.4"
            x2="20.6"
            y2="20.6"
            stroke="black"
            strokeWidth="3.8"
            strokeLinecap="round"
          />
        </mask>
      </defs>
      <g mask={`url(#${maskId})`}>
        <path d="M 7.11 16.72 A 6.8 6.8 0 0 1 17.64 8.2" />
        <path d="M 18.76 12.71 A 6.8 6.8 0 0 1 9.45 18.3" />
        <path d="M 8.01 12.28 A 4.0 4.0 0 0 1 10.76 8.2" />
        <path d="M 17.19 5.2 A 11.8 3.4 -36 1 1 3.93 14.84" />
      </g>
      <line x1="3.7" y1="3.7" x2="20.3" y2="20.3" strokeWidth="1.75" />
    </svg>
  );
}

export function PlanetModeHeaderControls({
  useWindowsCaptionSpacing: _useWindowsCaptionSpacing = false,
  inSettingsOverlay = false,
  onLeaveSettingsToPlanet,
}: {
  useWindowsCaptionSpacing?: boolean;
  inSettingsOverlay?: boolean;
  onLeaveSettingsToPlanet?: () => void;
}) {
  const { planetOpen, browserActive, glassMode, glassOpacity, glassFps, agentReadyPulse } = usePlanetMode();

  // Alt+G global hotkey to toggle Glass mode instantaneously while Planet Mode is open
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.altKey && !e.ctrlKey && !e.metaKey && e.key.toLowerCase() === "g") {
        e.preventDefault();
        planetModeActions.toggleGlassMode();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const glassButton = (
    <Button
      type="button"
      variant="ghost"
      size="icon-md"
      data-testid="planet-glass-toggle"
      aria-label="Glass mode"
      aria-pressed={glassMode}
      onClick={() => planetModeActions.toggleGlassMode()}
      className={cn(
        "relative text-foreground/65 hover:bg-hover hover:text-foreground [app-region:no-drag]",
        glassMode && "!bg-hover text-foreground",
      )}
    >
      <Layers className="size-4" strokeWidth={1.65} />
      {!glassMode && agentReadyPulse ? (
        <span
          className="absolute right-2 top-2 size-1.5 rounded-full bg-foreground/75 animate-pulse"
          aria-label="Agent finished"
        />
      ) : null}
    </Button>
  );

  const showGlassButton = planetOpen || inSettingsOverlay;
  const glassPct = Math.round(glassOpacity * 100);
  const highFpsWarning = glassFps > 60;
  return (
    <>
      {showGlassButton ? (
        <div
          data-testid="planet-glass-inline-slider-wrap"
          aria-hidden={!glassMode}
          className={cn(
            "inline-flex items-center overflow-hidden [app-region:no-drag] transition-[max-width,opacity,transform,margin,visibility] ease-[cubic-bezier(0.16,1,0.3,1)] will-change-[max-width,opacity,transform]",
            glassMode
              ? "visible mr-1 max-w-[400px] translate-x-0 scale-100 opacity-100 duration-[420ms] pointer-events-auto"
              : "invisible mr-0 max-w-0 translate-x-2 scale-95 opacity-0 duration-[300ms] pointer-events-none",
          )}
        >
          <div
            data-testid="planet-glass-inline-slider"
            className={cn(
              "inline-flex h-7 shrink-0 items-center gap-2 rounded-full border px-2.5 transition-colors duration-200",
              highFpsWarning
                ? "border-amber-400/35 bg-amber-500/[0.08]"
                : "border-foreground/[0.09] bg-foreground/[0.05]",
            )}
          >
            <input
              type="range"
              min={0}
              max={90}
              step={1}
              tabIndex={glassMode ? 0 : -1}
              value={glassPct}
              title="Затемнение фона Glass mode"
              aria-label="Затемнение Glass mode"
              onChange={(e) => planetModeActions.setGlassOpacity(Number(e.target.value) / 100)}
              className="h-1 w-[62px] cursor-pointer accent-foreground/85"
            />
            <span className="w-7 text-right font-sans text-[11px] font-normal tabular-nums text-foreground/75 select-none">
              {glassPct}%
            </span>
            <span className="h-3.5 w-px bg-foreground/[0.12]" aria-hidden="true" />
            <input
              type="range"
              data-testid="planet-glass-fps-slider"
              min={30}
              max={120}
              step={5}
              tabIndex={glassMode ? 0 : -1}
              value={glassFps}
              title="Частота обновления фона Glass mode (30–120 FPS)"
              aria-label="FPS фона Glass mode"
              onChange={(e) => planetModeActions.setGlassFps(Number(e.target.value))}
              className={cn(
                "h-1 w-[64px] cursor-pointer",
                highFpsWarning ? "accent-amber-400" : "accent-foreground/85",
              )}
            />
            <span
              className={cn(
                "w-[46px] text-right font-sans text-[11px] font-normal tabular-nums select-none transition-colors",
                highFpsWarning ? "text-amber-300" : "text-foreground/75",
              )}
            >
              {glassFps} FPS
            </span>
            {highFpsWarning ? (
              <ControlHintTooltip
                title="Выше 60 FPS — повышенная нагрузка на RAM и CPU"
                side="bottom"
              >
                <span
                  data-testid="planet-glass-fps-ram-warning"
                  className="inline-flex items-center gap-1 rounded-full bg-amber-500/20 px-1.5 py-0.5 font-sans text-[10px] font-medium text-amber-300 select-none"
                >
                  <AlertTriangle className="size-3 shrink-0" strokeWidth={2} />
                  <span>RAM</span>
                </span>
              </ControlHintTooltip>
            ) : null}
          </div>
        </div>
      ) : null}
      {showGlassButton ? (
        <ControlHintTooltip title={glassMode ? "Выключить Glass mode" : "Glass mode"} side="bottom" shortcut="Alt+G">
          {glassButton}
        </ControlHintTooltip>
      ) : null}

      {browserActive || planetOpen ? (
        <ControlHintTooltip
          title="Выгрузить браузер"
          description="Закрыть все вкладки Planet, остановить звук и освободить RAM"
          side="bottom"
        >
          <Button
            type="button"
            variant="ghost"
            size="icon-md"
            data-testid="planet-mode-shutdown"
            aria-label="Выгрузить браузер Planet"
            onClick={() => planetModeActions.shutdownBrowser()}
            className="relative text-foreground/65 hover:bg-rose-500/15 hover:text-rose-400 [app-region:no-drag] transition-colors"
          >
            <PlanetOffIcon className="size-[19px]" />
          </Button>
        </ControlHintTooltip>
      ) : null}

      <ControlHintTooltip title="Planet mode" side="bottom">
        <Button
          type="button"
          variant="ghost"
          size="icon-md"
          data-testid="planet-mode-toggle"
          aria-label="Planet mode"
          aria-pressed={planetOpen}
          onClick={() => {
            if (inSettingsOverlay && onLeaveSettingsToPlanet) {
              if (!planetOpen) {
                planetModeActions.setPlanetOpen(true);
              } else if (glassMode) {
                planetModeActions.setGlassMode(false);
              }
              onLeaveSettingsToPlanet();
              return;
            }
            planetModeActions.togglePlanetMode();
          }}
          className={cn(
            "relative text-foreground/80 hover:bg-hover hover:text-foreground [app-region:no-drag]",
                planetOpen && "!bg-hover text-foreground",
          )}
        >
          <PlanetModeIcon className="size-[19px]" />
        </Button>
      </ControlHintTooltip>
    </>
  );
}
