import { untrack } from "svelte";
import { loadCataloguePage } from "./state.svelte.js";

/** Release-group filter options shared by ArtistView and DiscographyView. */
export const GROUPS = [
  { id: "all", label: "All", types: ["albums", "singles", "compilations"] },
  { id: "albums", label: "Albums", types: ["albums"] },
  { id: "singles", label: "Singles & EPs", types: ["singles"] },
  { id: "compilations", label: "Compilations", types: ["compilations"] },
];

export const RELEASE_KEYS = ["albums", "singles", "compilations"];

export function releaseKind(release) {
  const count = release.tracks?.length ?? 0;
  if (count === 1) return "Single";
  if (count <= 6) return "EP";
  return "Album";
}

/** Reactive paginated catalogue loader for DiscographyView and AppearsOnView. */
export function createCataloguePaging({
  getId,
  releaseTypes,
  pageSize = 4,
  mayLoad = null,
  seedTotal = null,
  errorMessage = "Could not load more of this catalogue.",
}) {
  let releases = $state([]);
  let nextOffset = $state(0);
  let total = $state(0);
  let loading = $state(false);
  let error = $state("");
  let loadedKey = "";
  let generation = 0;

  const keyOf = () => `${getId()}::${releaseTypes().join(",")}`;

  async function loadNext(key = keyOf(), expected = generation) {
    const id = getId();
    if (
      !id ||
      expected !== generation ||
      keyOf() !== key ||
      loading ||
      nextOffset == null ||
      (mayLoad && !untrack(mayLoad))
    ) return;
    const offset = nextOffset;
    loading = true;
    error = "";
    try {
      const page = await loadCataloguePage(id, releaseTypes(), offset, pageSize);
      if (expected !== generation || keyOf() !== key) return;
      const known = new Set(releases.map((release) => release.id));
      for (const release of page?.releases ?? []) {
        if (!release?.id || known.has(release.id)) continue;
        releases.push(release);
        known.add(release.id);
      }
      total = page?.total ?? total;
      nextOffset = page?.next_offset ?? null;
    } catch (reason) {
      if (expected === generation) error = String(reason || errorMessage);
    } finally {
      if (expected === generation) loading = false;
    }
  }

  function reset() {
    const key = keyOf();
    if (!getId() || key === loadedKey) return;
    loadedKey = key;
    generation += 1;
    const expected = generation;
    loading = false;
    releases = [];
    nextOffset = 0;
    total = seedTotal ? untrack(seedTotal) : 0;
    error = "";
    queueMicrotask(() => loadNext(key, expected));
  }

  return {
    get releases() { return releases; },
    get nextOffset() { return nextOffset; },
    get total() { return total; },
    get loading() { return loading; },
    get error() { return error; },
    loadNext,
    reset,
  };
}

/** IntersectionObserver sentinel inside the nearest `.scroll` container (400px margin). */
export function sentinelLoader(node, load) {
  if (!node) return;
  const root = node.closest(".scroll");
  if (!root) return;
  const observer = new IntersectionObserver((entries) => {
    if (entries.some((entry) => entry.isIntersecting)) load();
  }, { root, rootMargin: "0px 0px 400px 0px" });
  observer.observe(node);
  return () => observer.disconnect();
}
