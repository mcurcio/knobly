/**
 * fileNotices on real files (spec 6.11): an in-place write, a save by rename, and a new glob match each notify; and a
 * watch over fileSource with fileNotices hands over a save. Each test waits for the notice itself, not a clock.
 */

import { mkdir, mkdtemp, rename, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { fileNotices, fileSource } from "./node.js";
import { NoticeKind, type NoticeTargets } from "./index.js";
import { type WatchEvent, WatchEventKind, knobly } from "./written/index.js";

describe("fileNotices (knobly/node)", () => {
  let dir = "";
  let main = "";

  beforeAll(async () => {
    dir = await mkdtemp(join(tmpdir(), "knobly-notices-"));
    main = join(dir, "main.conf");
    await mkdir(join(dir, "parts"));
    await writeFile(main, "x 1;\n");
  });

  afterAll(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  /** Start notices for `targets`, run `change`, and resolve with the first notice's kind. */
  async function firstNotice(targets: NoticeTargets, change: () => Promise<void>): Promise<NoticeKind> {
    let handle: { close(): void } | undefined;
    const notified = new Promise<NoticeKind>((resolve) => {
      handle = fileNotices().start(targets, resolve);
    });
    try {
      await change();
      return await notified;
    } finally {
      handle?.close();
    }
  }

  it("notifies for a file written in place", async () => {
    const kind = await firstNotice({ reads: [main], specs: [{ spec: main, parentPath: "" }] }, () => writeFile(main, "x 2;\n"));
    expect(kind).toBe(NoticeKind.Changed);
  });

  it("notifies for a save by rename into place", async () => {
    const staged = join(dir, "main.conf.tmp");
    const kind = await firstNotice({ reads: [main], specs: [] }, async () => {
      await writeFile(staged, "x 3;\n");
      await rename(staged, main);
    });
    expect(kind).toBe(NoticeKind.Changed);
  });

  it("notifies for a new file a glob matches", async () => {
    const kind = await firstNotice({ reads: [], specs: [{ spec: "parts/*.conf", parentPath: main }] }, () =>
      writeFile(join(dir, "parts", "new.conf"), "n;\n"),
    );
    expect(kind).toBe(NoticeKind.Changed);
  });

  it("starts quietly for a directory that does not exist", () => {
    const handle = fileNotices().start({ reads: [join(dir, "missing", "a.conf")], specs: [] }, () => undefined);
    handle.close();
  });

  it("drives a watch over the file source: a save is handed over", async () => {
    await writeFile(main, "x 1;\n");
    const watch = knobly({ source: fileSource() }).watch(main, { notices: fileNotices(), checkSeconds: 0.05 });
    try {
      const events = watch[Symbol.asyncIterator]();
      const next = async (): Promise<WatchEvent> => {
        const step = await events.next();
        if (step.done === true) throw new Error("the watch ended");
        return step.value;
      };
      expect((await next()).kind).toBe(WatchEventKind.Loaded);
      await writeFile(main, "x 9;\n");
      const second = await next();
      expect(second.kind === WatchEventKind.Loaded ? second.graph.root.text : undefined).toBe("x 9;\n");
    } finally {
      watch.close();
    }
  });
});
