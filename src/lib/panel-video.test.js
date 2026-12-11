import { expect, test } from "bun:test";
import { createPanelVideoPlacer, floatVideoLayout } from "./panel-video.js";

function loop(videoWidth, videoHeight) {
  let writes = 0;
  const video = {
    videoWidth,
    videoHeight,
    style: new Proxy({}, { set: (style, k, v) => { writes++; return Reflect.set(style, k, v); } }),
  };
  return { video, writes: () => writes };
}

test("metadata and resize do not restyle a fitted loop unless its placement changes", () => {
  const place = createPanelVideoPlacer();
  const first = loop(0, 0);
  expect(place(first.video, 350, 600, 2)).toBeNull();
  first.video.videoWidth = 540;
  first.video.videoHeight = 960;
  expect(place(first.video, 350, 600, 2)).toEqual({ sx: 13, sy: 12, w: 324, h: 576 });
  place(first.video, 350, 600, 2);
  expect(first.writes()).toBe(4);

  const incoming = loop(540, 960);
  place(incoming.video, 350, 600, 2);
  expect(incoming.video.style).toEqual({ left: "13px", top: "12px", width: "324px", height: "576px" });
  place(incoming.video, 350, 600, 1);
  expect(incoming.video.style).toEqual({ left: "0px", top: "-11.11px", width: "350px", height: "622.22px" });

  incoming.video.videoWidth = 960;
  incoming.video.videoHeight = 540;
  place(incoming.video, 350, 600, 1);
  expect(incoming.video.style).toEqual({ left: "-358.33px", top: "0px", width: "1066.67px", height: "600px" });
  place(incoming.video, 370, 600, 1);
  expect(incoming.video.style.left).toBe("-348.33px");
});

test("mask layouts survive an identical fit but not a subpixel change in a floating edge", () => {
  const fit = { sx: 13, sy: 12, w: 324, h: 576 };
  const mask = floatVideoLayout(350, 600, fit, null);
  expect(floatVideoLayout(350, 600, { ...fit }, mask)).toBe(mask);
  const resized = floatVideoLayout(350, 600, { ...fit, sx: 12.999, w: 324.002 }, mask);
  expect(resized.x0).toBe(12.999);
  expect(resized.dx).toBe(12.999 * 3);
  expect(floatVideoLayout(350, 600, { sx: 0.5, sy: 0, w: 349, h: 600 }, mask)).toBeNull();
  expect(floatVideoLayout(350, 600, null, mask)).toBeNull();
});
