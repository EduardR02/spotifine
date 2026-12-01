/** Bounded LRU cache with optional wall-clock TTL and single-flight `load`. */
export function createLruCache({ max, maxAgeMs = Infinity } = {}) {
  const entries = new Map();
  const pending = new Map();
  let epoch = 0;

  function read(key, touch) {
    const entry = entries.get(key);
    if (!entry) return undefined;
    if (maxAgeMs < Infinity) {
      const age = Date.now() - entry.at;
      if (age < 0 || age > maxAgeMs) {
        entries.delete(key);
        return undefined;
      }
    }
    if (touch) {
      entries.delete(key);
      entries.set(key, entry);
    }
    return entry.value;
  }

  function set(key, value) {
    entries.delete(key);
    entries.set(key, { value, at: Date.now() });
    while (entries.size > max) entries.delete(entries.keys().next().value);
    return value;
  }

  function load(key, fetcher) {
    const hit = read(key, true);
    if (hit !== undefined) return Promise.resolve(hit);
    const inflight = pending.get(key);
    if (inflight) return inflight;
    const asked = epoch;
    let request;
    try {
      request = Promise.resolve(fetcher());
    } catch (error) {
      request = Promise.reject(error);
    }
    const promise = request
      .then((value) => {
        if (asked === epoch && pending.get(key) === promise) set(key, value);
        return value;
      })
      .finally(() => {
        if (pending.get(key) === promise) pending.delete(key);
      });
    pending.set(key, promise);
    return promise;
  }

  return {
    get: (key) => read(key, true),
    peek: (key) => read(key, false),
    set,
    load,
    delete: (key) => { entries.delete(key); pending.delete(key); },
    dropPending() { epoch++; pending.clear(); },
    clear() { epoch++; entries.clear(); pending.clear(); },
    keys: () => entries.keys(),
    pendingKeys: () => pending.keys(),
  };
}

/** FIFO async queue so serialized mutations compute against settled state. */
export function createSerialQueue() {
  let tail = null;
  return {
    run(task) {
      const execute = () => {
        try { return task(); }
        catch (error) { return Promise.reject(error); }
      };
      const operation = tail ? tail.then(execute, execute) : Promise.resolve(execute());
      const pending = operation.finally(() => { if (tail === pending) tail = null; });
      tail = pending;
      return pending;
    },
    reset() { tail = null; },
  };
}
