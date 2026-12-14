import { describe, expect, test } from "bun:test";
import {
  SUBMENU_CLOSE_DELAY,
  SUBMENU_SWITCH_DELAY,
  createSubmenuHover,
  isInSafeCorridor,
  submenuNearEdge,
} from "./submenu-hover.js";

function makeFakeTimers() {
  let now = 0;
  let nextId = 1;
  const timers = new Map();

  return {
    get activeCount() {
      return timers.size;
    },
    setTimer(fn, ms) {
      const id = nextId++;
      timers.set(id, { fn, due: now + ms });
      return id;
    },
    clearTimer(id) {
      timers.delete(id);
    },
    advance(ms) {
      const target = now + ms;
      while (true) {
        let earliestId = null;
        let earliest = null;
        for (const [id, entry] of timers) {
          if (entry.due <= target && (!earliest || entry.due < earliest.due)) {
            earliest = entry;
            earliestId = id;
          }
        }
        if (earliestId === null) break;
        timers.delete(earliestId);
        now = earliest.due;
        earliest.fn();
      }
      now = target;
    },
  };
}

describe("safe corridor geometry", () => {
  const leftSubmenu = { left: 240, right: 460, top: 200, bottom: 560 };
  const rightSubmenu = { left: 540, right: 760, top: 200, bottom: 560 };

  test("identifies near edge for left- and right-side submenus", () => {
    expect(submenuNearEdge({ x: 500, y: 220 }, leftSubmenu)).toBe(460);
    expect(submenuNearEdge({ x: 500, y: 220 }, rightSubmenu)).toBe(540);
    expect(submenuNearEdge({ x: 300, y: 220 }, leftSubmenu)).toBe(null);
  });

  test("detects diagonal aim toward left-side and right-side submenus", () => {
    const origin = { x: 500, y: 220 };
    // Diagonal down-left toward leftSubmenu.
    expect(isInSafeCorridor(origin, { x: 480, y: 310 }, leftSubmenu)).toBe(true);
    // Straight vertical down is outside the aim triangle.
    expect(isInSafeCorridor(origin, { x: 500, y: 310 }, leftSubmenu)).toBe(false);
    // Moving away (right) from leftSubmenu is outside.
    expect(isInSafeCorridor(origin, { x: 515, y: 260 }, leftSubmenu)).toBe(false);
    // Way above the top edge (beyond padding) is outside.
    expect(isInSafeCorridor(origin, { x: 480, y: 170 }, leftSubmenu)).toBe(false);

    // Diagonal down-right toward rightSubmenu.
    expect(isInSafeCorridor(origin, { x: 520, y: 340 }, rightSubmenu)).toBe(true);
    expect(isInSafeCorridor(origin, { x: 500, y: 340 }, rightSubmenu)).toBe(false);
  });
});

