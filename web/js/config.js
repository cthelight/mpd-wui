// Runtime configuration for the mpd-wui frontend.
// All endpoints are same-origin; no external hosts are ever contacted.
// The display name (wordmark + tab title) is injected by the server into the
// `app-title` meta tag; it is configurable and defaults to "MPD: <host>".
const appTitle =
  document.querySelector('meta[name="app-title"]')?.content || "mpd-wui";

export const config = {
  apiBase: "/api",
  appTitle,
  wsUrl: (proto, host) =>
    `${proto === "https:" ? "wss" : "ws"}://${host}/ws`,
};

// Build stamp for the frontend actually running: the most recent fix commit
// whose changes are included here. Bump it whenever a round lands. Settings →
// Server shows it, so a phone under test can be matched against the repo
// without guessing whether the browser served current JS (assets were cached
// for up to ten minutes before debug builds went no-cache — "I think the new
// code was running" was unfalsifiable until this existed).
export const UI_BUILD = "2ad3648";
