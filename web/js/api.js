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

// Hook for the app layer: fired when a command POST fails before any HTTP
// response came back — the request timed out (the path is half-open: common
// right after a phone wakes, and the kept-alive views mean the UI can look
// fully functional while it is) or the network rejected it outright. Such a
// failure is exactly what the app's reachability probe measures, so the hook
// lets a timed-out tap trigger the re-verification that raises or clears the
// outage banner instead of ending with a toast and a possibly stale UI. HTTP
// error statuses deliberately do not fire this: a 502 proves the server
// answered, and its message already reached the user.
let stallHook = null;
export function setStallHook(fn) {
  stallHook = fn;
}

// One wording for transport failures, shared by the outage banner, command
// toasts and view error panes: the same network condition should read the
// same everywhere. HTTP errors keep their status-prefixed message.
export function describeError(err) {
  if (err?.name === "AbortError") return "MPD may be unreachable (timed out)";
  if (err instanceof TypeError) return "Can't reach the server";
  return err?.message || String(err);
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
    // Humanize the network-level failure at the source: the raw TypeError
    // message ("Failed to fetch") is never useful to a user, and every caller
    // — banner, toast, error pane — should read the same. Aborts pass through
    // unchanged: callers that own the signal (search cancellation, the probe)
    // key off its error type, and HTTP errors have their own message below.
    if (err instanceof TypeError) throw new Error(describeError(err));
    throw err;
  }
  if (!res.ok) throw await errorFromResponse(res);
  return res.json();
}

// Commands are small MPD operations — on a healthy LAN they answer well under
// a second. A POST still hanging at this deadline means the network is
// half-open (the post-wake window) or MPD is wedged; in both cases the user
// needs the transport controls back — they are disabled while a command is
// pending — and an honest error fast. The server bounds MPD-side work with
// its own (60s) command timeout independently.
const POST_TIMEOUT_MS = 10_000;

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
    noteNetworkError(err);
    // Path-level failure (timeout or network rejection): hand it to the
    // app's probe. Keyed off the raw error, so HTTP errors from
    // `errorFromResponse` (plain Errors) do not fire the hook.
    if (err?.name === "AbortError" || err instanceof TypeError) stallHook?.(err);
    // Uniform wording for every failure mode (timeout, network, HTTP error);
    // the hooks above saw the raw error, so they still key off its real type.
    throw new Error(describeError(err));
  } finally {
    clearTimeout(timer);
  }
}

export function artUrl(file) {
  if (!file) return null;
  return `${config.apiBase}/albumart?uri=${encodeURIComponent(file)}`;
}
