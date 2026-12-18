/**
 * The watch (spec 6.11): graph.version against the shared cases, every row of the events table, the two-looks rule,
 * notices, check, close, abort, the watch's own errors and the callback form. Driven by `check ()` and a fake notices
 * adapter over a memory source; one test uses fake timers for the clock. No test sleeps.
 */

import { readFileSync } from "node:fs";

import { afterEach, describe, expect, it, vi } from "vitest";

import { include } from "../include.js";
import type { ChangeNotices, DocumentSource, NoticeKind, NoticeTargets, Notify } from "../index.js";
import { BadTextError, MisuseError, memorySource, memoryWriter, text } from "../index.js";
import { NoticeKind as Notice } from "../gen/api/kinds.js";
import type * as answers from "./answers.js";
import { readAnswer, resolveAnswer, versionOf, type Answer } from "./answers.js";

// versionOf counted (it still hashes), so a test can see when a graph's version is computed.
vi.mock("./answers.js", async (importOriginal) => {
  const actual = await importOriginal<typeof answers>();
  return { ...actual, versionOf: vi.fn(actual.versionOf) };
});
import type { DocumentGraph as GraphClass } from "./graph.js";
import { type DocumentGraph, type Watch, type WatchEvent, WatchEventKind, knobly } from "./index.js";

// --- the shared version cases (conformance/watch/version.json) ----------------------------------------------------

interface FixtureAnswer {
  readonly ask: "resolve" | "read";
  readonly spec?: string;
  readonly "parent path"?: string;
  readonly paths?: readonly string[] | null;
  readonly path?: string;
  readonly text?: string | null;
}

interface Fixture {
  readonly loads: readonly {
    readonly name: string;
    readonly files: Readonly<Record<string, string>>;
    readonly root: string;
    readonly extensions: readonly string[];
    readonly answers: readonly FixtureAnswer[];
    readonly version: string;
  }[];
  readonly answers: readonly { readonly name: string; readonly answers: readonly FixtureAnswer[]; readonly version: string }[];
}

const FIXTURE = JSON.parse(readFileSync(new URL("../../../conformance/watch/version.json", import.meta.url), "utf8")) as Fixture;

function answerOf(a: FixtureAnswer): Answer {
  if (a.ask === "resolve") {
    const outcome = a.paths === null || a.paths === undefined ? { ok: false as const, error: new Error("failed") } : { ok: true as const, value: a.paths };
    return resolveAnswer(a.spec ?? "", a["parent path"] ?? "", outcome);
  }
  const outcome = a.text === null || a.text === undefined ? { ok: false as const, error: new Error("failed") } : { ok: true as const, value: a.text };
  return readAnswer(a.path ?? "", outcome);
}

describe("graph.version (spec 6.11; conformance/watch/version.json)", () => {
  it.each(FIXTURE.loads.map((c) => [c.name, c] as const))("%s: a load records its answers in order, and the version", async (_, c) => {
    const extensions = c.extensions.map((name) => {
      if (name !== "include") throw new Error(`unknown extension ${name}`);
      return include();
    });
    const graph = await knobly({ source: memorySource({ ...c.files }), extensions }).load(c.root);
    expect((graph as GraphClass).answers).toEqual(c.answers.map(answerOf));
    expect(graph.version).toBe(c.version);
  });

  it.each(FIXTURE.answers.map((c) => [c.name, c] as const))("%s: the answers give the version", (_, c) => {
    expect(versionOf(c.answers.map(answerOf))).toBe(c.version);
  });

  it("is the same for the same answers and differs when an answer does", async () => {
    const files: Record<string, string> = { "main.conf": "x 1;\n" };
    const processor = knobly({ source: memorySource(files) });
    const first = await processor.load("main.conf");
    expect((await processor.load("main.conf")).version).toBe(first.version);
    files["main.conf"] = "x 2;\n";
    expect((await processor.load("main.conf")).version).not.toBe(first.version);
  });

  it("is computed when first read, once, and a first read after edits, read and save gives the load's", async () => {
    const files: Record<string, string> = { "main.conf": "x 1;\n" };
    const expected = (await knobly({ source: memorySource({ ...files }) }).load("main.conf")).version;
    vi.mocked(versionOf).mockClear();
    const graph = await knobly({ source: memorySource(files) }).load("main.conf");
    expect(versionOf).not.toHaveBeenCalled(); // a plain load hashes nothing
    graph.root.replaceWithText(text("x 2;\n"));
    await graph.read();
    await graph.save(memoryWriter(files));
    expect(graph.version).toBe(expected);
    expect(graph.version).toBe(expected);
    expect(versionOf).toHaveBeenCalledTimes(1);
  });

  it("is fixed at load: edits, read and save leave it alone", async () => {
    const files: Record<string, string> = { "main.conf": "x 1;\n" };
    const graph = await knobly({ source: memorySource(files) }).load("main.conf");
    const version = graph.version;
    graph.root.replaceWithText(text("x 2;\n"));
    await graph.read();
    await graph.save(memoryWriter(files));
    expect(files["main.conf"]).toBe("x 2;\n");
    expect(graph.version).toBe(version);
  });
});