describe("createSubmenuHover", () => {
  test("opens immediately on mouse hover without autofocus and ignores touch hover", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id, opts) => events.push(["open", id, opts]),
      onClose: (id) => events.push(["close", id]),
    });

    // Touch pointerenter should not open on hover.
    ctrl.enterTrigger("picker", { pointerType: "touch" }, "btn-picker");
    expect(ctrl.activeId).toBe(null);
    expect(events).toEqual([]);

    // Mouse pointerenter opens immediately with focus: false.
    ctrl.enterTrigger("picker", { pointerType: "mouse" }, "btn-picker");
    expect(ctrl.activeId).toBe("picker");
    expect(events).toEqual([["open", "picker", { focus: false, trigger: "btn-picker" }]]);
    expect(clock.activeCount).toBe(0);
  });

  test("grace period keeps submenu open when entering submenu before delay elapses", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id) => events.push(["open", id]),
      onClose: (id) => events.push(["close", id]),
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });

    clock.advance(SUBMENU_CLOSE_DELAY - 20);
    expect(ctrl.activeId).toBe("picker");

    ctrl.enterSubmenu("picker", { pointerType: "mouse" });
    expect(clock.activeCount).toBe(0);

    clock.advance(1000);
    expect(ctrl.activeId).toBe("picker");
    expect(events).toEqual([["open", "picker"]]);
  });

  test("settling on a non-submenu sibling row closes the submenu after grace delay", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id) => events.push(["open", id]),
      onClose: (id) => events.push(["close", id]),
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });
    ctrl.enterSibling({ pointerType: "mouse", clientX: 500, clientY: 260 });

    clock.advance(SUBMENU_CLOSE_DELAY - 1);
    expect(ctrl.activeId).toBe("picker");

    clock.advance(1);
    expect(ctrl.activeId).toBe(null);
    expect(events).toEqual([["open", "picker"], ["close", "picker"]]);
  });

  test("returning from submenu to a sibling row closes cleanly after grace delay", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id) => events.push(["open", id]),
      onClose: (id) => events.push(["close", id]),
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });
    ctrl.enterSubmenu("picker", { pointerType: "mouse" });

    // Moving from submenu back onto a sibling row in the parent menu schedules close.
    ctrl.leaveSubmenu("picker", { pointerType: "mouse" });
    ctrl.enterSibling({ pointerType: "mouse", clientX: 500, clientY: 300 });
    expect(ctrl.activeId).toBe("picker");

    clock.advance(SUBMENU_CLOSE_DELAY);
    expect(ctrl.activeId).toBe(null);
    expect(events).toEqual([["open", "picker"], ["close", "picker"]]);
  });

  test("safe corridor preserves submenu during slow diagonal traversal across siblings, but closes if cursor stops or moves straight down", () => {
    const clock = makeFakeTimers();
    const events = [];
    const submenuRect = { left: 240, right: 460, top: 200, bottom: 560 };
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id) => events.push(["open", id]),
      onClose: (id) => events.push(["close", id]),
      getSubmenuRect: () => submenuRect,
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });

    // Slow diagonal travel taking > closeDelay total, making monotonic horizontal progress toward x=460.
    clock.advance(100);
    ctrl.enterSibling({ pointerType: "mouse", clientX: 490, clientY: 270 });
    clock.advance(100);
    ctrl.moveInParent({ pointerType: "mouse", clientX: 478, clientY: 330 });
    clock.advance(100);
    ctrl.moveInParent({ pointerType: "mouse", clientX: 465, clientY: 390 });
    expect(ctrl.activeId).toBe("picker");

    // Reaches submenu safely after 300ms total diagonal travel!
    ctrl.enterSubmenu("picker", { pointerType: "mouse" });
    clock.advance(500);
    expect(ctrl.activeId).toBe("picker");

    // Now test moving diagonally briefly then turning straight down: should close after grace delay.
    ctrl.leaveSubmenu("picker", { pointerType: "mouse" });
    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });
    clock.advance(50);
    ctrl.moveInParent({ pointerType: "mouse", clientX: 492, clientY: 250 });
    // Now move strictly vertically (no closer to x=460): should NOT extend close timer.
    clock.advance(100);
    ctrl.moveInParent({ pointerType: "mouse", clientX: 492, clientY: 290 });
    clock.advance(65);
    expect(ctrl.activeId).toBe(null);
    expect(events).toEqual([["open", "picker"], ["close", "picker"]]);
  });

  test("switching triggers swaps submenus cleanly after switchDelay, and entering original submenu cancels the switch", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id) => events.push(["open", id]),
      onClose: (id) => events.push(["close", id]),
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });
    ctrl.enterTrigger("goto", { pointerType: "mouse" });

    // Still on picker before switchDelay elapses.
    clock.advance(SUBMENU_SWITCH_DELAY - 10);
    expect(ctrl.activeId).toBe("picker");

    // If pointer enters picker's submenu in time (diagonal pass over goto), switch is cancelled.
    ctrl.enterSubmenu("picker", { pointerType: "mouse" });
    clock.advance(200);
    expect(ctrl.activeId).toBe("picker");
    expect(events).toEqual([["open", "picker"]]);

    // Now actually hover goto and settle past switchDelay -> swaps cleanly.
    ctrl.leaveSubmenu("picker", { pointerType: "mouse" });
    ctrl.enterTrigger("goto", { pointerType: "mouse" });
    clock.advance(SUBMENU_SWITCH_DELAY);
    expect(ctrl.activeId).toBe("goto");
    expect(events).toEqual([
      ["open", "picker"],
      ["close", "picker"],
      ["open", "goto"],
    ]);
  });

  test("clicking or pressing ArrowRight on an already hover-opened trigger keeps it open and focuses it", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id, opts) => events.push(["open", id, opts.focus]),
      onClose: (id) => events.push(["close", id]),
      onFocus: (id) => events.push(["focus", id]),
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" }, "btn");
    expect(events).toEqual([["open", "picker", false]]);

    // Clicking does NOT toggle close; it keeps picker open and focuses its first item.
    ctrl.openClick("picker", "btn");
    expect(ctrl.activeId).toBe("picker");
    expect(events).toEqual([["open", "picker", false], ["focus", "picker"]]);

    // ArrowRight on a closed trigger opens with focus: true and prevents default.
    let prevented = false;
    let stopped = false;
    ctrl.onTriggerKeyDown(
      "goto",
      {
        key: "ArrowRight",
        currentTarget: "btn-goto",
        preventDefault() { prevented = true; },
        stopPropagation() { stopped = true; },
      },
    );
    expect(prevented).toBe(true);
    expect(stopped).toBe(true);
    expect(ctrl.activeId).toBe("goto");
    expect(events).toEqual([
      ["open", "picker", false],
      ["focus", "picker"],
      ["close", "picker"],
      ["open", "goto", true],
    ]);
  });

  test("supports dynamic registration (MoveToFolder) and clears all timers on reset, notifyClosed, unregister, and destroy", () => {
    const clock = makeFakeTimers();
    const events = [];
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    const unregister = ctrl.register("move-to-folder", {
      open: ({ focus }) => events.push(["open", focus]),
      close: () => events.push(["close"]),
      focus: () => events.push(["focus"]),
      getRect: () => ({ left: 260, right: 480, top: 100, bottom: 260 }),
    });

    ctrl.enterTrigger("move-to-folder", { pointerType: "mouse" });
    ctrl.leaveTrigger("move-to-folder", { pointerType: "mouse", clientX: 240, clientY: 120 });
    expect(clock.activeCount).toBe(1);

    // reset() clears pending close timer without firing onClose.
    ctrl.reset();
    expect(clock.activeCount).toBe(0);
    expect(ctrl.activeId).toBe(null);
    clock.advance(500);
    expect(events).toEqual([["open", false]]);

    // Reopen, schedule close, then notifyClosed (e.g. Escape/ArrowLeft) clears timers.
    ctrl.enterTrigger("move-to-folder", { pointerType: "mouse" });
    ctrl.leaveTrigger("move-to-folder", { pointerType: "mouse" });
    expect(clock.activeCount).toBe(1);
    ctrl.notifyClosed("move-to-folder");
    expect(clock.activeCount).toBe(0);
    expect(ctrl.activeId).toBe(null);

    // Reopen, schedule close, then unregister clears timers cleanly.
    ctrl.enterTrigger("move-to-folder", { pointerType: "mouse" });
    ctrl.leaveTrigger("move-to-folder", { pointerType: "mouse" });
    expect(clock.activeCount).toBe(1);
    unregister();
    expect(clock.activeCount).toBe(0);
    expect(ctrl.activeId).toBe(null);

    // destroy() clears any timers cleanly as well.
    ctrl.destroy();
    expect(clock.activeCount).toBe(0);
  });

  test("diagonal corridor traversal across a second trigger defers switching until cursor settles", () => {
    const clock = makeFakeTimers();
    const events = [];
    const submenuRect = { left: 240, right: 460, top: 200, bottom: 560 };
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: (id) => events.push(["open", id]),
      onClose: (id) => events.push(["close", id]),
      getSubmenuRect: () => submenuRect,
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    ctrl.leaveTrigger("picker", { pointerType: "mouse", clientX: 500, clientY: 220 });
    ctrl.enterTrigger("goto", { pointerType: "mouse", clientX: 492, clientY: 310 });

    // Moving diagonally across goto toward picker's left-side submenu keeps deferring the switch.
    clock.advance(40);
    ctrl.moveInParent({ pointerType: "mouse", clientX: 482, clientY: 330 });
    clock.advance(40);
    ctrl.moveInParent({ pointerType: "mouse", clientX: 470, clientY: 350 });
    expect(ctrl.activeId).toBe("picker");

    // Once the pointer stops moving toward picker's submenu, goto opens after switchDelay.
    clock.advance(SUBMENU_SWITCH_DELAY);
    expect(ctrl.activeId).toBe("goto");
    expect(events).toEqual([["open", "picker"], ["close", "picker"], ["open", "goto"]]);
  });

  test("declined onOpen returning false leaves activeId null", () => {
    const clock = makeFakeTimers();
    const ctrl = createSubmenuHover({
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      onOpen: () => false,
    });

    ctrl.enterTrigger("picker", { pointerType: "mouse" });
    expect(ctrl.activeId).toBe(null);
  });
});
