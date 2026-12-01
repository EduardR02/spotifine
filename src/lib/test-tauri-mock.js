/* Shared Svelte rune + Tauri IPC mock harness for frontend unit tests. */

export function installStateStub() {
  globalThis.$state ??= Object.assign((value) => value, { raw: (value) => value });
  globalThis.$derived ??= Object.assign((value) => value, { by: (fn) => fn() });
}

export async function settle(ticks = 12) {
  for (let i = 0; i < ticks; i++) await Promise.resolve();
}

export function installTauriMock(onInvoke) {
  const previousWindow = globalThis.window;
  const requests = [];
  const handlers = new Map();
  const callbacks = new Map();
  let callbackId = 0;

  globalThis.window = {
    __TAURI_INTERNALS__: {
      convertFileSrc: (path, protocol) => `http://${protocol}.localhost/${encodeURIComponent(path)}`,
      transformCallback(callback) {
        callbacks.set(++callbackId, callback);
        return callbackId;
      },
      invoke(command, args) {
        if (command === "plugin:event|listen") {
          handlers.set(args.event, callbacks.get(args.handler));
          return Promise.resolve(args.handler);
        }
        if (onInvoke) {
          const result = onInvoke(command, args);
          if (result !== undefined) return result;
        }
        return new Promise((resolve, reject) => requests.push({ command, args, resolve, reject }));
      },
    },
  };

  return {
    requests,
    handlers,
    emit(event, payload) {
      handlers.get(event)?.({ payload });
    },
    restore() {
      if (previousWindow === undefined) delete globalThis.window;
      else globalThis.window = previousWindow;
    },
  };
}
