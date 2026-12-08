import { expect, test } from "bun:test";
import { installStateStub, installTauriMock, settle } from "./test-tauri-mock.js";

installStateStub();
const { soloist, watchSoloist } = await import("./soloist.svelte.js");

test("Soloist pulls current status after registering and on remount", async () => {
  let status = { supported: true, state: "starting" };
  const mock = installTauriMock((command) => {
    if (command === "soloist_status") return Promise.resolve(status);
    if (command === "plugin:event|unlisten") return Promise.resolve();
  });
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const registration = Promise.withResolvers();
  window.__TAURI_INTERNALS__.invoke = (command, args) => command === "plugin:event|listen"
    ? registration.promise.then(() => invoke(command, args))
    : invoke(command, args);
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: (event) => mock.handlers.delete(event) };

  let stop = watchSoloist();
  try {
    await settle();
    status = { supported: true, state: "ready" };
    mock.emit("soloist-status", status);
    registration.resolve();
    await settle();
    expect(soloist.status?.state).toBe("ready");

    stop();
    status = { supported: true, state: "off" };
    mock.emit("soloist-status", status);
    stop = watchSoloist();
    await settle();
    expect(soloist.status?.state).toBe("off");
  } finally {
    stop();
    mock.restore();
  }
});
