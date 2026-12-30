import { useEffect, useRef, useState } from "react";
import { planetModeActions, usePlanetMode } from "./planetModeStore.js";

const RAMP = " .,:;-~=+*#%@";
const RAMP_MAX = RAMP.length - 1;
const SCRAMBLE = ".:;=+*#%@01/\\";
const LABEL_TEXT = "PLANET MODE";

const COLS = 116;
const ROWS = 62;
const ROLL = (-25 * Math.PI) / 180;
const COS_R = Math.cos(ROLL);
const SIN_R = Math.sin(ROLL);
const PITCH = (17.5 * Math.PI) / 180;
const COS_P = Math.cos(PITCH);
const SIN_P = Math.sin(PITCH);
const LX = -0.82;
const LY = -0.22;
const LZ = 0.53;

const TOTAL_DURATION_MS = 3200;
const OUTRO_DURATION_MS = 2200;

const clamp = (v: number) => Math.min(1, Math.max(0, v));
const easeOutCubic = (x: number) => 1 - Math.pow(1 - x, 3);
const easeInCubic = (x: number) => x * x * x;
const easeInOutCubic = (x: number) =>
  x < 0.5 ? 4 * x * x * x : 1 - Math.pow(-2 * x + 2, 3) / 2;
const easeOutExpo = (x: number) => (x === 1 ? 1 : 1 - Math.pow(2, -10 * x));

function hash2(x: number, y: number): number {
  let n = Math.imul(x, 374761393) + Math.imul(y, 668265263);
  n = (n ^ (n >>> 13)) * 1274126177;
  return ((n ^ (n >>> 16)) >>> 0) / 4294967295;
}

function drawCosmicStarGrain(canvas: HTMLCanvasElement) {
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  const W = canvas.width;
  const H = canvas.height;
  ctx.clearRect(0, 0, W, H);
  let seed = 4219;
  const rnd = () => {
    seed = (seed * 16807) % 2147483647;
    return (seed - 1) / 2147483646;
  };
  ctx.fillStyle = "#dfd5be";
  for (let i = 0; i < 620; i++) {
    const x = rnd() * W;
    const y = rnd() * H;
    ctx.globalAlpha = 0.04 + rnd() * 0.14;
    const s = rnd() > 0.88 ? 1.6 : 1;
    ctx.fillRect(x, y, s, s);
  }
  ctx.globalAlpha = 1;
}

