import { expect, test } from "bun:test";

test("a tainted source does not poison the worker's next readable picture", async () => {
  const previous = {
    canvas: globalThis.OffscreenCanvas,
    post: globalThis.postMessage,
    message: globalThis.onmessage,
  };
  const answers = [];

  class Canvas {
    constructor(w, h) {
      this._width = w;
      this._height = h;
      this.tainted = false;
      this.pixel = [0, 0, 0, 255];
      const canvas = this;
      this.ctx = {
        canvas,
        clearRect() {},
        drawImage(source) {
          canvas.tainted ||= Boolean(source.tainted);
          if (source.pixel) canvas.pixel = source.pixel;
        },
        getImageData(x, y, w, h) {
          if (canvas.tainted) throw new DOMException("The canvas is tainted", "SecurityError");
          const data = new Uint8ClampedArray(w * h * 4);
          for (let i = 0; i < data.length; i += 4) data.set(canvas.pixel, i);
          return { data };
        },
      };
    }
    get width() { return this._width; }
    set width(value) { this._width = value; this.tainted = false; }
    get height() { return this._height; }
    set height(value) { this._height = value; this.tainted = false; }
    getContext(kind) { return kind === "2d" ? this.ctx : null; }
  }

  try {
    globalThis.OffscreenCanvas = Canvas;
    globalThis.postMessage = (answer) => answers.push(answer);
    await import(`./haze.worker.js?taint-recovery=${Date.now()}`);
    globalThis.onmessage({ data: { type: "init" } });
    const geo = { w: 16, h: 16, left: 0.62, immersive: true };
    globalThis.onmessage({ data: {
      type: "render", key: "tainted", seq: 1, fade: "track",
      source: { width: 40, height: 40, tainted: true, close() {} },
      geo, tint: [0.5, 0.3, 0.25], scale: 1,
    } });
    globalThis.onmessage({ data: {
      type: "render", key: "readable", seq: 2, fade: "track", video: true,
      source: { width: 40, height: 40, tainted: false, pixel: [0, 0, 0, 255], close() {} },
      geo, tint: [0.5, 0.3, 0.25], scale: 1,
    } });
    expect(answers.at(-1)).toEqual({ type: "blank", seq: 2 });
  } finally {
    globalThis.OffscreenCanvas = previous.canvas;
    globalThis.postMessage = previous.post;
    globalThis.onmessage = previous.message;
  }
});