// --- the watch ---------------------------------------------------------------------------------------------------------

/** Let every promise already settled run its continuations (memory sources answer at once): no clock time passes. */
async function settle(): Promise<void> {
  for (let i = 0; i < 3; i++) await new Promise((resolve) => setImmediate(resolve));
}

/** A change notices adapter the test drives: each start is recorded, with whether the one before was closed then. */
class FakeNotices implements ChangeNotices {
  readonly starts: { targets: NoticeTargets; notify: Notify; closed: boolean; previousClosedAtStart: boolean | undefined }[] = [];
  failing = false;

  start(targets: NoticeTargets, notify: Notify): { close(): void } {
    if (this.failing) throw new Error("no notices here");
    const entry = { targets, notify, closed: false, previousClosedAtStart: this.starts.at(-1)?.closed };
    this.starts.push(entry);
    return {
      close: () => {
        entry.closed = true;
      },
    };
  }

  /** Notify through the newest start. */
  notify(kind: NoticeKind): void {
    const last = this.starts.at(-1);
    if (last === undefined) throw new Error("no notices started");
    last.notify(kind);
  }
}

/** A memory source that counts its calls and can hold every call until released. */
class GatedSource implements DocumentSource {
  calls = 0;
  private gate: Promise<void> | undefined;
  private open: (() => void) | undefined;

  constructor(private readonly inner: DocumentSource) {}

  hold(): void {
    this.gate = new Promise((resolve) => (this.open = resolve));
  }

  release(): void {
    this.open?.();
    this.gate = undefined;
  }

  async resolve(spec: string, context: { readonly parentPath: string }): Promise<readonly string[]> {
    this.calls++;
    await this.gate;
    return this.inner.resolve(spec, context);
  }

  async read(path: string): Promise<string> {
    this.calls++;
    await this.gate;
    return this.inner.read(path);
  }
}

const watches: Watch[] = [];
afterEach(() => {
  for (const watch of watches.splice(0)) watch.close();
  vi.useRealTimers();
});

interface Watched {
  readonly watch: Watch;
  readonly events: AsyncIterator<WatchEvent>;
  readonly notices: FakeNotices;
}

function watchOf(files: Record<string, string>, options: { checkSeconds?: number; notices?: ChangeNotices; source?: DocumentSource } = {}): Watched {
  const notices = new FakeNotices();
  const source = options.source ?? memorySource(files);
  const watch = knobly({ source, extensions: [include()] }).watch("main.conf", {
    checkSeconds: options.checkSeconds ?? 3600,
    notices: options.notices ?? notices,
  });
  watches.push(watch);
  return { watch, events: watch[Symbol.asyncIterator](), notices };
}

async function next(events: AsyncIterator<WatchEvent>): Promise<WatchEvent> {
  const step = await events.next();
  if (step.done === true) throw new Error("the watch ended");
  return step.value;
}

/** A step started now, and whether it has settled yet. */
function pending(events: AsyncIterator<WatchEvent>): { readonly step: Promise<IteratorResult<WatchEvent>>; settled: () => boolean } {
  let done = false;
  const step = events.next();
  void step.then(
    () => (done = true),
    () => (done = true),
  );
  return { step, settled: () => done };
}

function loaded(event: WatchEvent): DocumentGraph {
  if (event.kind !== WatchEventKind.Loaded) throw new Error(`expected loaded, got ${event.kind}`);
  return event.graph;
}

