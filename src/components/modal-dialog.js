/**
 * Action for native modal <dialog> overlays: syncs open/close with showModal(),
 * intercepts Escape cancel and backdrop clicks, and runs optional initial focus.
 */
export function modalDialog(node, initial) {
  let opts = initial ?? {};

  function sync() {
    if (opts.open && !node.open) {
      node.showModal();
      const focusTarget = opts.focus;
      if (focusTarget) queueMicrotask(() => focusTarget(node));
    } else if (!opts.open && node.open) {
      node.close();
    }
  }

  function onCancel(event) {
    event.preventDefault();
    if (!opts.busy) opts.onClose?.();
  }

  function onClick(event) {
    if (event.target === node && !opts.busy) opts.onClose?.();
  }

  node.addEventListener("cancel", onCancel);
  node.addEventListener("click", onClick);
  sync();

  return {
    update(next) {
      opts = next ?? {};
      sync();
    },
    destroy() {
      node.removeEventListener("cancel", onCancel);
      node.removeEventListener("click", onClick);
      if (node.open) node.close();
    },
  };
}
