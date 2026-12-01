import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

/** Platform window frame and shared viewport signals (visibility, reduced motion, DPR). */
const agent = typeof navigator === "undefined" ? "" : navigator.userAgent;
export const os = /Macintosh/.test(agent) ? "mac" : /Windows/.test(agent) ? "windows" : "other";
export const drawsWindowControls = os === "windows";

export const frame = $state({
  maximized: false,
  minimized: false,
  documentVisible: typeof document === "undefined" ? true : !document.hidden,
  reducedMotion: false,
  dpr: typeof window === "undefined" ? 1 : window.devicePixelRatio || 1,
  get visible() {
    return this.documentVisible && !this.minimized;
  },
});

if (typeof window !== "undefined" && typeof document !== "undefined") {
  const motion = window.matchMedia?.("(prefers-reduced-motion: reduce)");
  if (motion) {
    frame.reducedMotion = motion.matches;
    motion.addEventListener?.("change", () => (frame.reducedMotion = motion.matches));
  }
  document.addEventListener("visibilitychange", () => (frame.documentVisible = !document.hidden));
  let densityQuery = null;
  const watchDensity = () => {
    densityQuery?.removeEventListener?.("change", watchDensity);
    frame.dpr = window.devicePixelRatio || 1;
    densityQuery = window.matchMedia?.(`(resolution: ${frame.dpr}dppx)`) ?? null;
    densityQuery?.addEventListener?.("change", watchDensity);
  };
  watchDensity();
}

let watching = false;

/** Native frame state from the shell; no polling while at rest. */
export function watchFrame() {
  if (watching || !drawsWindowControls) return;
  watching = true;
  let revision = 0;
  listen("window-state", (event) => {
    revision++;
    frame.maximized = event.payload?.maximized === true;
    frame.minimized = event.payload?.minimized === true;
  }).then(() => {
    const ticket = revision;
    const window = getCurrentWindow();
    return Promise.all([window.isMaximized(), window.isMinimized()]).then(([maximized, minimized]) => {
      if (revision !== ticket) return;
      frame.maximized = maximized;
      frame.minimized = minimized;
    });
  }).catch(() => {});
}

export const minimizeWindow = () => getCurrentWindow().minimize().catch(() => {});
export const toggleMaximizeWindow = () => getCurrentWindow().toggleMaximize().catch(() => {});
export const closeWindow = () => getCurrentWindow().close().catch(() => {});