describe("the events table (spec 6.11)", () => {
  it("watch starts: loaded, the first load", async () => {
    const { events } = watchOf({ "main.conf": "x 1;\n" });
    const graph = loaded(await next(events));
    expect(graph.root.text).toBe("x 1;\n");
  });

  it("watch starts on a root it cannot read: unreadable, whose error names the root", async () => {
    const { events } = watchOf({});
    const event = await next(events);
    expect(event.kind).toBe(WatchEventKind.Unreadable);
    if (event.kind === WatchEventKind.Unreadable) expect(event.error.paths).toEqual(["main.conf"]);
  });

  it("a file saved with new text: loaded with a new version", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { watch, events } = watchOf(files);
    const v1 = loaded(await next(events)).version;
    files["main.conf"] = "x 2;\n";
    watch.check();
    const graph = loaded(await next(events));
    expect(graph.root.text).toBe("x 2;\n");
    expect(graph.version).not.toBe(v1);
  });

  it("a file saved with the same text, or touched: no event", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { watch, events } = watchOf(files);
    await next(events);
    const step = pending(events);
    files["main.conf"] = "x 1;\n";
    watch.check();
    await settle();
    expect(step.settled()).toBe(false);
    watch.close();
    expect(await step.step).toEqual({ done: true, value: undefined });
  });

  it("an include or a glob starts matching a new file, or stops: loaded each time", async () => {
    const files: Record<string, string> = { "main.conf": '@include "parts/*.conf";\n' };
    const { watch, events } = watchOf(files);
    const v1 = loaded(await next(events)).version;
    files["parts/a.conf"] = "a;\n";
    watch.check();
    const v2 = loaded(await next(events));
    expect([...v2.documents.keys()]).toEqual(["main.conf", "parts/a.conf"]);
    delete files["parts/a.conf"];
    watch.check();
    const v3 = loaded(await next(events));
    expect([...v3.documents.keys()]).toEqual(["main.conf"]);
    expect(v3.version).toBe(v1);
  });

  it("the root deleted, then put back as it was: unreadable, then loaded with the version from before", async () => {
    const files: Record<string, string> = { "main.conf": "x 1;\n" };
    const { watch, events } = watchOf(files);
    const v1 = loaded(await next(events)).version;
    delete files["main.conf"];
    watch.check();
    expect((await next(events)).kind).toBe(WatchEventKind.Unreadable);
    files["main.conf"] = "x 1;\n";
    watch.check();
    expect(loaded(await next(events)).version).toBe(v1);
  });

  it("the root unreadable for a long time: one unreadable, not one per look", async () => {
    const { watch, events } = watchOf({});
    expect((await next(events)).kind).toBe(WatchEventKind.Unreadable);
    const step = pending(events);
    for (let i = 0; i < 5; i++) {
      watch.check();
      await settle();
    }
    expect(step.settled()).toBe(false);
  });

  it("a root that stays unreadable for a new reason: still one unreadable, then loaded when it reads", async () => {
    const files: Record<string, string> = { "a.conf": "a;\n", "b.conf": "b;\n" };
    const watch = knobly({ source: memorySource(files) }).watch("*.conf", { checkSeconds: 3600 });
    watches.push(watch);
    const events = watch[Symbol.asyncIterator]();
    expect((await next(events)).kind).toBe(WatchEventKind.Unreadable); // the root names two files
    const step = pending(events);
    await settle();
    files["c.conf"] = "c;\n"; // three now: the answers differ, the load is still unreadable
    watch.check();
    await settle();
    expect(step.settled()).toBe(false);
    delete files["b.conf"];
    delete files["c.conf"];
    watch.check();
    expect(loaded((await step.step).value as WatchEvent).root.text).toBe("a;\n");
  });

  it("a change undone between the look and the load: no event", async () => {
    const files = { "main.conf": "x 1;\n" };
    const inner = memorySource(files);
    const script: string[] = [];
    const source: DocumentSource = { resolve: (spec, context) => inner.resolve(spec, context), read: () => Promise.resolve(script.shift() ?? files["main.conf"]) };
    const { watch, events } = watchOf(files, { source });
    await next(events);
    const step = pending(events);
    await settle();
    script.push("x 2;\n"); // the look reads the save; by the load it is undone
    watch.check();
    await settle();
    expect(step.settled()).toBe(false);
  });

  it("a file saved with a syntax error: loaded, the error in the graph's diagnostics", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { watch, events } = watchOf(files);
    await next(events);
    files["main.conf"] = "x 1\n";
    watch.check();
    expect(loaded(await next(events)).diagnostics.length).toBeGreaterThan(0);
  });

  it("the program busy while three saves land: one loaded, for the files as they are when it asks", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { notices, events } = watchOf(files);
    await next(events);
    for (const n of [2, 3, 4]) {
      files["main.conf"] = `x ${String(n)};\n`;
      notices.notify(Notice.Finished);
    }
    await settle();
    expect(loaded(await next(events)).root.text).toBe("x 4;\n");
    const step = pending(events);
    await settle();
    expect(step.settled()).toBe(false);
  });
});

