// Simulation runs (src/lib/simulation.svelte.ts) with the app's real worker script and engine. The workers are stand-ins
// that run on the test's own thread, each script with a scope of its own. A run's first worker builds the strategy table;
// the others wait for it.
import { beforeEach, describe, expect, test, vi } from "vitest";
import type { WorkerReply, WorkerRequest } from "../src/lib/engine/sim-worker";
import { NUM_BINS } from "../src/lib/engine/wasm";
import type { SimLabels, SimRequest } from "../src/lib/simulation.svelte";
import { freshApp } from "./engine";

const CHUNK = 500_000;
const LABELS: SimLabels = { key: "k", rulesText: "", countText: "", strategyText: "", metric: "TrueCount" };

/** Every worker started in this test, in order. */
let workers: TestWorker[] = [];
/** The scripts load one after the other, because each takes the global `self` of that moment for its own. */
let loading: Promise<void> = Promise.resolve();

class TestWorker {
  onmessage: ((e: { data: WorkerReply }) => void) | null = null;
  onerror: ((e: { message: string; preventDefault(): void }) => void) | null = null;
  onmessageerror: (() => void) | null = null;
  readonly requests: WorkerRequest[] = [];
  private ended = false;
  private readonly loaded: Promise<void>;
  private readonly scope = {
    onmessage: null as ((e: { data: WorkerRequest }) => void) | null,
    postMessage: (data: WorkerReply) => {
      setTimeout(() => {
        if (!this.ended) this.onmessage?.({ data });
      });
    },
  };

  constructor() {
    workers.push(this);
    this.loaded = loading = loading.then(async () => {
      const page = globalThis.self;
      vi.resetModules();
      vi.stubGlobal("self", this.scope);
      await import("../src/lib/engine/sim-worker");
      vi.stubGlobal("self", page);
    });
  }

  postMessage(data: WorkerRequest): void {
    this.requests.push(data);
    void this.loaded.then(() => {
      if (!this.ended) this.scope.onmessage?.({ data });
    });
  }

  terminate(): void {
    this.ended = true;
  }

  /** The strategy tables this worker was set up with, one per run: null when it had to build it. */
  get tables(): (string | null)[] {
    return this.requests.flatMap((m) => (m.type === "prepare" ? [(m.request as { table: string | null }).table] : []));
  }

  get chunks(): number {
    return this.requests.filter((m) => m.type === "run").length;
  }
}

/** The simulation of a freshly started app, and a request for 6 decks, Hi-Lo with the Illustrious 18, three threads. */
async function setup() {
  const { app } = await freshApp();
  const { engine } = await import("../src/lib/engine/engine");
  const { simulation } = await import("../src/lib/simulation.svelte");
  const { rules, count, strategy: config } = JSON.parse(
    JSON.stringify({ rules: app.rules, count: app.count, strategy: app.strategy }),
  );
  const request: SimRequest = { rules, count, config, spots: 2, rounds: 6 * CHUNK, threads: 3 };
  return { simulation, engine, request };
}

beforeEach(() => {
  workers = [];
  vi.stubGlobal("Worker", TestWorker);
});

describe("a run", () => {
  test("the first worker builds the strategy table and the others play by it", async () => {
    const { simulation, engine, request } = await setup();
    const data = await simulation.run(request, LABELS);
    expect(simulation.error).toBeNull();
    expect(data?.rounds).toBe(6 * CHUNK);
    expect(data?.n.reduce((a, b) => a + b, 0)).toBe(6 * CHUNK);
    expect(data?.basicEv).toBeCloseTo(engine.houseEdge(request.rules), 12);

    expect(workers).toHaveLength(3);
    const table = workers[1].tables[0];
    // A digit for each of the 540 cells and one for insurance, at every count.
    expect(table).toHaveLength(NUM_BINS * 541);
    expect(workers.map((w) => w.tables)).toEqual([[null], [table], [table]]);
    for (const w of workers) expect(w.chunks).toBeGreaterThan(0);
  });

  test("other settings get a new table", async () => {
    const { simulation, request } = await setup();
    await simulation.run(request, LABELS);
    await simulation.run({ ...request, config: { ...request.config, mode: "BasicOnly" } }, LABELS);
    expect(workers).toHaveLength(3);
    expect(workers[0].tables).toEqual([null, null]);
    const [indices, basic] = workers[1].tables;
    expect(basic).toHaveLength(NUM_BINS * 541);
    expect(basic).not.toBe(indices);
    expect(workers[2].tables).toEqual([indices, basic]);
  });

  test("of a single chunk needs only the first worker", async () => {
    const { simulation, request } = await setup();
    const data = await simulation.run({ ...request, rounds: 1000 }, LABELS);
    expect(data?.rounds).toBe(1000);
    expect(workers.map((w) => w.tables)).toEqual([[null], [], []]);
  });
});

describe("while the table is being built", () => {
  test("Stop ends the run, and the next one works", async () => {
    const { simulation, request } = await setup();
    const run = simulation.run(request, LABELS);
    simulation.stop();
    expect(await run).toBeNull();
    expect(simulation.running).toBe(false);
    expect(simulation.error).toBeNull();
    expect(workers.map((w) => w.tables)).toEqual([[null], [], []]);

    const data = await simulation.run(request, LABELS);
    expect(data?.rounds).toBe(6 * CHUNK);
    expect(workers).toHaveLength(3);
  });

  test("an error of the first worker ends the run with its message", async () => {
    const { simulation, request } = await setup();
    expect(await simulation.run({ ...request, spots: 9 }, LABELS)).toBeNull();
    expect(simulation.error).toMatch(/spots/);
    expect(simulation.running).toBe(false);
    expect(workers.map((w) => w.tables)).toEqual([[null], [], []]);

    const data = await simulation.run(request, LABELS);
    expect(simulation.error).toBeNull();
    expect(data?.rounds).toBe(6 * CHUNK);
    // The first worker was replaced.
    expect(workers).toHaveLength(4);
  });

  test("a worker that dies while it waits ends the run", async () => {
    const { simulation, request } = await setup();
    const run = simulation.run(request, LABELS);
    workers[2].onerror?.({ message: "out of memory", preventDefault() {} });
    expect(await run).toBeNull();
    expect(simulation.error).toBe("A simulation worker stopped: out of memory");
    expect(workers[1].tables).toEqual([]);

    const data = await simulation.run(request, LABELS);
    expect(data?.rounds).toBe(6 * CHUNK);
    expect(workers).toHaveLength(4);
  });
});
