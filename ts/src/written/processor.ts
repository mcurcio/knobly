/**
 * The processor (spec 6.2): the factory of the low level. It is made once with its document source and extensions,
 * as `postcss([plugins])` is, and `load` and `watch` are its only operations (spec 6.2 rule 1): `load` reads a root
 * file and everything it includes into a document graph (the files as written); `watch` (and `watchEach`, which runs
 * one for the program) loads it again each time its files change (spec 6.11). Every later operation is a method of
 * the graph (`read`, `save`); going up to the rendered tree is the rendered layer's `render (graph)`. It returns only
 * low-level objects.
 */

import { RESERVED } from "../gen/api/limits.js";
import type { Extension, Processor, ProcessorOptions, WatchOptions } from "../gen/api/written.js";
import type { DocumentSource } from "../gen/api/io.js";
import { requireText } from "../text.js";
import type { Answer } from "./answers.js";
import { DocumentGraph } from "./graph.js";
import { checkDirectiveName } from "./names.js";
import { checkOverrides } from "./override.js";
import { readRoot } from "./read.js";
import { checkSecondsOf, Watch, Watcher, type LoadResult } from "./watch.js";
import { MisuseError, ReadError } from "../gen/api/errors.js";

export function knobly(options: ProcessorOptions): Processor {
  const { source } = options;
  const extensions = new Map<string, Extension>();
  for (const extension of options.extensions ?? []) {
    const name: unknown = extension.directive;
    requireText(name, "knobly", "directive");
    checkDirectiveName(name);
    if (RESERVED.has(name) || extensions.has(name)) throw new MisuseError(`extension directive name taken: ${JSON.stringify(name)}`);
    extensions.set(name, extension);
  }
  const watch = (member: string, root: string, options: WatchOptions | undefined): Watch => {
    requireText(root, member, "root");
    const overrides = { ...options?.overrides }; // the watch's own: a later change to the program's object is not carried
    checkOverrides(overrides, member); // raised now, as load would raise them (spec 6.11)
    const checkSeconds = checkSecondsOf(options?.checkSeconds);
    const load = (): Promise<LoadResult> => loadRecorded(source, extensions, root, overrides);
    return new Watch(load, source, checkSeconds, options?.notices, options?.signal);
  };
  return {
    async load(path, loadOptions) {
      const result = await loadRecorded(source, extensions, path, loadOptions?.overrides ?? {});
      if (result.graph === undefined) throw result.error;
      return result.graph;
    },
    watch(root, options) {
      return watch("watch", root, options);
    },
    watchEach(root, onEvent, options) {
      return new Watcher(watch("watchEach", root, options), onEvent);
    },
  };
}

/**
 * One load, recording every question it asked the source and the answer, in order (spec 6.11): the graph, its
 * version fixed from them; or the read error that ended it, with the answers it got so far. Any other failure (a bad
 * override) rejects.
 */
async function loadRecorded(
  source: DocumentSource,
  extensions: ReadonlyMap<string, Extension>,
  path: string,
  overrides: Readonly<Record<string, unknown>>,
): Promise<LoadResult> {
  const graph = new DocumentGraph(source, extensions, overrides);
  const answers: Answer[] = [];
  try {
    await readRoot(graph, source, path, answers);
  } catch (error) {
    if (error instanceof ReadError) return { answers, error };
    throw error;
  }
  graph.loaded(answers);
  return { answers, graph };
}
