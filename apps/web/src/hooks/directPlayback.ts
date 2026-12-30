import type {
  FragmentLoaderContext,
  HlsConfig,
  Loader,
  LoaderCallbacks,
  LoaderConfiguration,
} from "hls.js";
import type { AutonomiClient } from "@withautonomi/ant-browser-sdk";

export function directAddress(tags: string[][]) {
  const address = tags.find(([name]) => name === "EXT-X-AUTONOMI")?.[1];
  return address && /^[a-f0-9]{64}$/i.test(address) ? address : undefined;
}

async function connect(signal: AbortSignal) {
  const { AutonomiClient } = await import("@withautonomi/ant-browser-sdk");
  signal.throwIfAborted();
  return AutonomiClient.connect({ network: "mainnet", signal });
}

// One connection per opt-in playback session. A failure switches the rest of
// the session to HTTP so unavailable peers cannot delay every segment.
export function directPlayback(onFallback: () => void, dial = connect) {
  let connection: Promise<AutonomiClient> | undefined;
  const session = new AbortController();
  // Connection setup has one deadline. Each segment then keeps its own
  // remaining budget across hls.js aborts, excluding idle time between reads.
  const limit = 4000;
  const pending = new Set<() => void>();
  const remaining = new Map<string, number>();
  let dialController: AbortController | undefined;
  let dialTimer: ReturnType<typeof setTimeout> | undefined;

  function getClient() {
    if (connection) return connection;
    const controller = new AbortController();
    dialController = controller;
    dialTimer = setTimeout(() => {
      if (pending.size) return failSession();
      // A seek left no consumer. Cancel the stalled dial without disabling
      // direct playback for a future request.
      connection = undefined;
      controller.abort();
    }, limit);
    connection = dial(controller.signal).then((client) => {
      if (controller.signal.aborted) {
        client.close();
        throw new Error("Connection cancelled");
      }
      clearTimeout(dialTimer);
      return client;
    });
    return connection;
  }
  function failSession() {
    if (session.signal.aborted) return;
    close();
    onFallback();
    for (const retry of pending) retry();
  }
  function close() {
    if (session.signal.aborted) return;
    clearTimeout(dialTimer);
    dialController?.abort();
    session.abort();
    void connection?.then(
      (client) => client.close(),
      () => {},
    );
  }

  class SegmentLoader implements Loader<FragmentLoaderContext> {
    private readonly http: Loader<FragmentLoaderContext>;
    private cancel?: (notify: boolean) => void;
    context: FragmentLoaderContext | null = null;
    get stats() {
      return this.http.stats;
    }

    constructor(config: HlsConfig) {
      this.http = new config.loader(config) as Loader<FragmentLoaderContext>;
    }

    load(
      context: FragmentLoaderContext,
      config: LoaderConfiguration,
      callbacks: LoaderCallbacks<FragmentLoaderContext>,
    ) {
      this.context = context;
      const address = directAddress(context.frag.tagList);
      const fallback = () => this.http.load(context, config, callbacks);
      if (!address || session.signal.aborted || context.part || context.rangeEnd) return fallback();

      const controller = new AbortController();
      const { signal } = controller;
      const stats = this.stats;
      const started = performance.now();
      const retry = () => {
        this.cancel?.(false);
        fallback();
      };
      pending.add(retry);
      const budget = remaining.get(address) ?? limit;
      const timer = setTimeout(failSession, budget);
      this.cancel = (notify) => {
        this.cancel = undefined;
        pending.delete(retry);
        clearTimeout(timer);
        if (!session.signal.aborted) {
          remaining.set(address, Math.max(0, budget - (performance.now() - started)));
        }
        controller.abort();
        if (notify) {
          stats.aborted = true;
          callbacks.onAbort?.(stats, context, null);
        }
      };
      void getClient()
        .then(async (client) => {
          if (signal.aborted || session.signal.aborted) throw new Error("Playback ended");
          const { bytes } = await client.download(address, {
            signal,
            maxMemoryBytes: 32 * 1024 * 1024,
          });
          if (!bytes.length) throw new Error("Empty media segment");
          return bytes;
        })
        .then(
          (bytes) => {
            if (!this.cancel) return;
            pending.delete(retry);
            clearTimeout(timer);
            remaining.delete(address);
            this.cancel = undefined;
            const data = bytes.slice().buffer;
            stats.loading.start = started;
            stats.loaded = stats.total = data.byteLength;
            stats.loading.first = stats.loading.end = performance.now();
            callbacks.onProgress?.(stats, context, data, null);
            callbacks.onSuccess({ url: context.url, data }, stats, context, null);
          },
          () => {
            if (this.cancel) failSession();
          },
        );
    }

    abort() {
      if (this.cancel) this.cancel(true);
      else this.http.abort();
    }

    destroy() {
      this.cancel?.(false);
      this.http.destroy();
      this.context = null;
    }
  }
  return { SegmentLoader, close };
}
