import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

// skip.ts imports "./engine" without an extension (the repo's build convention). Node's TS
// runtime needs the extension, so a resolve hook appends ".ts" for bare relative specifiers.
registerHooks({
  resolve(specifier, context, nextResolve) {
    try {
      return nextResolve(specifier, context);
    } catch (error) {
      if (specifier.startsWith("./") || specifier.startsWith("../")) {
        return nextResolve(`${specifier}.ts`, context);
      }
      throw error;
    }
  },
});

// Dynamic import so it runs after registerHooks installs the resolve hook above.
// @ts-expect-error Node 26 executes TypeScript files and resolves this extension.
const { getSkipSegments, episodeNumber } = await import("./skip.ts");

type FetchArgs = Parameters<typeof fetch>;

function stubFetch(handler: (url: string) => { ok?: boolean; body: unknown }): string[] {
  const calls: string[] = [];
  globalThis.fetch = ((input: FetchArgs[0]) => {
    const url = String(input);
    calls.push(url);
    const { ok = true, body } = handler(url);
    return Promise.resolve({
      ok,
      json: () => Promise.resolve(body),
    } as Response);
  }) as typeof fetch;
  return calls;
}

test("episodeNumber reads the leading integer and rejects non-numeric labels", () => {
  assert.equal(episodeNumber("01"), 1);
  assert.equal(episodeNumber("Tập 12"), 12);
  assert.equal(episodeNumber("1265_END"), 1265);
  assert.equal(episodeNumber("Full"), null);
});

test("parses a DB hit and drops malformed segments", async () => {
  const calls = stubFetch(() => ({
    body: {
      success: true,
      cached: true,
      segments: [
        { type: "intro", start: 84.1, end: 97.6, source: "aniskip" },
        { type: "outro", start: 1300, end: 1360, source: "aniskip" },
        { type: "bogus", start: 1, end: 2 },
        { type: "recap", start: 50, end: 40 },
        { type: "intro", start: 5 },
      ],
    },
  }));

  const segments = await getSkipSegments({ source: "avs", id: "black-clover-a6073", ep: 3 });

  assert.deepEqual(segments, [
    { type: "intro", start: 84.1, end: 97.6 },
    { type: "outro", start: 1300, end: 1360 },
  ]);
  assert.equal(calls.length, 1);
  assert.match(calls[0], /\/api\/skip\?/);
  assert.match(calls[0], /source=avs/);
  assert.match(calls[0], /id=black-clover-a6073/);
  assert.match(calls[0], /ep=3/);
});

test("falls back to the detector when the DB is empty for a multi-episode title", async () => {
  const calls = stubFetch((url) => {
    if (url.includes("/api/skip/detect")) {
      return { body: { success: true, segments: [{ type: "intro", start: 2, end: 90, source: "fingerprint" }] } };
    }
    return { body: { success: true, segments: [] } };
  });

  const segments = await getSkipSegments({
    source: "kk",
    id: "my-drama",
    ep: 1,
    season: 2,
    multiEpisode: true,
    cur: "https://cdn/ep1.m3u8",
    adj: "https://cdn/ep2.m3u8",
    kind: "hls",
  });

  assert.deepEqual(segments, [{ type: "intro", start: 2, end: 90 }]);
  assert.equal(calls.length, 2);
  assert.match(calls[1], /\/api\/skip\/detect\?/);
  assert.match(calls[1], /kind=hls/);
  assert.match(calls[1], /season=2/);
});

test("does not call the detector when the title is not multi-episode", async () => {
  const calls = stubFetch(() => ({ body: { success: true, segments: [] } }));

  const segments = await getSkipSegments({
    source: "kk",
    id: "a-movie",
    ep: 1,
    multiEpisode: false,
    cur: "https://cdn/ep1.m3u8",
    adj: "https://cdn/ep2.m3u8",
    kind: "hls",
  });

  assert.deepEqual(segments, []);
  assert.equal(calls.length, 1);
});

test("swallows network errors and resolves to an empty list", async () => {
  globalThis.fetch = (() => Promise.reject(new Error("offline"))) as typeof fetch;

  const segments = await getSkipSegments({ source: "avs", id: "x", ep: 1 });

  assert.deepEqual(segments, []);
});

test("treats a non-ok response as no segments", async () => {
  stubFetch(() => ({ ok: false, body: {} }));

  const segments = await getSkipSegments({ source: "avs", id: "x", ep: 1 });

  assert.deepEqual(segments, []);
});
