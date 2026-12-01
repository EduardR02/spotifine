<script>
  import { writeClipboard } from "../lib/spotify-link.js";
  import Icon from "./Icon.svelte";

  /** "Copy link" item with inline feedback before auto-closing the host menu. */
  let { link, close } = $props();

  let copied = $state("idle");
  let timer = 0;
  let generation = 0;
  $effect(() => {
    link;
    copied = "idle";
    return () => {
      generation += 1;
      clearTimeout(timer);
    };
  });

  async function copy() {
    const target = link;
    if (!target) return;
    const mine = generation;
    const ok = await writeClipboard(target);
    if (mine !== generation) return;
    copied = ok ? "copied" : "failed";
    clearTimeout(timer);
    if (ok) {
      timer = setTimeout(() => {
        if (mine === generation) close?.(true);
      }, 900);
    }
  }
</script>

<button
  class="menu-item"
  role="menuitem"
  class:done={copied === "copied"}
  class:failed={copied === "failed"}
  disabled={!link}
  onclick={copy}
>
  <Icon name={copied === "copied" ? "check" : "copy"} size={16} />
  <span class="menu-label">
    {copied === "copied" ? "Link copied" : copied === "failed" ? "Copy failed" : "Copy link"}
  </span>
</button>
