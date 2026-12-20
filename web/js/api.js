// Thin client for the /api surface.
import { config } from "./config.js";

// Hook for the app layer: called when a request fails at the network level —
// fetch rejected before any HTTP response exists (server unreachable, link
// broken) — as distinct from an HTTP error status or an aborted request. Such
// a failure says as much about the WebSocket (same origin, same path) as it
// does about this request, so app.js uses it to reclaim a socket that still
// reports OPEN. See `setNetworkErrorHook`.
let networkErrorHook = null;
export function setNetworkErrorHook(fn) {
  networkErrorHook = fn;
}

// fetch rejects with a TypeError when the network fails; HTTP error statuses
// and aborts surface as other error types and deliberately do not count (a
// wedged MPD that merely times out must not churn a healthy WebSocket).
function noteNetworkError(err) {
  if (err instanceof TypeError) networkErrorHook?.(err);
}

async function errorFromResponse(res) {
  let detail = res.statusText;
  try {
    const data = await res.json();
    if (data && typeof data.error === "string") detail = data.error;
  } catch {
    // Non-JSON error body; keep the status text.
  }
  return new Error(`${res.status} ${detail}`.trim());
}

export async function get(path, params, signal) {
  const url = new URL(config.apiBase + path, location.origin);
  for (const [k, v] of Object.entries(params || {})) {
    if (v !== undefined && v !== null && v !== "") url.searchParams.set(k, v);
  }
  let res;
  try {
    res = await fetch(url, signal ? { signal } : undefined);
  } catch (err) {
    noteNetworkError(err);
    throw err;
  }
  if (!res.ok) throw await errorFromResponse(res);
  return res.json();
}

const POST_TIMEOUT_MS = 20000;

export async function post(path, body) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), POST_TIMEOUT_MS);
  try {
    const res = await fetch(config.apiBase + path, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body || {}),
      signal: controller.signal,
    });
    if (!res.ok) throw await errorFromResponse(res);
    if (res.status === 204 || res.status === 205) return {};
    return res.json().catch(() => ({}));
  } catch (err) {
    if (err?.name === "AbortError") throw new Error("Request timed out — MPD may be unreachable");
    noteNetworkError(err);
    throw err;
  } finally {
    clearTimeout(timer);
  }
}

export function artUrl(file) {
  if (!file) return null;
  return `${config.apiBase}/albumart?uri=${encodeURIComponent(file)}`;
}
