import { expect, test } from "bun:test";
import { CONTROLS_KEY, readControlProfiles, writeControlProfiles } from "./player-bar-controls.js";

function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => { map.set(key, String(value)); },
  };
}

test("empty or invalid storage defaults both panel-closed and panel-open profiles to all visible", () => {
  const allOn = { speed: true, lyrics: true, mute: true, artwork: true, metadata: true, library: true };
  expect(readControlProfiles(memoryStorage())).toEqual({ closed: allOn, open: allOn });
  expect(readControlProfiles(memoryStorage({ [CONTROLS_KEY]: "{bad" }))).toEqual({ closed: allOn, open: allOn });
});

test("panel-open and panel-closed profiles persist and toggle independently", () => {
  const storage = memoryStorage();
  const profiles = readControlProfiles(storage);
  profiles.open.artwork = false;
  profiles.open.metadata = false;
  profiles.open.lyrics = false;
  profiles.closed.mute = false;
  writeControlProfiles(profiles, storage);

  const reloaded = readControlProfiles(storage);
  expect(reloaded.open).toEqual({ speed: true, lyrics: false, mute: true, artwork: false, metadata: false, library: true });
  expect(reloaded.closed).toEqual({ speed: true, lyrics: true, mute: false, artwork: true, metadata: true, library: true });
});

test("a previously saved flat preference seeds both states until edited independently", () => {
  const storage = memoryStorage({
    [CONTROLS_KEY]: JSON.stringify({ speed: false, lyrics: false, mute: true, artwork: true, metadata: false, library: true }),
  });
  const loaded = readControlProfiles(storage);
  expect(loaded.closed).toEqual({ speed: false, lyrics: false, mute: true, artwork: true, metadata: false, library: true });
  expect(loaded.open).toEqual({ speed: false, lyrics: false, mute: true, artwork: true, metadata: false, library: true });

  loaded.open.artwork = false;
  loaded.open.lyrics = true;
  writeControlProfiles(loaded, storage);
  const next = readControlProfiles(storage);
  expect(next.closed.artwork).toBe(true);
  expect(next.open.artwork).toBe(false);
  expect(next.closed.lyrics).toBe(false);
  expect(next.open.lyrics).toBe(true);
});
