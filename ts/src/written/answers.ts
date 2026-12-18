/**
 * The answers a load got from its document source (spec 6.11): every `resolve` and `read` it made, in the order it
 * asked, each with what the source answered. They are the graph's `version` (a SHA-256 of their encoding) and what a
 * watch's look asks again: the look re-asks each question and compares the answers, so a change shows through any
 * source. Package-internal.
 */

import { compareCodePoints } from "../graph/order.js";
import type { DocumentSource } from "../gen/api/io.js";
import { readThrough, resolveThrough, type Outcome } from "./read.js";
import { sha256Hex } from "./sha256.js";

/** One `resolve (spec, context)` and its answer: the paths sorted by code point, or `undefined` when it failed. */
export interface ResolveAnswer {
  readonly tag: "resolve";
  readonly spec: string;
  readonly parentPath: string;
  readonly paths: readonly string[] | undefined;
}

/** One `read (path)` and its answer: the text, or `undefined` when it failed. */
export interface ReadAnswer {
  readonly tag: "read";
  readonly path: string;
  readonly text: string | undefined;
}

export type Answer = ResolveAnswer | ReadAnswer;

/** The answer a resolve outcome gives: its paths sorted (a source may list them in any order), or failed. */
export function resolveAnswer(spec: string, parentPath: string, outcome: Outcome<readonly string[]>): ResolveAnswer {
  return { tag: "resolve", spec, parentPath, paths: outcome.ok ? [...outcome.value].sort(compareCodePoints) : undefined };
}

/** The answer a read outcome gives: its text, or failed (a failure's message is not kept: it is never compared). */
export function readAnswer(path: string, outcome: Outcome<string>): ReadAnswer {
  return { tag: "read", path, text: outcome.ok ? outcome.value : undefined };
}

/** Whether two lists of answers are the same questions with the same answers: compared exactly, never by hash. */
export function sameAnswers(a: readonly Answer[], b: readonly Answer[]): boolean {
  return a.length === b.length && a.every((x, i) => sameAnswer(x, b[i] as Answer));
}

function sameAnswer(x: Answer, y: Answer): boolean {
  if (x.tag === "resolve") {
    if (y.tag !== "resolve" || x.spec !== y.spec || x.parentPath !== y.parentPath) return false;
    if (x.paths === undefined || y.paths === undefined) return x.paths === y.paths;
    const other = y.paths;
    return x.paths.length === other.length && x.paths.every((p, i) => p === other[i]);
  }
  return y.tag === "read" && x.path === y.path && x.text === y.text;
}

/**
 * The look (spec 6.11): ask the source each question again, in order, and return its answers now. A source that
 * throws, or answers with the wrong type, gives "failed", as at load.
 */
export async function lookAgain(source: DocumentSource, answers: readonly Answer[]): Promise<Answer[]> {
  const now: Answer[] = [];
  for (const answer of answers) {
    now.push(
      answer.tag === "resolve"
        ? resolveAnswer(answer.spec, answer.parentPath, await resolveThrough(source, answer.spec, answer.parentPath))
        : readAnswer(answer.path, await readThrough(source, answer.path)),
    );
  }
  return now;
}

/**
 * The version of a load (spec 6.11): the SHA-256, as lowercase hex, of this encoding of its answers in order. Per
 * resolve: the byte `R`, the spec, the parent path, then `F` (failed) or `P`, the count of paths and each path. Per
 * read: the byte `D`, the path, then `F` or `T` and the text. A count is an unsigned 64-bit big-endian number; a text
 * is its UTF-8 byte length so written, then its UTF-8 bytes (a lone surrogate as U+FFFD, as TextEncoder writes it).
 */
export function versionOf(answers: readonly Answer[]): string {
  return sha256Hex(encodeAnswers(answers));
}

/** The byte encoding `versionOf` hashes (exported for its tests). */
export function encodeAnswers(answers: readonly Answer[]): Uint8Array {
  const out = new ByteWriter();
  for (const answer of answers) {
    if (answer.tag === "resolve") {
      out.byte("R").text(answer.spec).text(answer.parentPath);
      if (answer.paths === undefined) out.byte("F");
      else {
        out.byte("P").count(answer.paths.length);
        for (const path of answer.paths) out.text(path);
      }
    } else {
      out.byte("D").text(answer.path);
      if (answer.text === undefined) out.byte("F");
      else out.byte("T").text(answer.text);
    }
  }
  return out.bytes();
}

const ENCODER = new TextEncoder();

class ByteWriter {
  private buffer = new Uint8Array(256);
  private length = 0;

  byte(letter: "R" | "F" | "P" | "D" | "T"): this {
    this.reserve(1)[this.length++] = letter.charCodeAt(0);
    return this;
  }

  /** An unsigned 64-bit big-endian number (every count here is below 2^53). */
  count(n: number): this {
    const view = new DataView(this.reserve(8).buffer);
    view.setUint32(this.length, Math.floor(n / 0x100000000));
    view.setUint32(this.length + 4, n >>> 0);
    this.length += 8;
    return this;
  }

  /** A text: its UTF-8 byte length, then its UTF-8 bytes. */
  text(value: string): this {
    const utf8 = ENCODER.encode(value);
    this.count(utf8.length);
    this.reserve(utf8.length).set(utf8, this.length);
    this.length += utf8.length;
    return this;
  }

  bytes(): Uint8Array {
    return this.buffer.slice(0, this.length);
  }

  private reserve(n: number): Uint8Array {
    if (this.length + n > this.buffer.length) {
      const grown = new Uint8Array(Math.max(this.buffer.length * 2, this.length + n));
      grown.set(this.buffer.subarray(0, this.length));
      this.buffer = grown;
    }
    return this.buffer;
  }
}