describe("when the watch loads (spec 6.11)", () => {
  it("a changed notice loads only when two looks in a row agree", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { notices, events } = watchOf(files);
    await next(events);
    const step = pending(events);
    await settle(); // the look on entering the step, before the change
    files["main.conf"] = "x 2;\n";
    notices.notify(Notice.Changed);
    await settle();
    expect(step.settled()).toBe(false); // one look saw the change; it waits for a second to agree
    notices.notify(Notice.Changed);
    expect(loaded((await step.step).value as WatchEvent).root.text).toBe("x 2;\n");
  });

  it("a save caught half done is not handed over when the next look differs", async () => {
    const files = { "main.conf": "x 1;\ny 1;\n" };
    const { notices, events } = watchOf(files);
    await next(events);
    const step = pending(events);
    await settle(); // the look on entering the step, before the save
    files["main.conf"] = ""; // emptied before it is written
    notices.notify(Notice.Changed);
    await settle();
    files["main.conf"] = "x 2;\ny 2;\n";
    notices.notify(Notice.Changed);
    await settle();
    expect(step.settled()).toBe(false);
    notices.notify(Notice.Changed);
    expect(loaded((await step.step).value as WatchEvent).root.text).toBe("x 2;\ny 2;\n");
  });

  it("a finished notice loads at once", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { notices, events } = watchOf(files);
    await next(events);
    files["main.conf"] = "x 2;\n";
    notices.notify(Notice.Finished);
    expect(loaded(await next(events)).root.text).toBe("x 2;\n");
  });

  it("check () loads at once", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { watch, events } = watchOf(files);
    await next(events);
    files["main.conf"] = "x 2;\n";
    watch.check();
    expect(loaded(await next(events)).root.text).toBe("x 2;\n");
  });

  it("the clock: every check seconds a look, and two that agree load", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const files = { "main.conf": "x 1;\n" };
    const { events } = watchOf(files, { checkSeconds: 0.5 });
    await next(events);
    const step = pending(events);
    await vi.advanceTimersByTimeAsync(0);
    files["main.conf"] = "x 2;\n";
    await vi.advanceTimersByTimeAsync(500); // the first look that sees the change
    expect(step.settled()).toBe(false);
    await vi.advanceTimersByTimeAsync(500); // the second agrees
    expect(loaded((await step.step).value as WatchEvent).root.text).toBe("x 2;\n");
  });

  it("a check seconds longer than a timer can wait (2^31-1 ms) still waits that long, and check () ends the wait", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const files = { "main.conf": "x 1;\n" };
    const { watch, events } = watchOf(files, { checkSeconds: 1e7 }); // 10^10 ms: Node's own timer would fire at once
    await next(events);
    files["main.conf"] = "x 2;\n";
    const step = pending(events);
    await vi.advanceTimersByTimeAsync(2 ** 31); // one timer's longest wait and more: re-armed, not yet due
    expect(step.settled()).toBe(false);
    watch.check();
    expect(loaded((await step.step).value as WatchEvent).root.text).toBe("x 2;\n");
  });

  it("reads nothing until the first event is asked for", async () => {
    const source = new GatedSource(memorySource({ "main.conf": "x 1;\n" }));
    const { events } = watchOf({}, { source });
    await settle();
    expect(source.calls).toBe(0);
    await next(events);
    expect(source.calls).toBe(2); // resolve and read the root
  });
});

