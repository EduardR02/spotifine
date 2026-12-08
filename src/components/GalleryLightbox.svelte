<script>
  import { coverUrl } from "../lib/state.svelte.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import Icon from "./Icon.svelte";
  import { modalDialog } from "./modal-dialog.js";

  let { open = false, images = [], index = 0, name = "", onStep, onClose } = $props();

  const captionId = "gallery-lightbox-caption";
  const total = $derived(images.length);
  const position = $derived(total ? Math.min(index, total - 1) : 0);
  const shot = $derived(images[position] ?? null);
  const source = $derived(shot?.url ?? "");
  const src = $derived(coverUrl(source));
  const width = $derived(Number(shot?.width) > 0 ? Number(shot.width) : null);
  const height = $derived(Number(shot?.height) > 0 ? Number(shot.height) : null);
  const pendingAspect = $derived(width && height ? width / height : 1);
  const tone = $derived(coverTone(source, name));

  $effect(() => {
    if (!open || !total) return;
    for (const offset of [1, -1]) {
      const url = images[(position + offset + total) % total]?.url;
      if (url) new Image().src = coverUrl(url);
    }
  });

  const step = (delta) => { if (total > 1) onStep?.(delta); };
  function onKeydown(event) {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    step(event.key === "ArrowLeft" ? -1 : 1);
  }
</script>

<dialog
  class="lightbox"
  use:modalDialog={{ open, onClose, focus: (el) => el.focus() }}
  tabindex="-1"
  aria-label={`${name} — picture ${position + 1} of ${total}`}
  aria-describedby={captionId}
  onkeydown={onKeydown}
  style:--tone-glow={tone.glow}
>
  <figure class="shot">
    {#if src}
      <img {src} alt={name} {width} {height} draggable="false" decoding="async" />
    {:else}
      <span class="shot-pending" style:aspect-ratio={pendingAspect}></span>
    {/if}
    <figcaption class="shot-caption" id={captionId}>
      <span class="shot-name">{name}</span>
      {#if total > 1}<span class="shot-n tnum">{position + 1} / {total}</span>{/if}
    </figcaption>
  </figure>

  {#if total > 1}
    <button class="shot-step prev glass-plate" title="Previous picture" aria-label="Previous picture" onclick={() => step(-1)}>
      <Icon name="back" size={18} />
    </button>
    <button class="shot-step next glass-plate" title="Next picture" aria-label="Next picture" onclick={() => step(1)}>
      <Icon name="fwd" size={18} />
    </button>
  {/if}
  <button class="shot-close glass-plate" title="Close" aria-label="Close picture" onclick={() => onClose?.()}>
    <Icon name="x" size={16} />
  </button>
</dialog>

<style>
  .lightbox {
    position: fixed; inset: 0; place-items: center;
    width: 100vw; height: 100vh; max-width: none; max-height: none;
    margin: 0; padding: var(--s7); border: 0; background: none; overflow: hidden;
  }
  /* Keep display: grid scoped to [open] so closed <dialog> stays hidden. */
  .lightbox[open] { display: grid; }
  .lightbox::backdrop { background: color-mix(in srgb, var(--bg-0) 92%, transparent); }
  .lightbox:focus-visible, :global(:root[data-kbd-nav]) .lightbox:focus-visible { outline: none; box-shadow: none; }
  .shot { display: flex; flex-direction: column; align-items: center; gap: var(--s3); margin: 0; }
  .shot img {
    width: auto; height: auto; max-width: min(1600px, 84vw); max-height: 82vh; border-radius: var(--r3);
    box-shadow: 0 32px 80px rgba(0, 0, 0, 0.8), 0 30px 96px -26px color-mix(in srgb, var(--tone-glow) 62%, transparent);
  }
  .shot-pending {
    display: block; width: min(560px, 70vw); max-height: 82vh; border-radius: var(--r3);
    background: radial-gradient(120% 110% at 18% 8%, color-mix(in srgb, var(--fg) 7%, transparent) 0%, transparent 58%),
      linear-gradient(146deg, var(--bg-3) 0%, var(--bg-2) 100%);
  }
  .shot-caption { display: flex; align-items: baseline; gap: var(--s3); font-family: var(--font-small); font-size: var(--t-12); color: var(--fg-2); }
  .shot-name { color: var(--fg-1); }
  .shot-n { color: var(--fg-3); font-size: var(--t-11); }
  .shot-step, .shot-close { position: absolute; display: grid; place-items: center; border-radius: var(--rf); color: var(--fg-1); transition: color var(--d1) var(--ease); }
  .shot-step::after, .shot-close::after { content: ""; position: absolute; inset: 0; border-radius: inherit; pointer-events: none; background: rgba(255, 255, 255, 0); transition: background-color var(--d1) var(--ease); }
  .shot-step:hover, .shot-close:hover { color: var(--fg); }
  .shot-step:hover::after, .shot-close:hover::after { background: rgba(255, 255, 255, 0.1); }
  .shot-step { top: 50%; width: 44px; height: 44px; transform: translateY(-50%); }
  .shot-step.prev { left: var(--s5); }
  .shot-step.next { right: var(--s5); }
  .shot-close { top: var(--s5); right: var(--s5); width: 34px; height: 34px; }
</style>
