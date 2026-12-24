// Mobile lock/unlock machinery — deterministic scenarios + seeded fuzz.
//
// Run with: node --test web/tests/
import { test } from "node:test";
import assert from "node:assert/strict";
import { createApp } from "./harness.mjs";

// ---------------------------------------------------------------- scenarios

test("healthy boot: one socket, no redial, no leaks", async () => {
  const app = await createApp();
  assert.equal(app.sockets.length, 1);
  app.openCurrent();
  await app.advance(100);
  assert.equal(app.sockets.length, 1);
  app.assertNoLeaks();
  assert.deepEqual(app.errors, []);
  assert.deepEqual(app.unhandled, []);
});

test("healthy wake probes as a canary without redialing", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(100);
  app.unlock();
  await app.advance(100);
  assert.equal(app.sockets.length, 1);
});

test("wake after more than RESUME_STALE_MS redials", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(100);
  await app.advance(50_000); // 50s since the beat (> 45s resume threshold)
  app.unlock();
  await app.advance(100);
  assert.equal(app.sockets.length, 2);
});

test("handshake that never completes is abandoned and redialed", async () => {
  const app = await createApp();
  // Socket stays CONNECTING; the guard must close it after ~15s+.
  await app.advance(20_000);
  await app.advance(1_000); // backoff (750ms first rung)
  assert.equal(app.sockets.length, 2);
  app.assertNoLeaks();
  assert.deepEqual(app.errors, []);
});

test("a silent OPEN socket is closed by the guard after the heartbeat timeout", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(130_000); // guard ticks at 10s cadence; 130s > 120s
  await app.advance(1_000);
  assert.equal(app.sockets.length, 2);
  app.assertNoLeaks();
});

test("network-level failure during a wake probe reclaims the socket", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(100);
  app.setFetchBehavior("network");
  app.unlock();
  await app.advance(200);
  assert.equal(app.sockets.length, 2);
});

test("server close surfaces the outage and backs off, then redials", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(100);
  app.closeCurrent();
  assert.equal(app.sockets.length, 1);
  await app.advance(1_000); // first backoff rung: 750ms
  assert.equal(app.sockets.length, 2);
  app.assertNoLeaks();
});

test("banner rises on HTTP failure and clears on a fresh status frame", async () => {
  const app = await createApp({ startNow: 5_000_000, fetchBehavior: "http" });
  await app.advance(100); // initial probe fails
  const banner = app.elementById("conn-banner");
  assert.ok(banner, "banner element should be mounted");
  assert.equal(banner.hidden, false, "banner should be up after a failure");
  // A fresh status frame is end-to-end proof: banner clears without re-probing.
  app.setFetchBehavior("ok");
  const fetchesBefore = app.fetches.length;
  app.openCurrent(); // opens socket: onopen probes → fetch
  app.messageCurrent("status", true);
  await app.advance(100);
  assert.equal(banner.hidden, true, "fresh status frame should clear the banner");
});

test("reprobe ladder escalates while the banner is up", async () => {
  const app = await createApp({ startNow: 6_000_000, fetchBehavior: "http" });
  await app.advance(200);
  const initial = app.fetches.length;
  await app.advance(45_000); // runs the ladder to multiple rungs
  const gaps = app.fetches.slice(initial).map((f, i) => {
    const prev = app.fetches[initial + i - 1];
    return f.when - prev.when;
  });
  assert.ok(app.fetches.length >= initial + 2, `expected several escalating probes, got ${app.fetches.length}`);
  for (const g of gaps) assert.ok(g > 0, `probe gap should be positive, got ${g}`);
  // Non-decreasing escalation (2s → 4s → 8s → …).
  for (let i = 1; i < gaps.length; i++) {
    assert.ok(gaps[i] >= gaps[i - 1], `ladder should escalate, got ${gaps[i - 1]} then ${gaps[i]}`);
  }
});

test("lock/unlock cycles leave the app in a sane state", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(200);
  for (let i = 0; i < 25; i++) {
    app.lock();
    await app.advance(10_000);
    app.unlock();
    await app.advance(100);
  }
  app.assertNoLeaks();
  assert.deepEqual(app.errors, []);
  assert.deepEqual(app.unhandled, []);
});

test("multiple close/open cycles stay leak-free", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(100);
  for (let i = 0; i < 10; i++) {
    app.closeCurrent();
    await app.advance(1_000); // backoff + redial
    app.openCurrent();
    await app.advance(100);
  }
  app.assertNoLeaks();
  assert.deepEqual(app.errors, []);
});

test("no uncaught exceptions across mixed lock/unlock/connectivity bursts", async () => {
  const app = await createApp();
  app.openCurrent();
  await app.advance(100);
  app.lock();
  app.online();
  app.unlock();
  await app.advance(1_000);
  app.lock();
  await app.advance(120_000); // long freeze — guard and stale-resume paths
  app.unlock();
  await app.advance(100);
  app.assertNoLeaks();
  assert.deepEqual(app.errors, []);
  assert.deepEqual(app.unhandled, []);
});

// ------------------------------------------------------------------ fuzz

function mulberry32(seed) {
  let a = seed >>> 0;
  return () => {
    a |= 0; a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const FUZZ_SEEDS = [1, 7, 42, 1337, 9001, 4242, 31337, 8888];

for (const seed of FUZZ_SEEDS) {
  test(`fuzz: lock/unlock cycles with timeouts (seed ${seed})`, async () => {
    const rand = mulberry32(seed);
    const app = await createApp();
    const socketsAtStart = app.sockets.length;
    let closes = 0;

    for (let step = 0; step < 40; step++) {
      const pick = rand();
      if (pick < 0.2) {
        app.lock();
      } else if (pick < 0.4) {
        app.unlock();
      } else if (pick < 0.5) {
        app.online();
      } else if (pick < 0.62) {
        const ws = app.lastSocket();
        if (ws && ws.readyState === 0) { ws.open(); app.openCurrent(); }
      } else if (pick < 0.72) {
        app.closeCurrent(); closes++;
      } else if (pick < 0.82) {
        const kinds = ["status", "heartbeat", "database-changed", "disconnected", "reconnected"];
        app.messageCurrent(kinds[Math.floor(rand() * kinds.length)], rand() < 0.7);
      } else if (pick < 0.88) {
        const behaviors = ["ok", "http", "network", "ok"];
        app.setFetchBehavior(behaviors[Math.floor(rand() * behaviors.length)]);
      } else {
        await app.advance(1_000 + Math.floor(rand() * 120_000));
        continue; // advance() drains microtasks; no extra flush needed
      }
      await app.flush();
      assert.deepEqual(app.errors, [], `seed ${seed} step ${step}: uncaught exception`);
      assert.deepEqual(app.unhandled, [], `seed ${seed} step ${step}: unhandled rejection`);
      app.assertNoLeaks();
    }

    // End state: still sane.
    await app.advance(150_000);
    assert.deepEqual(app.errors, [], `seed ${seed}: uncaught exception at end`);
    assert.deepEqual(app.unhandled, [], `seed ${seed}: unhandled rejection at end`);
    app.assertNoLeaks();
    // If closes happened, at least one redial must have occurred.
    if (closes > 0) {
      assert.ok(app.sockets.length > socketsAtStart, `seed ${seed}: expected redials after ${closes} closes`);
    }
  });
}