function renderAsciiSaturnFrame(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  spin: number,
  enterK: number,
  exitK: number,
) {
  ctx.clearRect(0, 0, width, height);
  if (enterK <= 0.005 || exitK >= 0.995) return;

  const cellW = width / COLS;
  const cellH = height / ROWS;
  ctx.font = `bold ${(cellH * 0.86).toFixed(1)}px Consolas, ui-monospace, monospace`;
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";

  const scale = 2.48;

  for (let row = 0; row < ROWS; row++) {
    const sy = (((row + 0.5) / ROWS) * 2 - 1) * scale;
    for (let col = 0; col < COLS; col++) {
      const sx = (((col + 0.5) / COLS) * 2 - 1) * scale;
      const rx = sx * COS_R + sy * SIN_R;
      const ry = -sx * SIN_R + sy * COS_R;

      const r2 = rx * rx + ry * ry;
      let hasSphere = false;
      let zSphere = -1e9;
      let lumSphere = 0;

      if (r2 <= 1.0) {
        hasSphere = true;
        zSphere = Math.sqrt(1.0 - r2);
        const ny = ry * COS_P - zSphere * SIN_P;
        const nz = ry * SIN_P + zSphere * COS_P;
        const nx = rx;

        const lat = Math.asin(Math.max(-1, Math.min(1, ny)));
        const lon = Math.atan2(nx, nz) + spin;
        const bands =
          0.88 +
          0.1 * Math.sin(lat * 8.5) +
          Math.sin(lat * 24.0) * 0.06 +
          Math.sin(lon * 16.0) * 0.04;
        const diff = Math.max(0, sx * LX + sy * LY + zSphere * LZ);
        const rimRight =
          Math.pow(1.0 - zSphere, 2.0) * Math.max(0.15, sx * 0.65 + sy * 0.55);
        let lit = (0.16 + Math.pow(diff, 0.72) * 1.02) * bands + rimRight * 0.65;

        const shadowBand = ry - 0.14 * zSphere;
        if (shadowBand > 0.06 && shadowBand < 0.28) {
          const edge = 1.0 - Math.abs(shadowBand - 0.17) / 0.11;
          lit *= 1.0 - 0.84 * clamp(edge * 1.4);
        }
        if (r2 > 0.93) lit = Math.max(lit, 0.58);
        lumSphere = clamp(lit);
      }

      let hasRing = false;
      let zRing = -1e9;
      let lumRing = 0;

      const zPlane = ry * (COS_P / SIN_P);
      const planeZ = ry * SIN_P + zPlane * COS_P;
      const rRing = Math.hypot(rx, planeZ);

      if (rRing >= 1.22 && rRing <= 2.36) {
        let density = 0;
        if (rRing < 1.38) density = 0.42;
        else if (rRing < 1.44) density = 0.05;
        else if (rRing < 1.72) density = 0.88 + 0.1 * Math.sin((rRing - 1.44) * 55.0);
        else if (rRing < 1.82) density = 0.04;
        else if (rRing < 2.04) density = 0.92 + 0.08 * Math.cos((rRing - 1.82) * 60.0);
        else if (rRing < 2.11) density = 0.06;
        else if (rRing <= 2.36) density = 0.96 - 0.14 * ((rRing - 2.11) / 0.25);

        if (density > 0.08) {
          const isOuter = rRing > 1.82;
          const omega = isOuter ? 1.85 : 2.95;
          const ang = Math.atan2(planeZ, rx) - spin * omega + (isOuter ? 0.0 : 2.3);
          const phase = (((ang / (Math.PI * 2)) % 1) + 1) % 1;
          const arc =
            phase < 0.92
              ? 0.56 + 0.48 * Math.pow(phase / 0.92, 0.75) + 0.08 * Math.sin(ang * 6.0)
              : 0.12;
          const rimTrace = rRing > 2.26 || (rRing > 1.44 && rRing < 1.5) ? 0.42 : 0.0;
          let rLit = density * Math.max(arc, rimTrace);

          const dotPL = rx * LX + ry * LY + zPlane * LZ;
          if (dotPL < 0) {
            const perp2 = rx * rx + ry * ry + zPlane * zPlane - dotPL * dotPL;
            if (perp2 < 0.95) rLit *= 0.26;
          }
          hasRing = true;
          zRing = zPlane;
          lumRing = clamp(rLit);
        }
      }

      let lum = 0;
      let isHit = false;
      if (hasRing && (!hasSphere || zRing > zSphere)) {
        lum = lumRing;
        isHit = true;
      } else if (hasSphere) {
        lum = lumSphere;
        isHit = true;
      }
      if (!isHit) continue;

      const cellNoise = hash2(col, row);
      let drawX = (col + 0.5) * cellW;
      let drawY = (row + 0.5) * cellH;
      let fadeMul = 1.0;

      // Act 1: Deep Space radial + stochastic glyph crystallization
      if (enterK < 0.999) {
        const distNorm = clamp(Math.hypot(sx, sy) / 2.42);
        const threshold = distNorm * 0.44 + cellNoise * 0.56;
        const localK = clamp((enterK * 1.18 - threshold) / 0.22);
        if (localK <= 0.01) continue;
        fadeMul *= localK;
      }

      // Act 3: Scatter Dissolve — ASCII 3x2 clusters burst outward into drifting sparks
      if (exitK > 0.001) {
        const cx = Math.floor(col / 3);
        const cy = Math.floor(row / 2);
        const cRand = hash2(cx + 41, cy + 97);
        const localE = clamp((exitK * 1.35 - cRand * 0.35) / 0.85);
        if (localE >= 0.99) continue;
        const dist = Math.hypot(sx, sy) || 0.01;
        const push = easeInCubic(localE) * (120 + cRand * 220);
        const angOff = (cRand - 0.5) * 0.8;
        const dx = (sx / dist) * Math.cos(angOff) - (sy / dist) * Math.sin(angOff);
        const dy = (sx / dist) * Math.sin(angOff) + (sy / dist) * Math.cos(angOff);
        drawX += dx * push;
        drawY += dy * push;
        fadeMul *= 1 - localE;
      }

      const dithered = clamp(lum * fadeMul + (cellNoise - 0.5) * 0.12);
      if (dithered < 0.06) continue;

      const idx = Math.min(RAMP_MAX, Math.max(1, Math.floor(dithered * RAMP_MAX)));
      const ch = RAMP[idx];
      if (ch === " ") continue;

      const alpha = Math.min(1, (0.38 + dithered * 0.62) * fadeMul).toFixed(2);
      ctx.fillStyle = `rgba(236,226,200,${alpha})`;
      ctx.fillText(ch, drawX, drawY);
    }
  }
}

