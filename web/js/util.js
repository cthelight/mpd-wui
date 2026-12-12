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
// "info" (accent). Errors linger a little longer so they are not missed.
export function toast(message, { type = "error", timeout } = {}) {
  const root = ensureRoot();
  const el = document.createElement("div");
  el.className = `toast ${type}`;
  el.textContent = message;
  el.title = "Dismiss";
  // Clicking a toast dismisses it early.
  el.addEventListener("click", () => dismiss(el));
  root.appendChild(el);
  requestAnimationFrame(() => el.classList.add("show"));
  el._timer = setTimeout(() => dismiss(el), timeout ?? (type === "error" ? 6000 : 3500));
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
