import { describe, expect, test } from "bun:test";
import { installKeyboardNav, isKeyboardNavKey } from "./keyboard-nav.js";

function makeTarget() {
  const listeners = new Map();
  return {
    addEventListener(type, fn, capture = false) {
      const key = `${type}:${Boolean(capture)}`;
      if (!listeners.has(key)) listeners.set(key, new Set());
      listeners.get(key).add(fn);
    },
    removeEventListener(type, fn, capture = false) {
      listeners.get(`${type}:${Boolean(capture)}`)?.delete(fn);
    },
    dispatch(type, event = {}, capture = false) {
      for (const fn of listeners.get(`${type}:${Boolean(capture)}`) ?? []) fn(event);
    },
  };
}

function makeElement(tagName, { role = null, type = null, contentEditable = false, container = false } = {}) {
  return {
    tagName,
    type,
    isContentEditable: contentEditable,
    getAttribute(name) {
      if (name === "role") return role;
      if (name === "type") return type;
      return null;
    },
    closest() {
      return container ? {} : null;
    },
  };
}

describe("isKeyboardNavKey", () => {
  test("accepts plain Tab, Shift+Tab, ContextMenu, and Shift+F10", () => {
    expect(isKeyboardNavKey({ key: "Tab" })).toBe(true);
    expect(isKeyboardNavKey({ key: "Tab", shiftKey: true })).toBe(true);
    expect(isKeyboardNavKey({ key: "ContextMenu" })).toBe(true);
    expect(isKeyboardNavKey({ key: "F10", shiftKey: true })).toBe(true);
    expect(isKeyboardNavKey({ key: "F10" })).toBe(false);
  });

  test("ignores modifier chords, media keys, hardware volume wheels, and global shortcuts", () => {
    const ignored = [
      { key: "Tab", altKey: true },
      { key: "Tab", ctrlKey: true },
      { key: "Tab", metaKey: true },
      { key: "MediaPlayPause" },
      { key: "MediaTrackNext" },
      { key: "MediaTrackPrevious" },
      { key: "MediaStop" },
      { key: "AudioVolumeUp" },
      { key: "AudioVolumeDown" },
      { key: "AudioVolumeMute" },
      { key: " " },
      { key: "Escape" },
      { key: "Enter" },
      { key: "Alt" },
      { key: "Control" },
      { key: "Shift" },
      { key: "Meta" },
      { key: "f", ctrlKey: true },
      { key: "ArrowRight", ctrlKey: true },
      { key: "ArrowLeft", altKey: true },
      { key: "Unidentified" },
    ];
    const slider = makeElement("SPAN", { role: "slider" });
    for (const event of ignored) {
      expect(isKeyboardNavKey(event, slider)).toBe(false);
    }
  });

  test("enables directional navigation only on arrow-navigated widgets, not buttons or text fields", () => {
    const button = makeElement("BUTTON");
    const body = makeElement("BODY");
    const textInput = makeElement("INPUT", { type: "text" });
    const textarea = makeElement("TEXTAREA");
    const slider = makeElement("SPAN", { role: "slider" });
    const menuItem = makeElement("BUTTON", { role: "menuitem" });
    const separator = makeElement("DIV", { role: "separator" });
    const select = makeElement("SELECT");

    expect(isKeyboardNavKey({ key: "ArrowDown" }, button)).toBe(false);
    expect(isKeyboardNavKey({ key: "PageDown" }, body)).toBe(false);
    expect(isKeyboardNavKey({ key: "ArrowLeft" }, textInput)).toBe(false);
    expect(isKeyboardNavKey({ key: "ArrowRight" }, textarea)).toBe(false);

    expect(isKeyboardNavKey({ key: "ArrowRight" }, slider)).toBe(true);
    expect(isKeyboardNavKey({ key: "Home" }, slider)).toBe(true);
    expect(isKeyboardNavKey({ key: "ArrowDown" }, menuItem)).toBe(true);
    expect(isKeyboardNavKey({ key: "ArrowLeft" }, separator)).toBe(true);
    expect(isKeyboardNavKey({ key: "ArrowDown" }, select)).toBe(true);
  });
});

describe("installKeyboardNav", () => {
  test("toggles data-kbd-nav on keyboard navigation and clears it on pointer, blur, and hide", () => {
    const win = makeTarget();
    const attrs = new Set();
    const doc = {
      ...makeTarget(),
      hidden: false,
      activeElement: makeElement("BUTTON"),
      documentElement: {
        setAttribute: (name) => attrs.add(name),
        removeAttribute: (name) => attrs.delete(name),
      },
    };

    const dispose = installKeyboardNav(win, doc);
    expect(attrs.has("data-kbd-nav")).toBe(false);

    // Media keys, volume wheel, and Alt+Tab do not enable keyboard nav.
    win.dispatch("keydown", { key: "AudioVolumeUp" }, true);
    win.dispatch("keydown", { key: "MediaPlayPause" }, true);
    win.dispatch("keydown", { key: "Tab", altKey: true }, true);
    expect(attrs.has("data-kbd-nav")).toBe(false);

    // Tab enters keyboard nav; pointerdown exits it.
    win.dispatch("keydown", { key: "Tab" }, true);
    expect(attrs.has("data-kbd-nav")).toBe(true);
    win.dispatch("pointerdown", {}, true);
    expect(attrs.has("data-kbd-nav")).toBe(false);

    // Window blur (switching apps) clears keyboard nav so returning does not re-show rings.
    win.dispatch("keydown", { key: "Tab" }, true);
    expect(attrs.has("data-kbd-nav")).toBe(true);
    win.dispatch("blur", {});
    expect(attrs.has("data-kbd-nav")).toBe(false);

    // Arrow key on a slider enters keyboard nav; hiding the window clears it.
    doc.activeElement = makeElement("SPAN", { role: "slider" });
    win.dispatch("keydown", { key: "ArrowRight" }, true);
    expect(attrs.has("data-kbd-nav")).toBe(true);
    doc.hidden = true;
    doc.dispatch("visibilitychange", {});
    expect(attrs.has("data-kbd-nav")).toBe(false);

    // Disposing removes listeners and leaves the attribute cleared.
    win.dispatch("keydown", { key: "Tab" }, true);
    expect(attrs.has("data-kbd-nav")).toBe(true);
    dispose();
    expect(attrs.has("data-kbd-nav")).toBe(false);
    win.dispatch("keydown", { key: "Tab" }, true);
    expect(attrs.has("data-kbd-nav")).toBe(false);
  });
});