describe("notices (spec 4.4, 6.11)", () => {
  it("start with what the last load asked, after each load, the new before the old is closed", async () => {
    const files: Record<string, string> = { "main.conf": '@include "a.conf";\n@include "parts/*.conf";\n', "a.conf": "a;\n" };
    const { watch, notices, events } = watchOf(files);
    await next(events);
    expect(notices.starts).toHaveLength(1);
    expect(notices.starts[0]?.targets).toEqual({
      reads: ["main.conf", "a.conf"],
      specs: [
        { spec: "main.conf", parentPath: "" },
        { spec: "a.conf", parentPath: "main.conf" },
        { spec: "parts/*.conf", parentPath: "main.conf" },
      ],
    });
    files["a.conf"] = "a 2;\n";
    watch.check();
    await next(events);
    expect(notices.starts).toHaveLength(2);
    expect(notices.starts[1]?.previousClosedAtStart).toBe(false);
    expect(notices.starts[0]?.closed).toBe(true);
    watch.close();
    expect(notices.starts[1]?.closed).toBe(true);
  });

  it("a notify from closed notices is ignored", async () => {
    const files = { "main.conf": "x 1;\n" };
    const { watch, notices, events } = watchOf(files);
    await next(events);
    files["main.conf"] = "x 2;\n";
    watch.check();
    await next(events);
    const step = pending(events);
    files["main.conf"] = "x 3;\n";
    notices.starts[0]?.notify(Notice.Finished);
    await settle();
    expect(step.settled()).toBe(false);
  });

  it("notices that fail to start leave the watch looking", async () => {
    const files = { "main.conf": "x 1;\n" };
    const failing = new FakeNotices();
    failing.failing = true;
    const { watch, events } = watchOf(files, { notices: failing });
    await next(events);
    files["main.conf"] = "x 2;\n";
    watch.check();
    expect(loaded(await next(events)).root.text).toBe("x 2;\n");
  });
});

describe("closing and aborting (spec 6.11)", () => {
  it("close ends a step waiting for the next event at once; later steps end too", async () => {
    const { watch, events } = watchOf({ "main.conf": "x 1;\n" });
    await next(events);
    const step = pending(events);
    await settle();
    watch.close();
    watch.close();
    expect(await step.step).toEqual({ done: true, value: undefined });
    expect(await events.next()).toEqual({ done: true, value: undefined });
  });

  it("a load in progress at close finishes and sends nothing", async () => {
    const files = { "main.conf": "x 1;\n" };
    const source = new GatedSource(memorySource(files));
    const { watch, events } = watchOf(files, { source });
    await next(events);
    files["main.conf"] = "x 2;\n";
    source.hold();
    watch.check();
    const step = pending(events);
    await settle();
    watch.close();
    source.release();
    expect(await step.step).toEqual({ done: true, value: undefined });
  });

  it("break in a for await closes the watch and its notices", async () => {
    const { watch, notices } = watchOf({ "main.conf": "x 1;\n" });
    for await (const event of watch) {
      expect(event.kind).toBe(WatchEventKind.Loaded);
      break;
    }
    expect(notices.starts[0]?.closed).toBe(true);
    expect(await watch[Symbol.asyncIterator]().next()).toEqual({ done: true, value: undefined });
  });

  it("an already aborted signal rejects the first step with the abort error", async () => {
    const controller = new AbortController();
    controller.abort();
    const watch = knobly({ source: memorySource({ "main.conf": "x;\n" }) }).watch("main.conf", { signal: controller.signal });
    await expect(watch[Symbol.asyncIterator]().next()).rejects.toMatchObject({ name: "AbortError" });
  });

  it("aborting while a step waits rejects it with the abort error", async () => {
    const controller = new AbortController();
    const watch = knobly({ source: memorySource({ "main.conf": "x;\n" }) }).watch("main.conf", { signal: controller.signal, checkSeconds: 3600 });
    watches.push(watch);
    const events = watch[Symbol.asyncIterator]();
    await next(events);
    const step = events.next();
    await settle();
    controller.abort();
    await expect(step).rejects.toMatchObject({ name: "AbortError" });
  });
});

