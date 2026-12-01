/** Bounded LRU memo + FIFO concurrency-limited queue for cover hue reads. */
export function boundedReads(read, { max, limit }) {
  const memo = new Map();
  const queue = [];
  let reading = 0;

  const pump = () => {
    while (reading < limit && queue.length) {
      const next = queue.shift();
      reading += 1;
      (async () => read(next.value))()
        .then(next.resolve, next.reject)
        .finally(() => {
          reading -= 1;
          pump();
        });
    }
  };

  return (key, value) => {
    const hit = memo.get(key);
    if (hit) return hit;
    const pending = new Promise((resolve, reject) => {
      queue.push({ value, resolve, reject });
      pump();
    });
    memo.set(key, pending);
    pending.catch(() => {
      if (memo.get(key) === pending) memo.delete(key);
    });
    if (memo.size > max) memo.delete(memo.keys().next().value);
    return pending;
  };
}
