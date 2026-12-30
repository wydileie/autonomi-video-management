import Hls, { type FragmentLoaderContext, type LoaderConfiguration } from "hls.js";
import { afterEach, expect, test, vi } from "vitest";
import { directPlayback } from "./directPlayback";

const address = "ab".repeat(32);
function setup() {
  const download = vi.fn().mockResolvedValue({ bytes: new Uint8Array([1, 2, 3]) });
  const client = { download, close: vi.fn() };
  const dial = vi.fn().mockResolvedValue(client);
  const fallback = vi.fn();
  const session = directPlayback(fallback, dial);
  const http = vi.fn();
  class Http extends Hls.DefaultConfig.loader {
    load() {
      // hls.js rejects attempts to reuse a loader with a nonzero start time.
      expect(this.stats.loading.start).toBe(0);
      http();
    }
  }
  function start(value = address) {
    const loader = new session.SegmentLoader({ ...Hls.DefaultConfig, loader: Http });
    const callbacks = {
      onSuccess: vi.fn(),
      onProgress: vi.fn(),
      onError: vi.fn(),
      onAbort: vi.fn(),
      onTimeout: vi.fn(),
    };
    const context = {
      url: "/stream/id/720p/1.ts",
      frag: { tagList: [["EXT-X-AUTONOMI", value]] },
    } as FragmentLoaderContext;
    loader.load(context, {} as LoaderConfiguration, callbacks);
    return { loader, ...callbacks };
  }
  return { client, dial, fallback, http, start, session };
}

afterEach(() => vi.useRealTimers());

test("only valid public addresses connect and reuse the session", async () => {
  const { client, dial, http, start, session } = setup();
  start("invalid");
  expect(http).toHaveBeenCalledOnce();
  expect(dial).not.toHaveBeenCalled();
  const first = start();
  const second = start();
  await vi.waitFor(() => expect(second.onSuccess).toHaveBeenCalledOnce());
  expect(first.onProgress).toHaveBeenCalledOnce();
  expect(new Uint8Array(first.onSuccess.mock.calls[0][0].data)).toEqual(new Uint8Array([1, 2, 3]));
  expect(first.loader.stats.loaded).toBe(3);
  expect(dial).toHaveBeenCalledOnce();
  expect(client.download).toHaveBeenCalledWith(
    address,
    expect.objectContaining({ maxMemoryBytes: 33554432 }),
  );
  session.close();
  await Promise.resolve();
  expect(client.close).toHaveBeenCalledOnce();
});

test("a rejected peer read falls back to HTTP for this and later segments", async () => {
  const { client, fallback, http, start } = setup();
  client.download.mockRejectedValueOnce(new Error("offline"));
  start();
  await vi.waitFor(() => expect(http).toHaveBeenCalledOnce());
  start();
  expect(http).toHaveBeenCalledTimes(2);
  expect(client.download).toHaveBeenCalledOnce();
  expect(fallback).toHaveBeenCalledOnce();
});

test("timeout aborts a stalled read and ignores late data", async () => {
  vi.useFakeTimers();
  const { client, http, start } = setup();
  let resolve!: (bytes: unknown) => void;
  client.download.mockReturnValue(
    new Promise((done) => {
      resolve = done;
    }),
  );
  const request = start();
  await vi.advanceTimersByTimeAsync(4000);
  expect(client.download.mock.calls[0][1].signal.aborted).toBe(true);
  expect(http).toHaveBeenCalledOnce();
  resolve({ bytes: new Uint8Array([1]) });
  await vi.advanceTimersByTimeAsync(1);
  expect(request.onSuccess).not.toHaveBeenCalled();
});

test("seek and teardown cancel pending connections without starting HTTP", async () => {
  vi.useFakeTimers();
  const { client, http, start, session } = setup();
  const request = start();
  request.loader.abort();
  start().loader.destroy();
  session.close();
  await vi.advanceTimersByTimeAsync(5000);
  expect(request.onAbort).toHaveBeenCalledOnce();
  expect(client.download).not.toHaveBeenCalled();
  expect(client.close).toHaveBeenCalledOnce();
  expect(http).not.toHaveBeenCalled();
});

test("opting out during SDK startup cancels the mainnet connection", async () => {
  const { dial, start, session, http } = setup();
  dial.mockImplementationOnce(
    (signal: AbortSignal) =>
      new Promise((_, reject) => {
        signal.addEventListener("abort", () => reject(signal.reason));
      }),
  );
  const request = start();
  const [signal] = dial.mock.calls[0];
  expect(signal.aborted).toBe(false);
  request.loader.destroy();
  session.close();
  expect(signal.aborted).toBe(true);
  await Promise.resolve();
  expect(http).not.toHaveBeenCalled();
});

test.each(["dial", "download"])(
  "a retried stalled %s retains its original deadline",
  async (phase) => {
    vi.useFakeTimers();
    const { dial, client, http, start, fallback } = setup();
    const stalled = new Promise(() => {});
    if (phase === "dial") dial.mockReturnValue(stalled);
    else client.download.mockReturnValue(stalled);
    const first = start();
    await vi.advanceTimersByTimeAsync(3000);
    first.loader.abort();
    const retry = start();
    await vi.advanceTimersByTimeAsync(999);
    expect(http).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(http).toHaveBeenCalledOnce();
    expect(fallback).toHaveBeenCalledOnce();
    expect(dial.mock.calls[0][0].aborted).toBe(true);
    expect(retry.onSuccess).not.toHaveBeenCalled();
  },
);

test("idle time after a seek does not fail a healthy session or shorten a different read", async () => {
  vi.useFakeTimers();
  const { client, start, fallback, session } = setup();
  client.download.mockReturnValueOnce(new Promise(() => {}));
  const first = start();
  await vi.advanceTimersByTimeAsync(3000);
  first.loader.abort();
  await vi.advanceTimersByTimeAsync(5000);
  client.download.mockImplementationOnce(
    () => new Promise((resolve) => setTimeout(() => resolve({ bytes: new Uint8Array([1]) }), 2500)),
  );
  const different = start("cd".repeat(32));
  await vi.advanceTimersByTimeAsync(2500);
  expect(different.onSuccess).toHaveBeenCalledOnce();
  expect(fallback).not.toHaveBeenCalled();
  session.close();
});

test("an abandoned connection can time out silently before a fresh dial", async () => {
  vi.useFakeTimers();
  const { dial, start, fallback, session } = setup();
  dial.mockReturnValueOnce(new Promise(() => {}));
  start().loader.abort();
  await vi.advanceTimersByTimeAsync(5000);
  expect(dial.mock.calls[0][0].aborted).toBe(true);
  const next = start("cd".repeat(32));
  await vi.advanceTimersByTimeAsync(1);
  expect(next.onSuccess).toHaveBeenCalledOnce();
  expect(fallback).not.toHaveBeenCalled();
  session.close();
});
