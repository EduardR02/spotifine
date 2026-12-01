<script>
  import Icon from "./Icon.svelte";

  let {
    value = $bindable(""),
    input = $bindable(null),
    placeholder = "",
    ariaLabel = "",
    className = "",
    iconSize = 14,
    clearSize = 11,
    clearTitle = "Clear",
    clearLabel = "Clear",
    alwaysClear = false,
    spellcheck = false,
    onsubmit = null,
    onClear = null,
    oninput = null,
    onkeydown = null,
    onblur = null,
    onfocus = null,
    trailing = null,
    ...rest
  } = $props();

  function clear() {
    if (onClear) {
      onClear();
    } else {
      value = "";
      input?.focus();
    }
  }
</script>

{#snippet inner()}
  <Icon name="search" size={iconSize} />
  <input
    bind:this={input}
    bind:value
    {placeholder}
    aria-label={ariaLabel || placeholder}
    {spellcheck}
    {oninput}
    {onkeydown}
    {onblur}
    {onfocus}
    {...rest}
  />
  {@render trailing?.()}
  {#if alwaysClear || value}
    <button
      type="button"
      class="field-btn"
      title={clearTitle}
      aria-label={clearLabel}
      onclick={clear}
    >
      <Icon name="x" size={clearSize} />
    </button>
  {/if}
{/snippet}

{#if onsubmit}
  <form class={["field", className]} {onsubmit} data-tauri-drag-region="false">
    {@render inner()}
  </form>
{:else}
  <span class={["field", className]}>
    {@render inner()}
  </span>
{/if}
