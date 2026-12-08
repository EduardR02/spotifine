const DIRECTIONAL_KEYS = new Set([
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "Home",
  "End",
  "PageUp",
  "PageDown",
]);

const ARROW_WIDGET_ROLES = new Set([
  "slider",
  "menu",
  "menuitem",
  "menuitemcheckbox",
  "menuitemradio",
  "listbox",
  "option",
  "radiogroup",
  "radio",
  "tab",
  "tablist",
  "separator",
]);

const ARROW_CONTAINER_SELECTOR = '[role="menu"], [role="listbox"], [role="tablist"], [role="radiogroup"]';

const NON_TEXT_INPUT_TYPES = new Set([
  "button",
  "checkbox",
  "color",
  "file",
  "hidden",
  "image",
  "radio",
  "range",
  "reset",
  "submit",
]);

function isTextEditable(el) {
  if (!el) return false;
  if (el.isContentEditable) return true;
  const tag = el.tagName?.toUpperCase();
  if (tag === "TEXTAREA") return true;
  if (tag === "INPUT") {
    const type = (el.getAttribute?.("type") ?? el.type ?? "text").toLowerCase();
    return !NON_TEXT_INPUT_TYPES.has(type);
  }
  return false;
}

function isArrowWidget(el) {
  if (!el) return false;
  if (el.tagName?.toUpperCase() === "SELECT") return true;
  const role = el.getAttribute?.("role");
  if (role && ARROW_WIDGET_ROLES.has(role)) return true;
  return Boolean(el.closest?.(ARROW_CONTAINER_SELECTOR));
}

/**
 * Decides whether a keydown represents deliberate keyboard UI navigation.
 * Media keys, hardware volume wheels, window-switch chords (Alt+Tab), global
 * shortcuts (Space, Ctrl+F, Ctrl/Alt+Arrow), and plain page scrolling do not.
 */
export function isKeyboardNavKey(event, activeElement = null) {
  if (!event || event.ctrlKey || event.altKey || event.metaKey) return false;
  if (event.key === "Tab") return true;
  if (event.key === "ContextMenu" || (event.shiftKey && event.key === "F10")) return true;
  if (DIRECTIONAL_KEYS.has(event.key)) {
    return !isTextEditable(activeElement) && isArrowWidget(activeElement);
  }
  return false;
}

/**
 * Tracks keyboard-navigation modality on `document.documentElement` via the
 * `data-kbd-nav` attribute so Chromium's broad `:focus-visible` heuristic
 * cannot surface focus rings on window focus changes, media keys, or hardware
 * volume wheels.
 */
export function installKeyboardNav(win = window, doc = document) {
  const root = doc?.documentElement;
  if (!win || !root) return () => {};

  const setActive = (active) => {
    if (active) root.setAttribute("data-kbd-nav", "");
    else root.removeAttribute("data-kbd-nav");
  };

  setActive(false);

  const onKeyDown = (event) => {
    if (isKeyboardNavKey(event, doc.activeElement)) setActive(true);
  };
  const onPointerDown = () => setActive(false);
  const onBlur = () => setActive(false);
  const onVisibilityChange = () => {
    if (doc.hidden) setActive(false);
  };

  win.addEventListener("keydown", onKeyDown, true);
  win.addEventListener("pointerdown", onPointerDown, true);
  win.addEventListener("blur", onBlur);
  doc.addEventListener("visibilitychange", onVisibilityChange);

  return () => {
    win.removeEventListener("keydown", onKeyDown, true);
    win.removeEventListener("pointerdown", onPointerDown, true);
    win.removeEventListener("blur", onBlur);
    doc.removeEventListener("visibilitychange", onVisibilityChange);
    setActive(false);
  };
}
