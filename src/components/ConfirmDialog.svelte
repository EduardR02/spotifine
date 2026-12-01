<script>
  import { modalDialog } from "./modal-dialog.js";

  let {
    open,
    title,
    message,
    confirmLabel = "Confirm",
    busyLabel = "Working…",
    busy = false,
    error = "",
    onConfirm,
    onCancel,
  } = $props();

  let cancelButton = $state(null);
  const titleId = "confirm-dialog-title";
  const messageId = "confirm-dialog-message";
  const cancel = () => { if (!busy) onCancel?.(); };
</script>

<dialog
  class="confirm-dialog glass-overlay"
  use:modalDialog={{ open, busy, onClose: cancel, focus: () => cancelButton?.focus() }}
  aria-labelledby={titleId}
  aria-describedby={messageId}
  aria-busy={busy}
>
  <div class="dialog-sheet">
    <div class="dialog-copy">
      <h2 id={titleId}>{title}</h2>
      <p id={messageId}>{message}</p>
      {#if error}<p class="dialog-error" role="alert">{error}</p>{/if}
    </div>
    <div class="dialog-actions">
      <button class="pill" bind:this={cancelButton} disabled={busy} onclick={cancel}>Cancel</button>
      <button class="pill danger" disabled={busy} onclick={onConfirm}>
        {busy ? busyLabel : confirmLabel}
      </button>
    </div>
  </div>
</dialog>
