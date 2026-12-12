// Shared UI helpers: HTML escaping and transient toasts.
let toastRoot;

function ensureRoot() {
  if (!toastRoot) {
    toastRoot = document.createElement("div");
    toastRoot.className = "toasts";
    toastRoot.setAttribute("aria-live", "polite");
    document.body.appendChild(toastRoot);
  }
  return toastRoot;
}

function dismiss(el) {
  clearTimeout(el._timer);
  el.classList.remove("show");
  el.addEventListener("transitionend", () => el.remove(), { once: true });
  // Fallback in case transitionend never fires (tab hidden, reduced motion).
  setTimeout(() => el.remove(), 500);
}

// `type` picks the visual style: "error" (default, red), "success" (green) or
// "info" (accent). Errors linger a little longer so they are not missed. An
// optional `action` ({ label, onAction }) renders a button — used for undo —
// and keeps the toast up long enough to be clicked; action toasts are not
// dismissed by a stray body click.
export function toast(message, { type = "error", timeout, action } = {}) {
  const root = ensureRoot();
  const el = document.createElement("div");
  el.className = `toast ${type}`;
  const msg = document.createElement("span");
  msg.className = "toast-msg";
  msg.textContent = message;
  el.appendChild(msg);
  if (action) {
    el.classList.add("with-action");
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "toast-action";
    btn.textContent = action.label;
    btn.addEventListener("click", (event) => {
      event.stopPropagation();
      action.onAction?.();
      dismiss(el);
    });
    el.appendChild(btn);
  } else {
    // Without an action the whole toast is a dismiss target.
    el.title = "Dismiss";
    el.addEventListener("click", () => dismiss(el));
  }
  root.appendChild(el);
  requestAnimationFrame(() => el.classList.add("show"));
  const fallback = action ? 8000 : type === "error" ? 6000 : 3500;
  el._timer = setTimeout(() => dismiss(el), timeout ?? fallback);
}

export function escapeHtml(value) {
  return String(value ?? "").replace(/[&<>"']/g, (ch) => ({
    "&": "&amp;",
    "<": "&lt;",
    ">": "&gt;",
    '"': "&quot;",
    "'": "&#39;",
  }[ch]));
}

// A styled, non-blocking replacement for window.confirm(). Returns a promise
// that resolves true when confirmed and false when cancelled (Cancel button,
// Escape, or a backdrop click). Uses a native <dialog>, so focus is trapped
// and restored by the browser.
export function confirmDialog({
  title = "Are you sure?",
  message = "",
  confirmLabel = "Confirm",
  cancelLabel = "Cancel",
  danger = false,
} = {}) {
  return new Promise((resolve) => {
    const dlg = document.createElement("dialog");
    dlg.className = "confirm-dialog";
    dlg.innerHTML = `
      <div class="confirm-header"><h2>${escapeHtml(title)}</h2></div>
      ${message ? `<div class="confirm-body">${escapeHtml(message)}</div>` : ""}
      <div class="confirm-actions">
        <button type="button" data-cancel>${escapeHtml(cancelLabel)}</button>
        <button type="button" data-confirm class="${danger ? "danger" : ""}">${escapeHtml(confirmLabel)}</button>
      </div>
    `;
    document.body.appendChild(dlg);
    let result = false;
    dlg.querySelector("[data-cancel]").addEventListener("click", () => dlg.close());
    dlg.querySelector("[data-confirm]").addEventListener("click", () => {
      result = true;
      dlg.close();
    });
    // Escape (the native "cancel" event) and a backdrop click both cancel.
    dlg.addEventListener("cancel", (event) => {
      event.preventDefault();
      dlg.close();
    });
    dlg.addEventListener("click", (event) => {
      if (event.target === dlg) dlg.close();
    });
    dlg.addEventListener("close", () => {
      dlg.remove();
      resolve(result);
    });
    dlg.showModal();
    dlg.querySelector("[data-confirm]").focus();
  });
}