describe("the watch's own errors and overrides (spec 6.11)", () => {
  const processor = knobly({ source: memorySource({ "main.conf": "x $p;\n" }) });

  it.each([0, -1, Number.NaN, Number.POSITIVE_INFINITY, "1"])("refuses check seconds %j with a misuse error", (checkSeconds) => {
    expect(() => processor.watch("main.conf", { checkSeconds: checkSeconds as number })).toThrow(MisuseError);
  });

  it("raises at once what load raises for the overrides", () => {
    expect(() => processor.watch("main.conf", { overrides: { "a-b": text("1") } })).toThrow(MisuseError);
    expect(() => processor.watch("main.conf", { overrides: { p: 1 as unknown as ReturnType<typeof text> } })).toThrow(TypeError);
    expect(() => processor.watch("main.conf", { overrides: { p: text("1;") } })).toThrow(BadTextError);
    expect(() => processor.watch(1 as unknown as string)).toThrow(TypeError);
  });

  it("keeps its own copy of the overrides: a later change to the program's object is not carried", async () => {
    const files = { "main.conf": "x $p;\n" };
    const overrides: Record<string, ReturnType<typeof text>> = { p: text("1") };
    const watch = knobly({ source: memorySource(files) }).watch("main.conf", { overrides, checkSeconds: 3600 });
    watches.push(watch);
    const events = watch[Symbol.asyncIterator]();
    expect(loaded(await next(events)).overrides.get("p")).toBe("1");
    overrides.p = text("2");
    files["main.conf"] = "x $p;\ny;\n";
    watch.check();
    expect(loaded(await next(events)).overrides.get("p")).toBe("1");
  });

  it("loads with its own overrides every time; a set override on a handed graph is not carried", async () => {
    const files = { "main.conf": "x $p;\n" };
    const watch = knobly({ source: memorySource(files) }).watch("main.conf", { overrides: { p: text("1") }, checkSeconds: 3600 });
    watches.push(watch);
    const events = watch[Symbol.asyncIterator]();
    const first = loaded(await next(events));
    expect(first.overrides.get("p")).toBe("1");
    first.setOverride("p", text("2"));
    files["main.conf"] = "x $p;\ny;\n";
    watch.check();
    expect(loaded(await next(events)).overrides.get("p")).toBe("1");
  });
});

describe("watch each: the callback form (spec 6.11)", () => {
  it("calls the listener with each event, awaiting it before the next look", async () => {
    const files = { "main.conf": "x 1;\n" };
    const source = new GatedSource(memorySource(files));
    const seen: string[] = [];
    let finish: (() => void) | undefined;
    const watcher = knobly({ source }).watchEach(
      "main.conf",
      async (event) => {
        seen.push(loaded(event).root.text);
        await new Promise<void>((resolve) => (finish = resolve));
      },
      { checkSeconds: 3600 },
    );
    await settle();
    expect(seen).toEqual(["x 1;\n"]);
    const calls = source.calls;
    files["main.conf"] = "x 2;\n";
    watcher.check();
    await settle();
    expect(source.calls).toBe(calls); // no look while the listener runs
    finish?.();
    await settle();
    expect(seen).toEqual(["x 1;\n", "x 2;\n"]);
    watcher.close();
    finish?.();
    await expect(watcher.done).resolves.toBeUndefined();
  });

  it("a listener that raises ends the watcher, and done rejects with its error", async () => {
    const boom = new Error("boom");
    const notices = new FakeNotices();
    const watcher = knobly({ source: memorySource({ "main.conf": "x;\n" }) }).watchEach(
      "main.conf",
      () => {
        throw boom;
      },
      { checkSeconds: 3600, notices },
    );
    await expect(watcher.done).rejects.toBe(boom);
    expect(notices.starts[0]?.closed).toBe(true);
  });

  it("a listener's error that nobody awaits is no unhandled rejection; an awaiting program still sees it", async () => {
    const boom = new Error("unawaited");
    const unhandled: unknown[] = [];
    const record = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on("unhandledRejection", record);
    try {
      const watcher = knobly({ source: memorySource({ "main.conf": "x;\n" }) }).watchEach(
        "main.conf",
        () => {
          throw boom;
        },
        { checkSeconds: 3600 },
      );
      await settle();
      await new Promise((resolve) => setTimeout(resolve, 0)); // past Node's unhandled-rejection check
      expect(unhandled).not.toContain(boom);
      await expect(watcher.done).rejects.toBe(boom);
    } finally {
      process.off("unhandledRejection", record);
    }
  });

  it("close from inside the listener ends the watcher after the listener returns", async () => {
    const files = { "main.conf": "x 1;\n" };
    let calls = 0;
    const watcher = knobly({ source: memorySource(files) }).watchEach(
      "main.conf",
      () => {
        calls++;
        watcher.close();
      },
      { checkSeconds: 3600 },
    );
    await expect(watcher.done).resolves.toBeUndefined();
    files["main.conf"] = "x 2;\n";
    watcher.check();
    await settle();
    expect(calls).toBe(1);
  });

  it("raises at once what watch raises", () => {
    expect(() => knobly({ source: memorySource({}) }).watchEach("main.conf", () => undefined, { checkSeconds: 0 })).toThrow(MisuseError);
  });
});
