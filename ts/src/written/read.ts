/**
 * The read loop (round 12 slices.md S1; D12, D26): read the root, then whatever the binding names as unread, until
 * nothing new is named. It takes the first unread edge in walk order each time, so files are read in the order
 * PR 3's expansion read them (depth first), each path once (R21), and a rejection is kept, never retried.
 */

import { typeNameOf } from "../text.js";
import { readAnswer, resolveAnswer, type Answer } from "./answers.js";
import { isTexts } from "./bind.js";
import type { DocumentGraph } from "./graph.js";
import type { DocumentSource } from "../gen/api/io.js";
import { ReadError } from "../gen/api/errors.js";

/** What one call through the source gave: its checked result, or what it threw (or why its result was refused). */
export type Outcome<T> = { readonly ok: true; readonly value: T } | { readonly ok: false; readonly error: unknown };

/** One `resolve` through the source, its result checked (spec 4.1). Never rejects: a failure is the outcome. */
export async function resolveThrough(source: DocumentSource, spec: string, parentPath: string): Promise<Outcome<readonly string[]>> {
  try {
    return { ok: true, value: checkedPaths(await source.resolve(spec, { parentPath })) };
  } catch (error) {
    return { ok: false, error };
  }
}

/** One `read` through the source, its result checked (spec 4.1). Never rejects: a failure is the outcome. */
export async function readThrough(source: DocumentSource, resolvedPath: string): Promise<Outcome<string>> {
  try {
    return { ok: true, value: checkedText(await source.read(resolvedPath)) };
  } catch (error) {
    return { ok: false, error };
  }
}

/**
 * Read the root file at `path` (resolved through the source, as an included file's spec is) into an empty graph,
 * then every file its include lines name. Each question asked and its answer go into `answers`, in order, the failed
 * ones too, also when it rejects. @throws (rejects) ReadError, `paths` = `[path]`, when the source cannot resolve it
 * to exactly one file (no cause) or rejects resolving or reading it (its rejection as the cause)
 */
export async function readRoot(graph: DocumentGraph, source: DocumentSource, path: string, answers: Answer[]): Promise<void> {
  const fail = (reason: string, cause?: unknown): ReadError =>
    new ReadError(`cannot read the root file ${path}: ${reason}`, [path], cause === undefined ? undefined : { cause });
  // The root is resolved through the source as an included file's spec is (F1-04), so one file has one path.
  const resolvedRoot = await resolveThrough(source, path, "");
  answers.push(resolveAnswer(path, "", resolvedRoot));
  if (!resolvedRoot.ok) throw fail(reasonOf(resolvedRoot.error), resolvedRoot.error);
  const paths = resolvedRoot.value;
  const [resolved] = paths;
  if (resolved === undefined || paths.length > 1) {
    throw fail(paths.length === 0 ? "the source resolved no file" : `the source resolved ${String(paths.length)} files`);
  }
  const text = await readThrough(source, resolved);
  answers.push(readAnswer(resolved, text));
  if (!text.ok) throw fail(reasonOf(text.error), text.error);
  graph.recordRead(resolved, text.value);
  await readUnread(graph, source, answers);
}

/**
 * Resolve and read what `graph.unread()` names, until nothing new is named. Returns the paths read, in read order.
 * During a load, `answers` takes each question asked and its answer (spec 6.11); a later `read ()` records none.
 */
export async function readUnread(graph: DocumentGraph, source: DocumentSource, answers?: Answer[]): Promise<readonly string[]> {
  const read: string[] = [];
  for (;;) {
    const binding = graph.binding();
    const [edge] = binding.unread;
    if (edge === undefined) return read;
    const need = binding.needOf(edge);
    if (need === undefined) throw new Error("an unread edge without a need");
    if (need.tag === "resolve") {
      for (const spec of need.specs) {
        if (graph.resolved(need.parentPath, spec) !== undefined) continue;
        const outcome = await resolveThrough(source, spec, need.parentPath);
        answers?.push(resolveAnswer(spec, need.parentPath, outcome));
        const paths = outcome.ok ? outcome.value : asError(outcome.error);
        graph.recordResolved(need.parentPath, spec, paths);
        // Expansion stops at the first spec that fails: the later ones are not resolved (PR 3's order).
        if (paths instanceof Error || paths.length === 0) break;
      }
      continue;
    }
    for (const path of need.paths) {
      if (graph.readOf(path) !== undefined) continue;
      const outcome = await readThrough(source, path);
      answers?.push(readAnswer(path, outcome));
      const text = outcome.ok ? outcome.value : asError(outcome.error);
      graph.recordRead(path, text);
      if (text instanceof Error) break;
      read.push(path);
    }
  }
}

/**
 * The source's results are checked at run time (spec 4.1, kno-umh.12): `resolve` gives an array of strings and `read`
 * a string; anything else is the source's failure. @throws Error naming the port and the type it got
 */
function checkedPaths(paths: unknown): readonly string[] {
  if (!isTexts(paths)) throw new Error(`the document source's resolve returned ${typeNameOf(paths)}, not an array of strings`);
  return paths;
}

function checkedText(text: unknown): string {
  if (typeof text !== "string") throw new Error(`the document source's read returned ${typeNameOf(text)}, not a string`);
  return text;
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

function reasonOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