/**
 * Full-screen 3-act Planet Mode opening transition (exact match to the prototype frame):
 * Smooth obsidian veil covers full viewport (sidebar & sidepane recede cleanly) ->
 * Deep Space Zoom (-25 deg Warm Ivory 3D ASCII Saturn + Segoe UI Light PLANET MODE, 3.2s) ->
 * ASCII Scatter Dissolve into live full-bleed Chrome browser.
 */
export function PlanetModeIntroOverlay() {
  const { planetOpen, glassMode, introPlaying, outroPlaying } = usePlanetMode();
  const [mode, setMode] = useState<"intro" | "outro" | null>(null);
  const backdropRef = useRef<HTMLDivElement | null>(null);
  const starCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const saturnWrapRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const labelWrapRef = useRef<HTMLDivElement | null>(null);
  const charRefs = useRef<Array<HTMLSpanElement | null>>([]);

  useEffect(() => {
    const reduced =
      typeof window !== "undefined" &&
      window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
    if (outroPlaying) {
      if (reduced) {
        planetModeActions.finishOutro();
      } else {
        setMode("outro");
      }
      return;
    }
    if (planetOpen && !glassMode && introPlaying) {
      if (reduced) {
        planetModeActions.setIntroPlaying(false);
      } else {
        setMode("intro");
      }
      return;
    }
    if (!planetOpen && !outroPlaying) {
      setMode(null);
    }
  }, [planetOpen, glassMode, introPlaying, outroPlaying]);

  useEffect(() => {
    if (!mode) return;
    const canvas = canvasRef.current;
    const ctx = canvas?.getContext("2d");
    if (!canvas || !ctx) {
      if (mode === "outro") planetModeActions.finishOutro();
      else planetModeActions.setIntroPlaying(false);
      setMode(null);
      return;
    }

    if (starCanvasRef.current) {
      drawCosmicStarGrain(starCanvasRef.current);
    }

    let raf = 0;
    const start = performance.now();
    let spin = 0.55;
    let lastNow = start;
    let revealedHeaderTabs = false;
    let revealedChatPanels = false;

    const finish = () => {
      cancelAnimationFrame(raf);
      if (mode === "outro") {
        planetModeActions.finishOutro();
      } else {
        planetModeActions.setIntroPlaying(false);
      }
      setMode(null);
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") finish();
    };
    window.addEventListener("keydown", onKeyDown);

    const tick = (now: number) => {
      const dt = Math.min(50, now - lastNow);
      lastNow = now;
      const elapsed = now - start;

      if (mode === "intro") {
        const p = clamp(elapsed / TOTAL_DURATION_MS);
        const enterEnd = 0.44;
        const holdEnd = 0.64;

        const bgIn = easeOutCubic(clamp(p / 0.14));
        const zoomInK = easeOutExpo(clamp((p - 0.03) / (enterEnd - 0.03)));
        const enterK = clamp((p - 0.02) / (enterEnd - 0.04));
        const exitRaw = clamp((p - holdEnd) / (1 - holdEnd));
        const exitEased = easeInCubic(exitRaw);

        if (!revealedHeaderTabs && exitRaw >= 0.22) {
          revealedHeaderTabs = true;
          planetModeActions.setIntroPlaying(false);
        }

        spin += dt * 0.00072;

        const bgOut = 1 - easeOutCubic(clamp((exitRaw - 0.18) / 0.82));
        const bgAlpha = bgIn * bgOut;
        if (backdropRef.current) {
          backdropRef.current.style.backgroundColor = `rgba(22, 22, 22, ${bgAlpha.toFixed(3)})`;
        }

        if (starCanvasRef.current) {
          const starIn = easeOutCubic(clamp((p - 0.08) / 0.22));
          const starOut = 1 - easeOutCubic(clamp((exitRaw - 0.25) / 0.7));
          starCanvasRef.current.style.opacity = (starIn * starOut).toFixed(3);
        }

        const scaleVal = exitRaw > 0 ? 1 + exitEased * 0.12 : 0.48 + 0.52 * zoomInK;
        const opacityVal =
          exitRaw > 0
            ? 1 - easeInCubic(clamp((exitRaw - 0.25) / 0.75))
            : clamp(zoomInK * 1.45);
        const blurVal = exitRaw > 0 ? exitEased * 2.5 : (1 - zoomInK) * 6;

        if (saturnWrapRef.current) {
          saturnWrapRef.current.style.transform = `scale(${scaleVal.toFixed(4)})`;
          saturnWrapRef.current.style.opacity = opacityVal.toFixed(3);
          saturnWrapRef.current.style.filter =
            blurVal > 0.15 ? `blur(${blurVal.toFixed(1)}px)` : "none";
        }

        renderAsciiSaturnFrame(ctx, canvas.width, canvas.height, spin, enterK, exitRaw);

        const labelExitK = easeInOutCubic(clamp(exitRaw / 0.52));
        if (labelWrapRef.current) {
          labelWrapRef.current.style.opacity = (1 - labelExitK).toFixed(3);
          labelWrapRef.current.style.transform = `translateY(${(-labelExitK * 14).toFixed(1)}px)`;
          labelWrapRef.current.style.filter =
            labelExitK > 0.05 ? `blur(${(labelExitK * 4).toFixed(1)}px)` : "none";
        }

        let charIndex = 0;
        for (let i = 0; i < LABEL_TEXT.length; i++) {
          const ch = LABEL_TEXT[i];
          if (ch === " ") continue;
          const el = charRefs.current[charIndex];
          if (el) {
            const k = easeOutCubic(clamp((p - 0.24 - charIndex * 0.015) / 0.14));
            el.style.opacity = k.toFixed(3);
            el.style.transform = `translateY(${((1 - k) * 8).toFixed(1)}px)`;
            if (k <= 0.02 || k >= 0.76) {
              el.textContent = ch;
            } else {
              const pick = Math.floor(elapsed * 0.04 + charIndex * 3.7) % SCRAMBLE.length;
              el.textContent = SCRAMBLE[pick];
            }
          }
          charIndex++;
        }

        if (p < 1) { raf = requestAnimationFrame(tick); } else { finish(); }
      } else {
        // close:implode · 2200ms · label:PLANET MODE · -25deg Warm Ivory
        const c = clamp(elapsed / OUTRO_DURATION_MS);
        const assembleEnd = 0.42;
        const holdEnd = 0.48;
        const assembleK = easeOutCubic(clamp(c / assembleEnd));
        const departK = clamp((c - holdEnd) / (1 - holdEnd));

        // Reveal ZCode chat + restore sidebar & right side pane smoothly as Saturn dissolves into dust
        if (!revealedChatPanels && departK >= 0.14) {
          revealedChatPanels = true;
          planetModeActions.revealChatDuringOutro();
        }

        spin -= dt * 0.00086;

        const bgIn = easeOutCubic(clamp(c / 0.34));
        const bgOut = 1 - easeOutCubic(clamp((departK - 0.16) / 0.84));
        const bgAlpha = bgIn * bgOut;
        if (backdropRef.current) {
          backdropRef.current.style.backgroundColor = `rgba(22, 22, 22, ${bgAlpha.toFixed(3)})`;
        }

        if (starCanvasRef.current) {
          const starIn = easeOutCubic(clamp(c / 0.25));
          const starOut = 1 - easeOutCubic(clamp((departK - 0.25) / 0.75));
          starCanvasRef.current.style.opacity = (starIn * starOut).toFixed(3);
        }

        let scaleVal = 1;
        let opacityVal = 1;
        let blurVal = 0;
        let scatterK = 0;

        if (c <= assembleEnd) {
          scatterK = 1 - assembleK;
          scaleVal = 1 + (1 - assembleK) * 0.12;
          opacityVal = easeOutCubic(clamp(assembleK * 1.4));
          blurVal = (1 - assembleK) * 2.5;
        } else if (c <= holdEnd) {
          scatterK = 0;
          scaleVal = 1;
          opacityVal = 1;
          blurVal = 0;
        } else {
          const dk = easeInCubic(departK);
          scaleVal = 1 - dk * 0.45;
          scatterK = dk;
          opacityVal = 1 - dk;
          blurVal = dk * 3.5;
        }

        if (saturnWrapRef.current) {
          saturnWrapRef.current.style.transform = `scale(${scaleVal.toFixed(4)})`;
          saturnWrapRef.current.style.opacity = opacityVal.toFixed(3);
          saturnWrapRef.current.style.filter =
            blurVal > 0.15 ? `blur(${blurVal.toFixed(1)}px)` : "none";
        }

        renderAsciiSaturnFrame(ctx, canvas.width, canvas.height, spin, 1, scatterK);

        const lIn = easeOutCubic(clamp((c - 0.16) / 0.22));
        const lOut = easeInCubic(clamp((departK - 0.05) / 0.45));
        if (labelWrapRef.current) {
          labelWrapRef.current.style.opacity = (lIn * (1 - lOut)).toFixed(3);
          labelWrapRef.current.style.transform = `translateY(${((1 - lIn) * 10 - lOut * 12).toFixed(1)}px)`;
          labelWrapRef.current.style.filter =
            lOut > 0.05 ? `blur(${(lOut * 4).toFixed(1)}px)` : "none";
        }

        let charIndex = 0;
        for (let i = 0; i < LABEL_TEXT.length; i++) {
          const ch = LABEL_TEXT[i];
          if (ch === " ") continue;
          const el = charRefs.current[charIndex];
          if (el) {
            const ck = easeOutCubic(clamp((c - 0.14 - charIndex * 0.012) / 0.16));
            const dk = clamp((departK - charIndex * 0.018) / 0.28);
            el.style.opacity = (ck * (1 - dk)).toFixed(3);
            el.style.transform = `translateY(${((1 - ck) * 6).toFixed(1)}px)`;
            if ((ck > 0.05 && ck < 0.72) || (dk > 0.15 && dk < 0.85)) {
              const pick = Math.floor(c * 110 + charIndex * 4.1) % SCRAMBLE.length;
              el.textContent = SCRAMBLE[pick];
            } else {
              el.textContent = ch;
            }
          }
          charIndex++;
        }

        if (c < 1) { raf = requestAnimationFrame(tick); } else { finish(); }
      }
    };

    raf = requestAnimationFrame(tick);
    return () => {
      cancelAnimationFrame(raf);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [mode]);

  if (!mode) return null;

  let nonSpaceIdx = 0;
  return (
    <div
      ref={backdropRef}
      data-testid="planet-mode-intro"
      data-planet-intro-mode={mode}
      onClick={() => {
        if (mode === "outro") planetModeActions.finishOutro();
        else planetModeActions.setIntroPlaying(false);
        setMode(null);
      }}
      title="Click to skip"
      className="fixed inset-0 z-50 flex flex-col items-center justify-center overflow-hidden select-none"
      style={{ backgroundColor: "rgba(22, 22, 22, 0)" }}
    >
      <canvas
        ref={starCanvasRef}
        width={1806}
        height={864}
        className="pointer-events-none absolute inset-0 h-full w-full object-cover"
        style={{ opacity: 0 }}
      />

      <div
        ref={saturnWrapRef}
        className="pointer-events-none relative z-10 flex items-center justify-center"
        style={{
          width: "min(660px, 80vw)",
          height: "min(460px, 58vh)",
          marginTop: "-42px",
          opacity: 0,
          willChange: "transform, opacity, filter",
        }}
      >
        <canvas
          ref={canvasRef}
          width={860}
          height={860}
          className="h-[min(660px,80vh)] w-[min(660px,80vw)] max-w-none object-contain"
        />
      </div>

      <div
        ref={labelWrapRef}
        aria-label="Planet Mode"
        className="pointer-events-none relative z-10 -mt-12 flex items-baseline justify-center uppercase"
        style={{
          fontFamily: '"Segoe UI Variable Display", "Segoe UI", system-ui, sans-serif',
          fontSize: "clamp(26px, 3vw, 40px)",
          fontWeight: 300,
          letterSpacing: "0.26em",
          textIndent: "0.26em",
          color: "#dfd5be",
          willChange: "transform, opacity, filter",
        }}
      >
        {LABEL_TEXT.split("").map((ch, idx) => {
          if (ch === " ") {
            return (
              <span key={idx} className="inline-block" style={{ width: "0.55em" }}>
                &nbsp;
              </span>
            );
          }
          const slot = nonSpaceIdx++;
          return (
            <span
              key={idx}
              ref={(el) => {
                charRefs.current[slot] = el;
              }}
              className="inline-block text-center"
              style={{ minWidth: "0.65em", opacity: 0 }}
            >
              {ch}
            </span>
          );
        })}
      </div>
    </div>
  );
}
